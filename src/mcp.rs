use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        ClientResult, ElicitRequest, ElicitRequestParams, ElicitationAction, ElicitationSchema,
        EnumSchema, Implementation, ServerCapabilities, ServerConfig, ServerRequest,
    },
    service::{ElicitationMode, PeerRequestOptions, RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::runtime::{ExecutionMode, LuaRuntime};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScriptRequest {
    /// Lua script to execute.
    script: String,
    /// Lua session ID. Reuse the returned sid to keep Lua state across calls,
    /// or omit it to start a new session.
    #[serde(rename = "sid")]
    session_id: Option<String>,
    /// Optional execution timeout in milliseconds (clamped to 100ms–10min).
    timeout_ms: Option<u64>,
}

fn guarded_confirmation_message(request: &ScriptRequest) -> String {
    let session = request
        .session_id
        .as_deref()
        .map(|id| id.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "(new session)".to_owned());
    let trimmed = request.script.trim();
    let mut preview = trimmed.chars().take(240).collect::<String>();
    if trimmed.chars().count() > 240 {
        preview.push_str("... (truncated)");
    }
    format!("Guarded Lua execution requested.\n\nSession: {session}\nScript preview:\n{preview}")
}

fn guarded_confirmation_schema() -> Result<ElicitationSchema, String> {
    let choices = vec!["Approve".to_owned(), "Reject".to_owned()];
    let decision = EnumSchema::builder(choices.clone())
        .title("Approve guarded operation?")
        .description("Select Approve to execute the guarded script, or Reject to cancel")
        .enum_titles(choices)
        .map_err(|error| error.to_string())?
        .build();
    ElicitationSchema::builder()
        .required_enum_schema("decision", decision)
        .build()
        .map_err(str::to_owned)
}

#[derive(Clone)]
pub struct McpServer {
    tool_router: ToolRouter<Self>,
    sessions: Arc<SessionRegistry>,
    service_dir: Option<PathBuf>,
    store_path: Option<PathBuf>,
    session_ttl: Duration,
    logger: Option<crate::logging::Logger>,
    instructions: String,
    /// Form elicitation is normally required for guarded execution. This
    /// explicit opt-in delegates that confirmation responsibility to the MCP
    /// client harness when the protocol cannot elicit a form.
    delegate_guarded_approval_to_harness: bool,
}

struct SessionRegistry {
    id_prefix: String,
    tables: Mutex<SessionTables>,
    capacity_changed: Notify,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            id_prefix: nanoid::nanoid!(3),
            tables: Mutex::default(),
            capacity_changed: Notify::new(),
        }
    }
}

#[derive(Default)]
struct SessionTables {
    next_session_number: u64,
    active: HashMap<String, Arc<Session>>,
    // Reserve FIFO order for new IDs before they acquire capacity or approval.
    pending: HashMap<String, Arc<Session>>,
    closed: HashMap<String, CloseReason>,
    // At capacity, only one replacement VM may be built before publishing.
    replacement: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CloseReason {
    IdleTimeout,
    CapacityLimit,
}

impl CloseReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::CapacityLimit => "capacity_limit",
        }
    }
}

struct Session {
    id: String,
    runtime: OnceLock<Mutex<LuaRuntime>>,
    queue: Mutex<QueueState>,
    turn_changed: Notify,
    ingest_turn_changed: Condvar,
    last_used: Mutex<Instant>,
}

enum Eviction {
    InUse,
    ProtectedUntil(Instant),
    Eligible,
}

enum Capacity {
    Ready,
    Wait(Option<Instant>),
    Cancelled,
}

#[derive(Default)]
struct QueueState {
    next_sequence: u64,
    serving: u64,
    cancelled: BTreeSet<u64>,
}

/// Reservation is made when the handler receives a request. Dropping it before
/// it runs advances/skips its place, so validation, elicitation, cancellation,
/// and runtime failures can never leave a dead queue head behind.
struct SessionPermit {
    registry: Arc<SessionRegistry>,
    session: Arc<Session>,
    sequence: u64,
}

impl Session {
    fn new(id: String) -> Self {
        Self {
            id,
            runtime: OnceLock::new(),
            queue: Mutex::default(),
            turn_changed: Notify::new(),
            ingest_turn_changed: Condvar::new(),
            last_used: Mutex::new(Instant::now()),
        }
    }

    fn is_idle(&self) -> bool {
        let queue = self.queue.lock();
        queue.serving == queue.next_sequence
    }

    fn eviction(&self, now: Instant) -> Eviction {
        if !self.is_idle() {
            return Eviction::InUse;
        }
        let Some(runtime) = self.runtime.get() else {
            return Eviction::InUse;
        };
        match runtime.lock().task_manager().session_protected_until(now) {
            Some(expiry) => Eviction::ProtectedUntil(expiry),
            None => Eviction::Eligible,
        }
    }

    // Call while holding the registry lock so reservation and eviction cannot race.
    fn reserve(self: &Arc<Self>, registry: &Arc<SessionRegistry>) -> SessionPermit {
        let sequence = {
            let mut state = self.queue.lock();
            let sequence = state.next_sequence;
            state.next_sequence += 1;
            sequence
        };
        SessionPermit {
            registry: Arc::clone(registry),
            session: Arc::clone(self),
            sequence,
        }
    }
}

impl SessionPermit {
    async fn wait_turn(&self) {
        loop {
            let changed = self.session.turn_changed.notified();
            if self.session.queue.lock().serving == self.sequence {
                return;
            }
            changed.await;
        }
    }

    fn wait_ingest_turn(&self) {
        let mut queue = self.session.queue.lock();
        while queue.serving != self.sequence {
            self.session.ingest_turn_changed.wait(&mut queue);
        }
    }
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        let mut tables = self.registry.tables.lock();
        let (idle, was_head) = {
            let mut queue = self.session.queue.lock();
            let was_head = self.sequence == queue.serving;
            if was_head {
                queue.serving += 1;
                loop {
                    let serving = queue.serving;
                    if !queue.cancelled.remove(&serving) {
                        break;
                    }
                    queue.serving += 1;
                }
            } else {
                queue.cancelled.insert(self.sequence);
            }
            (queue.serving == queue.next_sequence, was_head)
        };
        let released_replacement = was_head && tables.release_replacement(&self.session.id);
        if idle {
            tables.pending.remove(&self.session.id);
            if self.session.runtime.get().is_none() {
                tables.active.remove(&self.session.id);
            }
        }
        if idle || released_replacement {
            self.registry.capacity_changed.notify_waiters();
        }
        self.session.turn_changed.notify_waiters();
        self.session.ingest_turn_changed.notify_all();
    }
}

struct QueuedRequest {
    request: ScriptRequest,
    permit: SessionPermit,
}

#[derive(Debug)]
enum RequestError {
    EmptyScript,
    Closed { id: String, reason: CloseReason },
    SessionIdsExhausted,
}

impl RequestError {
    fn response(self) -> Result<String, String> {
        match self {
            Self::EmptyScript => {
                Err("'script' parameter is required and must be a non-empty string".into())
            }
            Self::Closed { id, reason } => session_error(
                &id,
                "SESSION_CLOSED",
                "Start a new session without sid.",
                false,
                json!({"reason": reason.as_str()}),
            ),
            Self::SessionIdsExhausted => Err("Session ID counter exhausted".into()),
        }
    }
}

fn session_error(
    id: &str,
    code: &str,
    message: &str,
    recoverable: bool,
    context: Value,
) -> Result<String, String> {
    serde_json::to_string_pretty(&json!({
        "sid": id,
        "output": "",
        "result": Value::Null,
        "error": {"code": code, "message": message, "recoverable": recoverable, "context": context},
    }))
    .map_err(|error| error.to_string())
}

fn request_cancelled(id: &str) -> Result<String, String> {
    session_error(
        id,
        "REQUEST_CANCELLED",
        "Request cancelled before Lua execution.",
        true,
        json!({}),
    )
}

fn capacity_wait_error(id: &str, cancellation: &CancellationToken) -> Result<String, String> {
    if cancellation.is_cancelled() {
        return request_cancelled(id);
    }
    session_error(
        id,
        "SESSION_BUSY",
        "Session capacity did not become available before the timeout.",
        true,
        json!({}),
    )
}

const MCP_INSTRUCTIONS: &str = include_str!("assets/mcp-instructions.md");
/// Bound retained client-controlled runtimes. Idle entries are still evicted
/// lazily, but new IDs cannot grow the server without limit in the meantime.
const MAX_SESSIONS: usize = 64;

fn initialization_instructions(service_dir: Option<&std::path::Path>) -> Result<String, String> {
    // Build the same trusted bootstrap used by sessions so only successfully
    // loaded packs can contribute introductions.
    let runtime = LuaRuntime::new(service_dir).map_err(|error| error.to_string())?;

    let mut introductions = Vec::new();
    for pack in &runtime.loaded_services().packs {
        if let Some(intro) = runtime
            .global_field_json(&pack.name, "__intro")
            .map_err(|error| format!("failed to read {}.__intro: {error:#}", pack.name))?
        {
            let intro = intro
                .as_str()
                .ok_or_else(|| format!("{}.__intro must be a string", pack.name))?;
            if !intro.trim().is_empty() {
                introductions.push(intro.trim().to_owned());
            }
        }
    }

    let mut instructions = MCP_INSTRUCTIONS.replace("{{server_name}}", env!("CARGO_PKG_NAME"));
    if !introductions.is_empty() {
        instructions.push_str("\n\n## Available service integrations\n\n");
        instructions.push_str(&introductions.join("\n\n"));
    }
    Ok(instructions)
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServer")
            .field("service_dir", &self.service_dir)
            .field("store_path", &self.store_path)
            .finish()
    }
}

#[tool_router]
impl McpServer {
    pub fn new(service_dir: Option<PathBuf>) -> Result<Self, String> {
        Self::with_store_path(service_dir, None)
    }
    pub fn with_store_path(
        service_dir: Option<PathBuf>,
        store_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::with_options(service_dir, store_path, None)
    }
    pub fn with_options(
        service_dir: Option<PathBuf>,
        store_path: Option<PathBuf>,
        logs_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::with_harness_guarded_approval(service_dir, store_path, logs_dir, false)
    }
    pub fn with_harness_guarded_approval(
        service_dir: Option<PathBuf>,
        store_path: Option<PathBuf>,
        logs_dir: Option<PathBuf>,
        delegate_guarded_approval_to_harness: bool,
    ) -> Result<Self, String> {
        let instructions = initialization_instructions(service_dir.as_deref())?;
        Ok(Self {
            tool_router: Self::tool_router(),
            sessions: Arc::new(SessionRegistry::default()),
            service_dir,
            store_path,
            session_ttl: Duration::from_secs(30 * 60),
            logger: logs_dir
                .as_deref()
                .map(crate::logging::Logger::new)
                .transpose()
                .map_err(|error| format!("failed to initialize execution logging: {error}"))?,
            instructions,
            delegate_guarded_approval_to_harness,
        })
    }

    #[tool(
        name = "runLuaScript",
        description = "Execute Lua scripts in read-only mode. See initialize instructions for discovery, session reuse, and scoping guidance."
    )]
    async fn run_lua(
        &self,
        Parameters(request): Parameters<ScriptRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<String, String> {
        let queued = match self.prepare_request(request) {
            Ok(queued) => queued,
            Err(error) => return error.response(),
        };
        self.execute(queued, ExecutionMode::ReadOnly, context.ct)
            .await
    }

    #[tool(
        name = "runGuardedLuaScript",
        description = "Execute Lua scripts with explicit mutation permission."
    )]
    async fn run_guarded_lua(
        &self,
        Parameters(request): Parameters<ScriptRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<String, String> {
        let queued = match self.prepare_request(request) {
            Ok(queued) => queued,
            Err(error) => return error.response(),
        };
        if context
            .peer
            .supported_elicitation_modes()
            .contains(&ElicitationMode::Form)
        {
            let message = guarded_confirmation_message(&queued.request);
            let schema = guarded_confirmation_schema()?;
            let params = ElicitRequestParams::FormElicitationParams {
                meta: None,
                message,
                requested_schema: schema,
            };
            let request = ServerRequest::ElicitRequest(ElicitRequest::new(params));
            let mut approval = tokio::select! {
                biased;
                _ = context.ct.cancelled() => return request_cancelled(&queued.permit.session.id),
                handle = context.peer.send_cancellable_request(request, PeerRequestOptions::no_options()) => match handle {
                    Ok(handle) => handle,
                    Err(_) => return self.reject_guarded(&queued.permit.session.id, "elicitation_failed"),
                },
            };
            let response = tokio::select! {
                biased;
                _ = context.ct.cancelled() => {
                    let result = request_cancelled(&queued.permit.session.id);
                    drop(queued);
                    let _ = approval.cancel(None).await;
                    return result;
                }
                response = &mut approval.rx => response,
            };
            match response {
                Ok(Ok(ClientResult::ElicitResult(response)))
                    if response.action == ElicitationAction::Accept
                        && response.content.as_ref().and_then(|content| {
                            content.get("decision").and_then(Value::as_str)
                        }) == Some("Approve") => {}
                Ok(Ok(ClientResult::ElicitResult(response))) => {
                    let status = match response.action {
                        ElicitationAction::Accept => "rejected",
                        ElicitationAction::Decline => "declined",
                        ElicitationAction::Cancel => "cancelled",
                        _ => "elicitation_failed",
                    };
                    return self.reject_guarded(&queued.permit.session.id, status);
                }
                _ => {
                    return self.reject_guarded(&queued.permit.session.id, "elicitation_failed");
                }
            }
        } else if !self.delegate_guarded_approval_to_harness {
            return self.reject_guarded_unavailable(&queued.permit.session.id);
        }
        self.execute(queued, ExecutionMode::Guarded, context.ct)
            .await
    }

    fn reject_guarded(&self, session_id: &str, status: &str) -> Result<String, String> {
        serde_json::to_string_pretty(&json!({"sid":session_id,"output":"","result":Value::Null,"error":{"code":"REJECTED_BY_GUARD","message":format!("guarded operation {status} by user"),"recoverable":false},"confirmation":{"status":status,"mode":"guarded"}})).map_err(|error| error.to_string())
    }

    fn reject_guarded_unavailable(&self, session_id: &str) -> Result<String, String> {
        const MESSAGE: &str = "runGuardedLuaScript requires MCP Form elicitation, but this client does not support it. Guarded execution is disabled. To delegate approval to your MCP harness, restart the server with `munray mcp --delegate-guarded-approval-to-harness`. Enable this only when the harness independently confirms or restricts every runGuardedLuaScript call; the harness is responsible for that configuration.";
        serde_json::to_string_pretty(&json!({"sid":session_id,"output":"","result":Value::Null,"error":{"code":"ELICITATION_UNAVAILABLE","message":MESSAGE,"recoverable":false},"confirmation":{"status":"elicitation_unavailable","mode":"guarded"}})).map_err(|error| error.to_string())
    }

    fn prepare_request(&self, request: ScriptRequest) -> Result<QueuedRequest, RequestError> {
        if request.script.is_empty() {
            return Err(RequestError::EmptyScript);
        }
        // Drop retired runtimes after releasing the session registry lock.
        let mut retired = Vec::new();
        let mut tables = self.sessions.tables.lock();
        self.expire(&mut tables, &mut retired);
        let session_id = match &request.session_id {
            Some(id) => id.clone(),
            None => tables
                .allocate_id(&self.sessions.id_prefix)
                .ok_or(RequestError::SessionIdsExhausted)?,
        };
        if let Some(&reason) = tables.closed.get(&session_id) {
            return Err(RequestError::Closed {
                id: session_id,
                reason,
            });
        }
        let session = match tables.active.get(&session_id) {
            Some(session) => session,
            None => tables
                .pending
                .entry(session_id.clone())
                .or_insert_with(|| Arc::new(Session::new(session_id))),
        };
        let permit = session.reserve(&self.sessions);
        Ok(QueuedRequest { request, permit })
    }

    async fn execute(
        &self,
        queued: QueuedRequest,
        mode: ExecutionMode,
        cancellation: CancellationToken,
    ) -> Result<String, String> {
        let timeout = Duration::from_millis(
            queued
                .request
                .timeout_ms
                .unwrap_or(60_000)
                .clamp(100, 600_000),
        );
        let started = Instant::now();
        let session = &queued.permit.session;
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return request_cancelled(&session.id),
            _ = queued.permit.wait_turn() => {},
        }
        let queued = if session.runtime.get().is_none() {
            let capacity_started = Instant::now();
            if !self
                .wait_capacity(timeout, &cancellation, || self.reserve_build(session))
                .await
            {
                return capacity_wait_error(&session.id, &cancellation);
            }
            let remaining = timeout.saturating_sub(capacity_started.elapsed());
            let session_id = session.id.clone();
            let server = self.clone();
            let mut build = tokio::task::spawn_blocking(move || {
                let runtime = server.build_session()?;
                Ok::<_, String>((runtime, queued))
            });
            let (runtime, queued) = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    // A running build retains its permit until it finishes and drops its VM.
                    build.abort();
                    return request_cancelled(&session_id);
                }
                result = &mut build => result.map_err(|error| error.to_string())??,
            };
            let session = &queued.permit.session;
            let mut runtime = Some(runtime);
            if !self
                .wait_capacity(remaining, &cancellation, || {
                    self.publish_session(session, &mut runtime, &cancellation)
                })
                .await
            {
                return capacity_wait_error(&session.id, &cancellation);
            }
            queued
        } else {
            queued
        };
        let logger = self.logger.clone();
        tokio::task::spawn_blocking(move || {
            let QueuedRequest { request, permit } = queued;
            let session = &permit.session;
            let session_id = &session.id;
            let (execution, captured_output) = {
                let runtime = session.runtime.get().expect("admitted session runtime").lock();
                if cancellation.is_cancelled() {
                    return request_cancelled(session_id);
                }
                let execution =
                    runtime.execute_with_timeout(&request.script, mode, "<mcp>", Some(timeout));
                (execution, runtime.captured_output())
            };
            *session.last_used.lock() = Instant::now();
            let (output, result, error_message) = match execution {
                Ok(value) => (value.output, value.result, None),
                Err(error) => (captured_output, Value::Null, Some(format!("{error:#}"))),
            };
            let error = error_message.as_ref().map(|message| {
                json!({"code":"EXECUTION_FAILED","message":message,"recoverable":false,"context":{}})
            });
            if let Some(logger) = logger {
                logger.log(crate::logging::ExecutionEntry {
                    timestamp_ms: crate::logging::now_ms(),
                    session_id: session_id.clone(),
                    mode: match mode {
                        ExecutionMode::ReadOnly => "readonly",
                        ExecutionMode::Guarded => "guarded",
                    }.into(),
                    code: request.script,
                    output: output.clone(),
                    result: result.clone(),
                    error: error_message.clone(),
                    duration_ms: started.elapsed().as_millis(),
                }).map_err(|error| format!("execution completed but logging failed: {error}"))?;
            }
            serde_json::to_string_pretty(
                &json!({"sid":session_id,"output":output,"result":result,"error":error}),
            )
            .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())?
    }

    async fn wait_capacity(
        &self,
        timeout: Duration,
        cancellation: &CancellationToken,
        mut attempt: impl FnMut() -> Capacity,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if cancellation.is_cancelled() {
                return false;
            }
            let changed = self.sessions.capacity_changed.notified();
            let recheck = match attempt() {
                Capacity::Ready => return true,
                Capacity::Cancelled => return false,
                Capacity::Wait(_) if Instant::now() >= deadline => return false,
                Capacity::Wait(recheck) => recheck.unwrap_or(deadline).min(deadline),
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return false,
                _ = changed => {},
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(recheck)) => {},
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }

    fn reserve_build(&self, session: &Session) -> Capacity {
        let mut retired = Vec::new();
        let mut tables = self.sessions.tables.lock();
        if tables.active.contains_key(&session.id) {
            return Capacity::Ready;
        }
        self.expire(&mut tables, &mut retired);
        if tables.active.len() == MAX_SESSIONS {
            if tables.replacement.is_some() {
                return Capacity::Wait(tables.next_idle_expiry(self.session_ttl));
            }
            if let Err(recheck) = tables.eviction_candidate() {
                return Capacity::Wait(recheck);
            }
            tables.replacement = Some(session.id.clone());
        } else {
            tables.activate(&session.id);
        }
        Capacity::Ready
    }

    fn publish_session(
        &self,
        session: &Session,
        runtime: &mut Option<LuaRuntime>,
        cancellation: &CancellationToken,
    ) -> Capacity {
        let mut retired = Vec::new();
        let mut tables = self.sessions.tables.lock();
        let activate = !tables.active.contains_key(&session.id);
        if activate {
            self.expire(&mut tables, &mut retired);
        }
        let victim = if activate && tables.active.len() == MAX_SESSIONS {
            match tables.eviction_candidate() {
                Ok(victim) => Some(victim),
                Err(recheck) => return Capacity::Wait(recheck),
            }
        } else {
            None
        };
        if cancellation.is_cancelled() {
            return Capacity::Cancelled;
        }
        if let Some(victim) = victim {
            retired.push(tables.active.remove(&victim).expect("eviction candidate"));
            tables.closed.insert(victim, CloseReason::CapacityLimit);
        }
        if activate {
            tables.activate(&session.id);
        }
        // The current FIFO permit is the only one that can publish this runtime.
        assert!(
            session
                .runtime
                .set(Mutex::new(runtime.take().expect("built runtime")))
                .is_ok()
        );
        *session.last_used.lock() = Instant::now();
        if tables.release_replacement(&session.id) {
            self.sessions.capacity_changed.notify_waiters();
        }
        Capacity::Ready
    }

    fn build_session(&self) -> Result<LuaRuntime, String> {
        let runtime = LuaRuntime::new_mcp(self.service_dir.as_deref(), self.store_path.as_deref())
            .map_err(|error| error.to_string())?;
        runtime
            .set_server_id(&std::process::id().to_string())
            .map_err(|error| error.to_string())?;
        Ok(runtime)
    }

    fn expire(&self, tables: &mut SessionTables, retired: &mut Vec<Arc<Session>>) {
        tables.expire(self.session_ttl, retired);
        if !retired.is_empty() {
            self.sessions.capacity_changed.notify_waiters();
        }
    }

    pub(crate) fn ingest_existing(&self, session_id: &str, text: &str) -> Result<String, String> {
        let permit = {
            let mut retired = Vec::new();
            let mut tables = self.sessions.tables.lock();
            self.expire(&mut tables, &mut retired);
            if let Some(reason) = tables.closed.get(session_id) {
                return Err(format!(
                    "session is closed ({}); start a new session",
                    reason.as_str()
                ));
            }
            let session = tables
                .active
                .get(session_id)
                .filter(|session| session.runtime.get().is_some())
                .ok_or_else(|| "unknown or expired session".to_owned())?;
            session.reserve(&self.sessions)
        };
        permit.wait_ingest_turn();
        let session = &permit.session;
        let result = session
            .runtime
            .get()
            .expect("active session runtime")
            .lock()
            .ingest_text(text)
            .map_err(|error| error.to_string());
        *session.last_used.lock() = Instant::now();
        result
    }
}

impl SessionTables {
    fn allocate_id(&mut self, prefix: &str) -> Option<String> {
        loop {
            let id = format!("{prefix}{}", self.next_session_number);
            self.next_session_number = self.next_session_number.checked_add(1)?;
            if !self.active.contains_key(&id)
                && !self.pending.contains_key(&id)
                && !self.closed.contains_key(&id)
            {
                return Some(id);
            }
        }
    }

    fn activate(&mut self, id: &str) {
        let pending = self
            .pending
            .remove(id)
            .expect("session with a queue permit");
        self.active.insert(id.to_owned(), pending);
    }

    fn release_replacement(&mut self, id: &str) -> bool {
        if self.replacement.as_deref() == Some(id) {
            self.replacement = None;
            true
        } else {
            false
        }
    }

    fn eviction_candidate(&self) -> Result<String, Option<Instant>> {
        let now = Instant::now();
        let mut oldest = None;
        let mut next_expiry: Option<Instant> = None;
        for (id, session) in &self.active {
            match session.eviction(now) {
                Eviction::InUse => {}
                Eviction::ProtectedUntil(expiry) => {
                    next_expiry = Some(next_expiry.map_or(expiry, |next| expiry.min(next)));
                }
                Eviction::Eligible => {
                    let last_used = *session.last_used.lock();
                    if oldest.is_none_or(|(_, used)| last_used < used) {
                        oldest = Some((id, last_used));
                    }
                }
            }
        }
        oldest.map(|(id, _)| id.clone()).ok_or(next_expiry)
    }

    fn next_idle_expiry(&self, ttl: Duration) -> Option<Instant> {
        let now = Instant::now();
        self.active
            .values()
            .filter_map(|session| {
                let idle_expiry = *session.last_used.lock() + ttl;
                match session.eviction(now) {
                    Eviction::InUse => None,
                    Eviction::ProtectedUntil(expiry) => Some(idle_expiry.max(expiry)),
                    Eviction::Eligible => Some(idle_expiry),
                }
            })
            .min()
    }

    fn expire(&mut self, ttl: Duration, retired: &mut Vec<Arc<Session>>) {
        let now = Instant::now();
        self.active.retain(|id, session| {
            let expired = *session.last_used.lock() + ttl <= now
                && matches!(session.eviction(now), Eviction::Eligible);
            if expired {
                self.closed.insert(id.clone(), CloseReason::IdleTimeout);
                retired.push(Arc::clone(session));
            }
            !expired
        });
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(self.instructions.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(server: &McpServer, id: &str, code: &str) -> QueuedRequest {
        server
            .prepare_request(ScriptRequest {
                script: code.into(),
                session_id: Some(id.into()),
                timeout_ms: Some(100),
            })
            .unwrap()
    }

    async fn run(server: &McpServer, id: &str, code: &str) -> Value {
        let output = server
            .execute(
                request(server, id, code),
                ExecutionMode::ReadOnly,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        serde_json::from_str(&output).unwrap()
    }

    async fn cancel_waiting_request(server: &McpServer, queued: QueuedRequest) {
        let session_id = queued.permit.session.id.clone();
        let cancellation = CancellationToken::new();
        let waiting = server.execute(queued, ExecutionMode::ReadOnly, cancellation.clone());
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("the request finished before cancellation"),
            _ = tokio::task::yield_now() => {},
        }
        cancellation.cancel();
        let output = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap();
        let payload: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(payload["sid"], session_id);
        assert_eq!(payload["error"]["code"], "REQUEST_CANCELLED");
    }

    fn closed(server: &McpServer, id: &str) -> Value {
        let response = match server.prepare_request(ScriptRequest {
            script: "error('should not run')".into(),
            session_id: Some(id.into()),
            timeout_ms: None,
        }) {
            Ok(_) => panic!("closed ID was accepted"),
            Err(error) => error.response().unwrap(),
        };
        let payload: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(payload["sid"], id);
        payload
    }

    fn hold_build_slots(server: &McpServer, count: usize) -> Vec<QueuedRequest> {
        (0..count)
            .map(|index| {
                let queued = request(server, &format!("busy-{index}"), "return true");
                assert!(matches!(
                    server.reserve_build(&queued.permit.session),
                    Capacity::Ready
                ));
                queued
            })
            .collect()
    }

    #[tokio::test]
    async fn generated_session_id_skips_used_ids_and_can_be_reused() {
        let server = McpServer::new(None).unwrap();
        let prefix = &server.sessions.id_prefix;
        assert_eq!(prefix.len(), 3);
        assert!(
            prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        );

        let _pending = request(&server, &format!("{prefix}0"), "return true");
        let active_id = format!("{prefix}1");
        assert!(run(&server, &active_id, "answer = 99").await["error"].is_null());
        server
            .sessions
            .tables
            .lock()
            .closed
            .insert(format!("{prefix}2"), CloseReason::IdleTimeout);

        let cloned_server = server.clone();
        let queued = cloned_server
            .prepare_request(ScriptRequest {
                script: "assert(answer == nil); answer = 41".into(),
                session_id: None,
                timeout_ms: None,
            })
            .unwrap();
        let response = cloned_server
            .execute(queued, ExecutionMode::ReadOnly, CancellationToken::new())
            .await
            .unwrap();
        let payload: Value = serde_json::from_str(&response).unwrap();
        assert!(payload["error"].is_null());
        let id = payload["sid"].as_str().unwrap();
        assert_eq!(id, format!("{prefix}3"));

        assert_eq!(run(&server, id, "return answer + 1").await["result"], 42);
        assert_eq!(
            run(&server, &active_id, "return answer").await["result"],
            99
        );
    }

    #[tokio::test]
    async fn session_admission_waits_if_all_slots_are_busy() {
        let server = McpServer::new(None).unwrap();
        let mut busy = hold_build_slots(&server, MAX_SESSIONS);
        // An unapproved guarded request holds FIFO order but does not take a slot.
        let pending = request(&server, "unapproved", "return true");
        assert_eq!(server.sessions.tables.lock().active.len(), MAX_SESSIONS);
        drop(pending);
        assert!(server.sessions.tables.lock().pending.is_empty());

        let mut cancelled = request(&server, "cancelled-at-capacity", "return true");
        cancelled.request.timeout_ms = Some(5_000);
        cancel_waiting_request(&server, cancelled).await;
        assert!(server.sessions.tables.lock().pending.is_empty());

        let payload = run(&server, "while-full", "return true").await;
        assert_eq!(payload["error"]["code"], "SESSION_BUSY");
        let next = request(&server, "while-full", "return true");
        let cancellation = CancellationToken::new();
        let waiting = server.wait_capacity(Duration::from_secs(2), &cancellation, || {
            server.reserve_build(&next.permit.session)
        });
        tokio::pin!(waiting);
        tokio::select! {
            _ = &mut waiting => panic!("admitted a new session while all slots were busy"),
            _ = tokio::task::yield_now() => {},
        }
        drop(busy.pop());
        assert!(waiting.await);
        assert!(server.sessions.tables.lock().closed.is_empty());
    }

    #[tokio::test]
    async fn failed_replacement_keeps_the_old_session() {
        let services = tempfile::tempdir().unwrap();
        let server = McpServer::new(Some(services.path().to_owned())).unwrap();
        assert!(run(&server, "preserve-me", "answer = 42").await["error"].is_null());
        let _busy = hold_build_slots(&server, MAX_SESSIONS - 1);

        let staging = request(&server, "replacement", "return true");
        assert!(matches!(
            server.reserve_build(&staging.permit.session),
            Capacity::Ready
        ));
        let follower = request(&server, "replacement", "return false");
        drop(follower);
        assert_eq!(
            server.sessions.tables.lock().replacement.as_deref(),
            Some("replacement")
        );
        drop(staging);

        let source = services.path().join("broken/src");
        std::fs::create_dir_all(&source).unwrap();
        let init = source.join("init.lua");
        std::fs::write(&init, "error('fixture init failed')").unwrap();
        let error = server
            .execute(
                request(&server, "replacement", "return true"),
                ExecutionMode::ReadOnly,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.contains("failed to load service module"), "{error}");
        {
            let tables = server.sessions.tables.lock();
            assert_eq!(tables.active.len(), MAX_SESSIONS);
            assert!(tables.closed.is_empty());
            assert!(tables.replacement.is_none());
        }
        assert_eq!(
            run(&server, "preserve-me", "return answer").await["result"],
            42
        );
        std::fs::write(init, "broken = {}").unwrap();
        assert_eq!(
            run(&server, "replacement", "return true").await["result"],
            true
        );
        assert_eq!(
            closed(&server, "preserve-me")["error"]["context"]["reason"],
            "capacity_limit"
        );
    }

    #[tokio::test]
    async fn capacity_wait_wakes_at_idle_ttl_during_replacement() {
        let server = McpServer::new(None).unwrap();
        assert!(run(&server, "idle", "return true").await["error"].is_null());
        let _busy = hold_build_slots(&server, MAX_SESSIONS - 1);
        let staging = request(&server, "replacement", "return true");
        assert!(matches!(
            server.reserve_build(&staging.permit.session),
            Capacity::Ready
        ));

        let mut next = request(&server, "after-idle", "return true");
        next.request.timeout_ms = Some(250);
        *server.sessions.tables.lock().active["idle"]
            .last_used
            .lock() = Instant::now() + Duration::from_millis(60) - server.session_ttl;
        let payload = server
            .execute(next, ExecutionMode::ReadOnly, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&payload).unwrap()["result"],
            true,
            "{payload}"
        );
        assert_eq!(
            closed(&server, "idle")["error"]["context"]["reason"],
            "idle_timeout"
        );
        assert_eq!(
            server.sessions.tables.lock().replacement.as_deref(),
            Some("replacement")
        );
        drop(staging);
    }

    #[tokio::test]
    async fn capacity_wait_wakes_when_unread_result_expires() {
        let server = McpServer::new(None).unwrap();
        assert!(run(&server, "protected", "return true").await["error"].is_null());
        let _busy = hold_build_slots(&server, MAX_SESSIONS - 1);
        let session = Arc::clone(&server.sessions.tables.lock().active["protected"]);
        let task = session
            .runtime
            .get()
            .unwrap()
            .lock()
            .task_manager()
            .start(|_| Ok(Value::Null))
            .unwrap();
        let mut next = request(&server, "after-expiry", "return true");
        next.request.timeout_ms = Some(200);
        let expiry;
        {
            let runtime = session.runtime.get().unwrap().lock();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let new_expiry = Instant::now() + Duration::from_millis(60);
                if runtime
                    .task_manager()
                    .set_result_expiry_for_test(&task, new_expiry)
                {
                    expiry = new_expiry;
                    break;
                }
                assert!(Instant::now() < deadline, "task did not complete");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(
            matches!(server.reserve_build(&next.permit.session), Capacity::Wait(Some(recheck)) if recheck == expiry)
        );
        let payload = server
            .execute(next, ExecutionMode::ReadOnly, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&payload).unwrap()["result"],
            true
        );
        assert_eq!(
            closed(&server, "protected")["error"]["context"]["reason"],
            "capacity_limit"
        );
    }

    #[tokio::test]
    async fn capacity_evicts_the_least_recently_used_eligible_session() {
        let server = McpServer::new(None).unwrap();
        for index in 0..MAX_SESSIONS {
            let payload = run(&server, &format!("session-{index}"), "answer = 42").await;
            assert!(payload["error"].is_null());
        }
        let now = Instant::now();
        {
            let tables = server.sessions.tables.lock();
            for session in tables.active.values() {
                *session.last_used.lock() = now;
            }
            *tables.active["session-0"].last_used.lock() = now - Duration::from_secs(3);
            *tables.active["session-1"].last_used.lock() = now - Duration::from_secs(2);
            *tables.active["session-2"].last_used.lock() = now - Duration::from_secs(1);
        }
        let reserved = request(&server, "session-1", "return answer");
        let payload = run(&server, "session-0", "return answer").await;
        assert_eq!(payload["result"], 42);
        assert_eq!(payload.as_object().unwrap().len(), 4);
        assert_eq!(run(&server, "new", "return true").await["result"], true);
        let payload = closed(&server, "session-2");
        assert_eq!(payload["error"]["code"], "SESSION_CLOSED");
        assert_eq!(payload["error"]["context"]["reason"], "capacity_limit");
        let resumed = server
            .execute(reserved, ExecutionMode::ReadOnly, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&resumed).unwrap()["result"],
            42
        );
        assert_eq!(server.sessions.tables.lock().active.len(), MAX_SESSIONS);
    }

    #[tokio::test]
    async fn idle_cleanup_preserves_unread_task_results() {
        let server = McpServer::new(None).unwrap();
        let queued = request(&server, "tasks", "return true");
        let session = Arc::clone(&queued.permit.session);
        assert!(matches!(server.reserve_build(&session), Capacity::Ready));
        let runtime = LuaRuntime::new(None).unwrap();
        let task = runtime
            .execute(
                "return sys.test.start_task(10, 42)",
                ExecutionMode::Guarded,
                "<test>",
            )
            .unwrap()
            .result
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            runtime
                .task_manager()
                .session_protected_until(Instant::now())
                .is_some()
        );
        assert!(session.runtime.set(Mutex::new(runtime)).is_ok());
        drop(queued);
        let age = server.session_ttl + Duration::from_secs(1);
        *session.last_used.lock() = Instant::now() - age;
        // Looking up another ID triggers lazy expiration. Looking at task status
        // alone does not release the session when the task completes.
        drop(request(&server, "probe", "return true"));
        assert!(server.sessions.tables.lock().active.contains_key("tasks"));
        {
            let runtime = session.runtime.get().unwrap().lock();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let status = runtime
                    .execute(
                        &format!("return async_task.status('{task}')"),
                        ExecutionMode::ReadOnly,
                        "<test>",
                    )
                    .unwrap();
                if status.result["state"] == "completed" {
                    break;
                }
                assert!(Instant::now() < deadline, "task did not complete");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                runtime
                    .task_manager()
                    .session_protected_until(Instant::now())
                    .is_some()
            );
        }
        drop(request(&server, "probe", "return true"));
        let payload = run(
            &server,
            "tasks",
            &format!("return async_task.wait('{task}', 100)"),
        )
        .await;
        assert_eq!(payload["result"], 42);
        assert!(
            session
                .runtime
                .get()
                .unwrap()
                .lock()
                .task_manager()
                .session_protected_until(Instant::now())
                .is_none()
        );
        assert_eq!(
            run(
                &server,
                "tasks",
                &format!("return async_task.result('{task}')")
            )
            .await["result"],
            42
        );
        *session.last_used.lock() = Instant::now() - age;
        let payload = closed(&server, "tasks");
        assert_eq!(payload["error"]["context"]["reason"], "idle_timeout");
    }

    #[tokio::test]
    async fn cancelled_reservation_does_not_block_the_session_queue() {
        let server = McpServer::new(None).unwrap();
        let first = request(&server, "pending", "should_not_run = true");
        let second = request(&server, "pending", "should_not_run = true");
        let third = request(&server, "pending", "return should_not_run");
        cancel_waiting_request(&server, second).await;
        drop(first);
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            server.execute(third, ExecutionMode::ReadOnly, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        let payload: Value = serde_json::from_str(&output).unwrap();
        assert!(payload["result"].is_null());
        assert!(payload["error"].is_null());
    }
}
