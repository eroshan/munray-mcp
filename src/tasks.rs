use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use mlua::{Lua, LuaSerdeExt, Table, Value};
use parking_lot::Mutex;
use serde_json::{Value as JsonValue, json};

use crate::runtime::lua_error;

const MAX_RUNNING: usize = 10;
const WORKERS: usize = 4;
const QUEUE_CAPACITY: usize = MAX_RUNNING;
const RESULT_LIMIT: usize = 10 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(5 * 60);

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Clone)]
pub(crate) struct Manager {
    tasks: Arc<Mutex<HashMap<String, Task>>>,
}

struct Task {
    state: TaskState,
    result_read: bool,
    started_at_ms: u128,
    finished_at_ms: Option<u128>,
    result_expires_at: Option<Instant>,
    cancellation: Arc<AtomicBool>,
}

impl Task {
    fn finish(&mut self, state: TaskState) {
        self.state = state;
        self.finished_at_ms = Some(now_ms());
        self.result_expires_at = Some(Instant::now() + RETENTION);
    }
}

enum TaskState {
    Running,
    Completed(JsonValue),
    Failed(TaskFailure),
    Cancelled,
}

pub(crate) struct TaskFailure {
    code: String,
    message: String,
    recoverable: bool,
}

impl TaskFailure {
    pub(crate) fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        recoverable: bool,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            recoverable,
        }
    }
}

/// Process-wide, lazily-created executor. Runtime creation must not allocate
/// native worker threads: MCP sessions are client-controlled and may be idle.
fn executor() -> &'static SyncSender<Job> {
    static EXECUTOR: OnceLock<SyncSender<Job>> = OnceLock::new();
    EXECUTOR.get_or_init(|| {
        let (jobs, receiver) = sync_channel::<Job>(QUEUE_CAPACITY);
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..WORKERS {
            let receiver = Arc::clone(&receiver);
            thread::spawn(move || {
                loop {
                    let job = match receiver.lock().recv() {
                        Ok(job) => job,
                        Err(_) => break,
                    };
                    job();
                }
            });
        }
        jobs
    })
}

impl Manager {
    pub(crate) fn new() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::<String, Task>::new())),
        }
    }

    pub(crate) fn start<F>(&self, function: F) -> Result<String, String>
    where
        F: FnOnce(Arc<AtomicBool>) -> Result<JsonValue, TaskFailure> + Send + 'static,
    {
        let id = uuid::Uuid::new_v4().to_string();
        let cancellation = Arc::new(AtomicBool::new(false));
        {
            let mut tasks = self.tasks.lock();
            prune_completed(&mut tasks);
            if tasks
                .values()
                .filter(|task| matches!(task.state, TaskState::Running))
                .count()
                >= MAX_RUNNING
            {
                return Err("too many concurrent tasks".into());
            }
            tasks.insert(
                id.clone(),
                Task {
                    state: TaskState::Running,
                    result_read: false,
                    started_at_ms: now_ms(),
                    finished_at_ms: None,
                    result_expires_at: None,
                    cancellation: Arc::clone(&cancellation),
                },
            );
        }
        let tasks = Arc::clone(&self.tasks);
        let task_id = id.clone();
        // Deadline state is thread-local. Snapshot it while this raw callback
        // still runs on the caller's thread, then restore it in the worker.
        let deadline = crate::deadline::snapshot();
        let job: Job = Box::new(move || {
            if cancellation.load(Ordering::Acquire) {
                return;
            }
            let state = catch_unwind(AssertUnwindSafe(|| {
                let _deadline = crate::deadline::enter_snapshot(deadline);
                match function(Arc::clone(&cancellation)) {
                    Ok(value) => match serde_json::to_vec(&value) {
                        Ok(encoded) if encoded.len() <= RESULT_LIMIT => TaskState::Completed(value),
                        Ok(_) => TaskState::Failed(TaskFailure::new(
                            "RESULT_TOO_LARGE",
                            "task result exceeded 10485760 bytes",
                            false,
                        )),
                        Err(error) => TaskState::Failed(TaskFailure::new(
                            "RESULT_SERIALIZATION_FAILED",
                            error.to_string(),
                            false,
                        )),
                    },
                    Err(error) => TaskState::Failed(error),
                }
            }))
            .unwrap_or_else(|_| {
                TaskState::Failed(TaskFailure::new(
                    "TASK_FAILED",
                    "background task panicked",
                    false,
                ))
            });
            if let Some(task) = tasks.lock().get_mut(&task_id)
                && matches!(task.state, TaskState::Running)
            {
                task.finish(state);
            }
        });
        match executor().try_send(job) {
            Ok(()) => Ok(id),
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.tasks.lock().remove(&id);
                Err("task executor is busy".into())
            }
        }
    }

    pub(crate) fn cancel_all(&self) {
        let mut tasks = self.tasks.lock();
        for task in tasks.values_mut() {
            if matches!(task.state, TaskState::Running) {
                task.cancellation.store(true, Ordering::Release);
                task.finish(TaskState::Cancelled);
            }
        }
    }

    pub(crate) fn session_protected_until(&self, now: Instant) -> Option<Instant> {
        self.tasks
            .lock()
            .values()
            .filter_map(|task| {
                if matches!(task.state, TaskState::Running) {
                    // An unread result from a running task cannot expire sooner;
                    // collecting a result releases an MCP permit and wakes waiters.
                    Some(now + RETENTION)
                } else {
                    task.result_expires_at
                        .filter(|&expiry| !task.result_read && expiry > now)
                }
            })
            .max()
    }

    #[cfg(test)]
    pub(crate) fn set_result_expiry_for_test(&self, id: &str, expiry: Instant) -> bool {
        let mut tasks = self.tasks.lock();
        if let Some(task) = tasks.get_mut(id)
            && task.result_expires_at.is_some()
        {
            task.result_expires_at = Some(expiry);
            true
        } else {
            false
        }
    }
}

pub(crate) fn register(
    lua: &Lua,
    raw: &Table,
    allowed_cli: Arc<Mutex<Vec<String>>>,
    manager: Manager,
) -> mlua::Result<()> {
    let cli: Table = raw.get("cli")?;
    for (name, parse_json) in [("start_text", false), ("start_json", true)] {
        let manager = manager.clone();
        let allowed = Arc::clone(&allowed_cli);
        cli.set(
            name,
            lua.create_function(
                move |lua, (tool, args, opts): (String, Table, Option<Table>)| {
                    if !allowed.lock().iter().any(|candidate| candidate == &tool) {
                        return lua_error(
                            lua,
                            "CLI_NOT_ALLOWED",
                            format!("CLI command '{tool}' is not allowed"),
                            false,
                        );
                    }
                    let args = args
                        .sequence_values::<Value>()
                        .map(|value| value.and_then(|value| value.to_string()))
                        .collect::<mlua::Result<Vec<_>>>()?;
                    let timeout_seconds = opts
                        .as_ref()
                        .and_then(|opts| opts.get::<f64>("timeout").ok());
                    let _deadline = match crate::deadline::enter_transport(timeout_seconds) {
                        Ok(deadline) => deadline,
                        Err(message) => return lua_error(lua, "VALIDATION", message.into(), false),
                    };
                    let cwd = opts.and_then(|opts| opts.get::<String>("cwd").ok());
                    match manager.start(move |cancellation| {
                        run_command(&tool, &args, cwd.as_deref(), parse_json, &cancellation)
                    }) {
                        Ok(id) => Ok((Value::String(lua.create_string(&id)?), Value::Nil)),
                        Err(error) => lua_error(lua, "TOO_MANY_TASKS", error, true),
                    }
                },
            )?,
        )?;
    }

    let task: Table = raw.get("task")?;
    let status_manager = manager.clone();
    task.set("status", lua.create_function(move |lua, id: String| {
        let mut tasks = status_manager.tasks.lock();
        prune_completed(&mut tasks);
        let Some(task) = tasks.get(&id) else { return lua_error(lua, "NOT_FOUND", "unknown task".into(), false) };
        Ok((lua.to_value(&json!({"state":state_name(&task.state),"started_at_ms":task.started_at_ms,"finished_at_ms":task.finished_at_ms}))?, Value::Nil))
    })?)?;

    let result_manager = manager.clone();
    task.set(
        "result",
        lua.create_function(move |lua, id: String| task_result(lua, &result_manager, &id))?,
    )?;

    let wait_manager = manager.clone();
    task.set(
        "wait",
        lua.create_function(move |lua, (id, timeout_ms): (String, Option<u64>)| {
            let requested = Duration::from_millis(timeout_ms.unwrap_or(295_000));
            let Some(timeout) = crate::deadline::effective(requested) else {
                return lua_error(
                    lua,
                    "TIMEOUT",
                    "execution deadline exceeded while waiting for task".into(),
                    true,
                );
            };
            let started = std::time::Instant::now();
            loop {
                if started.elapsed() >= timeout || crate::deadline::expired() {
                    return lua_error(lua, "TIMEOUT", "timed out waiting for task".into(), true);
                }
                let running = wait_manager
                    .tasks
                    .lock()
                    .get(&id)
                    .is_some_and(|task| matches!(task.state, TaskState::Running));
                if !running {
                    return task_result(lua, &wait_manager, &id);
                }
                thread::sleep(Duration::from_millis(20));
            }
        })?,
    )?;

    let cancel_manager = manager.clone();
    task.set(
        "cancel",
        lua.create_function(move |lua, id: String| {
            let mut tasks = cancel_manager.tasks.lock();
            let Some(task) = tasks.get_mut(&id) else {
                return lua_error(lua, "NOT_FOUND", "unknown task".into(), false);
            };
            if matches!(task.state, TaskState::Running) {
                task.cancellation.store(true, Ordering::Release);
                task.finish(TaskState::Cancelled);
                Ok((Value::Boolean(true), Value::Nil))
            } else {
                Ok((Value::Boolean(false), Value::Nil))
            }
        })?,
    )?;

    let test: Table = raw.get("test")?;
    let test_manager = manager;
    test.set(
        "start_task",
        lua.create_function(move |lua, (delay_ms, result): (u64, Value)| {
            let result: JsonValue = lua.from_value(result)?;
            match test_manager.start(move |cancellation| {
                let started = std::time::Instant::now();
                while started.elapsed() < Duration::from_millis(delay_ms) {
                    if cancellation.load(Ordering::Acquire) {
                        return Err(TaskFailure::new("CANCELLED", "task cancelled", false));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(result)
            }) {
                Ok(id) => Ok((Value::String(lua.create_string(&id)?), Value::Nil)),
                Err(error) => lua_error(lua, "TOO_MANY_TASKS", error, true),
            }
        })?,
    )?;
    Ok(())
}

fn task_result(lua: &Lua, manager: &Manager, id: &str) -> mlua::Result<(Value, Value)> {
    let mut tasks = manager.tasks.lock();
    prune_completed(&mut tasks);
    let Some(task) = tasks.get_mut(id) else {
        return lua_error(lua, "NOT_FOUND", "unknown task".into(), false);
    };
    let result = match &task.state {
        TaskState::Running => {
            return lua_error(lua, "NOT_READY", "task still running".into(), true);
        }
        TaskState::Completed(value) => Ok((lua.to_value(value)?, Value::Nil)),
        TaskState::Failed(error) => {
            lua_error(lua, &error.code, error.message.clone(), error.recoverable)
        }
        TaskState::Cancelled => lua_error(lua, "CANCELLED", "task cancelled".into(), false),
    }?;
    task.result_read = true;
    Ok(result)
}

fn run_command(
    tool: &str,
    args: &[String],
    cwd: Option<&str>,
    parse_json: bool,
    cancellation: &AtomicBool,
) -> Result<JsonValue, TaskFailure> {
    let mut command = std::process::Command::new(tool);
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let Some(timeout) = crate::deadline::effective(Duration::MAX) else {
        return Err(TaskFailure::new(
            "TIMEOUT",
            "execution deadline exceeded",
            true,
        ));
    };
    let output = crate::process::capture_cancellable(
        &mut command,
        timeout,
        200 * 1024 * 1024,
        Some(cancellation),
    )
    .map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::TimedOut {
            "TIMEOUT"
        } else {
            "CLI_ERROR"
        };
        TaskFailure::new(code, error.to_string(), true)
    })?;
    if output.timed_out {
        return Err(TaskFailure::new(
            "TIMEOUT",
            format!("CLI command timed out after {}s", timeout.as_secs_f64()),
            true,
        ));
    }
    if output.cancelled {
        return Err(TaskFailure::new("CANCELLED", "task cancelled", false));
    }
    if output.stdout_exceeded {
        return Err(TaskFailure::new(
            "RESULT_TOO_LARGE",
            "CLI output exceeded 209715200 bytes",
            false,
        ));
    }
    if !output.status.success() {
        return Err(TaskFailure::new(
            "CLI_ERROR",
            String::from_utf8_lossy(&output.stderr).to_string(),
            false,
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if parse_json {
        serde_json::from_str(&stdout)
            .map_err(|error| TaskFailure::new("CLI_ERROR", error.to_string(), true))
    } else {
        Ok(JsonValue::String(stdout))
    }
}

fn prune_completed(tasks: &mut HashMap<String, Task>) {
    let now = Instant::now();
    tasks.retain(|_, task| {
        matches!(task.state, TaskState::Running)
            || task.result_expires_at.is_some_and(|expiry| expiry > now)
    });
}

fn state_name(state: &TaskState) -> &'static str {
    match state {
        TaskState::Running => "running",
        TaskState::Completed(_) => "completed",
        TaskState::Failed(_) => "failed",
        TaskState::Cancelled => "cancelled",
    }
}
fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{ExecutionMode, LuaRuntime};

    #[test]
    fn cancelled_queued_task_does_not_run_its_callback() {
        let workers = Manager::new();
        let (ready, started) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        for _ in 0..WORKERS {
            let (release, gate) = std::sync::mpsc::channel();
            releases.push(release);
            let ready = ready.clone();
            workers
                .start(move |_| {
                    ready.send(()).unwrap();
                    let _ = gate.recv();
                    Ok(JsonValue::Null)
                })
                .unwrap();
        }
        for _ in 0..WORKERS {
            started.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        let queued = Manager::new();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_worker = Arc::clone(&ran);
        let id = queued
            .start(move |_| {
                ran_in_worker.store(true, Ordering::Release);
                Ok(JsonValue::Null)
            })
            .unwrap();
        queued.cancel_all();

        // Release one worker and wait for a job queued after the cancelled one.
        let (finished, observed) = std::sync::mpsc::channel();
        workers
            .start(move |_| {
                finished.send(()).unwrap();
                Ok(JsonValue::Null)
            })
            .unwrap();
        releases.pop().unwrap().send(()).unwrap();
        observed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!ran.load(Ordering::Acquire));
        assert!(matches!(
            queued.tasks.lock()[&id].state,
            TaskState::Cancelled
        ));
    }

    #[test]
    fn panicking_job_reports_failure_and_releases_protection_when_read() {
        let runtime = LuaRuntime::new(None).unwrap();
        let manager = runtime.task_manager();
        let id = manager.start(|_| panic!("test worker panic")).unwrap();
        assert!(manager.session_protected_until(Instant::now()).is_some());
        let result = runtime.execute(
            &format!("local _, err = async_task.wait('{id}', 2000); return {{err.code, async_task.status('{id}').state}}"),
            ExecutionMode::ReadOnly,
            "<test>",
        ).unwrap().result;
        assert_eq!(result, json!(["TASK_FAILED", "failed"]));
        assert!(manager.session_protected_until(Instant::now()).is_none());
    }
}
