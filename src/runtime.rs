use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, MultiValue, StdLib, Value, VmState};
use parking_lot::Mutex;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue, json};

struct RawAuthorization {
    bootstrap: bool,
    direct_allowed: bool,
    depth: usize,
}

#[derive(Clone)]
struct RegisteredFunction {
    guarded: bool,
    iterator: bool,
    operation: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionMode {
    ReadOnly,
    Guarded,
}

impl ExecutionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::Guarded => "guarded",
        }
    }
}

pub struct Execution {
    pub output: String,
    pub result: JsonValue,
}

fn record_metric(buffer: &Arc<Mutex<HashMap<String, f64>>>, operation: &str, outcome: &str) {
    *buffer
        .lock()
        .entry(format!("fn.{operation}.{outcome}"))
        .or_default() += 1.0;
}

struct SessionEnvironment {
    table: mlua::Table,
    public_roots: HashSet<String>,
}

// Never clone these globals wholesale into the untrusted session environment.
const SESSION_BLOCKED_GLOBALS: &[&str] = &[
    "io", "os", "debug", "package", "require", "dofile", "loadfile", "load",
];

// Extend this allowlist to expose individual standard-library functions.
// Each library is projected into a fresh table, without its metatable.
const SESSION_LIBRARY_EXPORTS: &[(&str, &[&str])] = &[("os", &["date"])];

pub struct LuaRuntime {
    lua: Lua,
    output: Arc<Mutex<String>>,
    mode: Arc<Mutex<ExecutionMode>>,
    store: crate::storage::Store,
    allowed_cli: Arc<Mutex<Vec<String>>>,
    secret_lifetime: Arc<std::sync::atomic::AtomicBool>,
    raw_authorization: Arc<Mutex<RawAuthorization>>,
    function_registry: Arc<Mutex<HashMap<String, RegisteredFunction>>>,
    metric_buffer: Arc<Mutex<HashMap<String, f64>>>,
    session_env: Arc<Mutex<Option<SessionEnvironment>>>,
    _vfs: Arc<tempfile::TempDir>,
    _exposures: Arc<Mutex<Vec<tempfile::TempDir>>>,
    _blobs: crate::blob::BlobStore,
    ingest: crate::ingest::IngestStore,
    tasks: crate::tasks::Manager,
    loaded_services: crate::services::LoadReport,
}

impl Drop for LuaRuntime {
    fn drop(&mut self) {
        self.tasks.cancel_all();
        // Command secret entries hold only weak runtime state; pruning here
        // gives session eviction deterministic registry cleanup.
        self.secret_lifetime
            .store(false, std::sync::atomic::Ordering::Release);
        crate::secrets::cleanup();
    }
}

impl LuaRuntime {
    pub fn new(service_dir: Option<&Path>) -> Result<Self> {
        Self::build(service_dir, None, false, None, true)
    }

    /// Return the schema map produced by the trusted capabilities discovery.
    /// This deliberately invokes introspection only; no provider operation runs.
    pub fn discovered_schemas(&self) -> Result<BTreeMap<String, JsonValue>> {
        let raw: mlua::Function = self.lua.globals().get("_raw_schemas")?;
        let schemas: mlua::Table = raw.call(())?;
        let mut result = BTreeMap::new();
        for pair in schemas.pairs::<String, Value>() {
            let (path, schema) = pair?;
            let mut schema: JsonValue = self.lua.from_value(schema)?;
            // Lua cannot distinguish `{}` as an empty map from an empty list.
            // Schema list fields are unambiguous, so normalize only those fields
            // for JSON consumers; ordinary Lua values retain their usual shape.
            normalize_schema_empty_arrays(&mut schema);
            result.insert(path, schema);
        }
        Ok(result)
    }

    /// Whether a dotted public path resolves to a Lua function.
    pub fn is_callable_path(&self, path: &str) -> Result<bool> {
        let mut value = Value::Table(self.lua.globals());
        for part in path.split('.') {
            let Value::Table(table) = value else {
                return Ok(false);
            };
            value = table.get::<Value>(part)?;
        }
        Ok(matches!(value, Value::Function(_)))
    }

    pub fn loaded_services(&self) -> &crate::services::LoadReport {
        &self.loaded_services
    }

    pub fn global_field_json(&self, root: &str, field: &str) -> Result<Option<JsonValue>> {
        let value = self.lua.globals().get::<Value>(root)?;
        let Value::Table(table) = value else {
            return Ok(None);
        };
        let value = table.get::<Value>(field)?;
        if matches!(value, Value::Nil) {
            return Ok(None);
        }
        Ok(Some(self.lua.from_value(value)?))
    }

    pub fn new_with_options(service_dir: Option<&Path>, test_runtime: bool) -> Result<Self> {
        Self::build(service_dir, None, test_runtime, None, true)
    }

    /// Construct a test runtime that loads only one pack from `service_dir`.
    pub fn new_with_service_for_tests(service_dir: &Path, service_name: &str) -> Result<Self> {
        Self::build(Some(service_dir), Some(service_name), true, None, true)
    }

    /// Construct a runtime that loads only one pack from `service_dir`.
    pub fn new_for_service(service_dir: &Path, service_name: &str) -> Result<Self> {
        Self::build(Some(service_dir), Some(service_name), false, None, true)
    }

    /// Construct the restricted environment used for generated session code.
    /// This is public for integration tests and embedders; MCP uses `new_mcp`.
    pub fn new_session(service_dir: Option<&Path>) -> Result<Self> {
        Self::build(service_dir, None, false, None, false)
    }

    pub fn new_persistent(service_dir: Option<&Path>, store_path: &Path) -> Result<Self> {
        Self::build(service_dir, None, false, Some(store_path), true)
    }

    pub(crate) fn new_mcp(service_dir: Option<&Path>, store_path: Option<&Path>) -> Result<Self> {
        Self::build(service_dir, None, false, store_path, false)
    }

    fn build(
        service_dir: Option<&Path>,
        selected_service: Option<&str>,
        test_runtime: bool,
        store_path: Option<&Path>,
        allow_direct_raw: bool,
    ) -> Result<Self> {
        let mut runtime = Self::build_core(test_runtime, store_path)?;
        if let Some(path) = service_dir {
            runtime.loaded_services =
                crate::services::load_named(&runtime.lua, path, selected_service)?;
            runtime.discover_allowed_cli()?;
        }
        runtime.finish_raw_authorization(allow_direct_raw);
        // Hooks must capture the raw Lua implementations before the wrapper
        // pass. The public snippets.save/delete functions are then wrapped
        // once, rather than traversing nested wrappers and double-counting
        // their metrics.
        runtime.install_snippet_hooks()?;
        // Build the public wrappers before projecting them into session code.
        // Saved snippets are compiled afterwards against that projection, so
        // their closures cannot retain trusted bootstrap globals.
        runtime.install_security_wrappers()?;
        if !allow_direct_raw {
            runtime.install_session_environment()?;
        }
        let snippet_environment = runtime
            .session_env
            .lock()
            .as_ref()
            .map(|environment| environment.table.clone());
        crate::storage::restore_lua_snippets(&runtime.lua, &runtime.store, snippet_environment)?;
        // Restored snippets add public functions after the first pass.
        runtime.install_security_wrappers()?;
        Ok(runtime)
    }

    #[cfg(feature = "mcp-client")]
    pub(crate) fn with_trusted_bootstrap<T>(
        store_path: Option<&Path>,
        evaluate: impl FnOnce(&Lua) -> Result<T>,
    ) -> Result<T> {
        let runtime = Self::build_core(false, store_path)?;
        evaluate(&runtime.lua)
    }

    fn build_core(test_runtime: bool, store_path: Option<&Path>) -> Result<Self> {
        let lua = if test_runtime {
            // Service tests are trusted and intentionally retain the complete
            // standard library, including debug/dofile helpers used by fixtures.
            unsafe { Lua::unsafe_new() }
        } else {
            // The VM itself is safe: unsafe Lua libraries and C module loading
            // are unavailable even to trusted service code.
            Lua::new_with(StdLib::ALL_SAFE, LuaOptions::default())?
        };
        let vfs = Arc::new(
            tempfile::Builder::new()
                .prefix(concat!(env!("CARGO_PKG_NAME"), "-vfs-"))
                .tempdir()?,
        );
        let exposures = Arc::new(Mutex::new(Vec::new()));
        let blobs = crate::blob::BlobStore::new();
        let ingest = crate::ingest::IngestStore::new(Arc::clone(&vfs));
        let store = crate::storage::Store::open(store_path)?;
        let runtime = Self {
            lua,
            output: Arc::new(Mutex::new(String::new())),
            mode: Arc::new(Mutex::new(ExecutionMode::ReadOnly)),
            store: store.clone(),
            allowed_cli: Arc::new(Mutex::new(Vec::new())),
            secret_lifetime: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            raw_authorization: Arc::new(Mutex::new(RawAuthorization {
                bootstrap: true,
                direct_allowed: false,
                depth: 0,
            })),
            function_registry: Arc::new(Mutex::new(HashMap::new())),
            metric_buffer: Arc::new(Mutex::new(HashMap::new())),
            session_env: Arc::new(Mutex::new(None)),
            _vfs: Arc::clone(&vfs),
            _exposures: Arc::clone(&exposures),
            _blobs: blobs.clone(),
            ingest: ingest.clone(),
            tasks: crate::tasks::Manager::new(),
            loaded_services: crate::services::LoadReport::default(),
        };
        runtime.install_core(vfs, exposures, blobs, ingest, store)?;
        Ok(runtime)
    }

    fn install_core(
        &self,
        vfs: Arc<tempfile::TempDir>,
        exposures: Arc<Mutex<Vec<tempfile::TempDir>>>,
        blobs: crate::blob::BlobStore,
        ingest: crate::ingest::IngestStore,
        store: crate::storage::Store,
    ) -> Result<()> {
        let globals = self.lua.globals();
        // Keep the Lua discovery validator aligned with the checked-in JSON
        // Schema instead of duplicating its required/property declarations.
        let capability_schema: JsonValue =
            serde_json::from_str(include_str!("assets/capabilities.schema.json"))
                .expect("embedded capabilities schema must be valid JSON");
        globals.set(
            "__capabilities_schema",
            self.lua.to_value(&capability_schema)?,
        )?;
        let output = self.output.clone();
        globals.set(
            "print",
            self.lua.create_function(move |_, values: MultiValue| {
                let mut rendered = Vec::with_capacity(values.len());
                for value in values {
                    rendered.push(match value {
                        Value::String(s) => s.to_string_lossy().to_string(),
                        other => other.to_string()?,
                    });
                }
                let mut out = output.lock();
                out.push_str(&rendered.join("\t"));
                out.push('\n');
                Ok(())
            })?,
        )?;

        let raw = self.lua.create_table()?;
        let mode = self.mode.clone();
        raw.set(
            "exec_mode",
            self.lua
                .create_function(move |_, ()| Ok(mode.lock().as_str()))?,
        )?;
        for namespace in [
            "auth", "blob", "cli", "graphql", "http", "ingest", "kv", "secrets", "snippets",
            "task", "test", "url", "vfs",
        ] {
            raw.set(namespace, self.lua.create_table()?)?;
        }

        let unavailable = |name: &'static str| {
            self.lua.create_function(move |lua, _: MultiValue| {
                let error = lua.create_table()?;
                error.set("code", "NOT_IMPLEMENTED")?;
                error.set(
                    "message",
                    format!("{name} is not available in this runtime yet"),
                )?;
                error.set("recoverable", false)?;
                Ok((Value::Nil, error))
            })
        };
        let raw_table: mlua::Table = raw.clone();
        for (namespace, functions) in [
            ("blob", &["from_cli", "from_http", "len"][..]),
            ("cli", &["json", "start_json", "text"][..]),
            ("graphql", &["list", "request"][..]),
            ("http", &["list", "request"][..]),
            ("vfs", &["expose", "write_blob", "write_text"][..]),
        ] {
            let table: mlua::Table = raw_table.get(namespace)?;
            for function in functions {
                table.set(
                    *function,
                    unavailable(Box::leak(
                        format!("sys.{namespace}.{function}").into_boxed_str(),
                    ))?,
                )?;
            }
        }

        crate::secrets::register(
            &self.lua,
            &raw_table,
            Arc::clone(&self.allowed_cli),
            Arc::clone(&self.secret_lifetime),
        )?;

        let auth: mlua::Table = raw_table.get("auth")?;
        auth.set(
            "basic",
            self.lua
                .create_function(|lua, (username, password): (Value, Value)| {
                    let reference = lua.create_table()?;
                    reference.set("kind", "basic")?;
                    reference.set("username", username)?;
                    reference.set("password", password)?;
                    Ok(reference)
                })?,
        )?;
        auth.set(
            "bearer",
            self.lua.create_function(|lua, token: Value| {
                let reference = lua.create_table()?;
                reference.set("kind", "bearer")?;
                reference.set("token", token)?;
                Ok(reference)
            })?,
        )?;

        let url: mlua::Table = raw_table.get("url")?;
        url.set(
            "query_escape",
            self.lua.create_function(|_, value: String| {
                Ok(percent_encode(&value, UrlEncoding::Query))
            })?,
        )?;
        url.set(
            "path_escape",
            self.lua.create_function(|_, value: String| {
                Ok(percent_encode(&value, UrlEncoding::Path))
            })?,
        )?;
        url.set(
            "query_unescape",
            self.lua
                .create_function(|lua, value: String| match percent_decode(&value, true) {
                    Ok(decoded) => Ok((Value::String(lua.create_string(&decoded)?), Value::Nil)),
                    Err(message) => url_decode_error(lua, &value, message),
                })?,
        )?;
        url.set(
            "path_unescape",
            self.lua
                .create_function(|lua, value: String| match percent_decode(&value, false) {
                    Ok(decoded) => Ok((Value::String(lua.create_string(&decoded)?), Value::Nil)),
                    Err(message) => url_decode_error(lua, &value, message),
                })?,
        )?;
        let test_api: mlua::Table = raw_table.get("test")?;
        let mode = self.mode.clone();
        test_api.set(
            "set_mode",
            self.lua.create_function(move |_, value: String| {
                *mode.lock() = if value == "guarded" {
                    ExecutionMode::Guarded
                } else {
                    ExecutionMode::ReadOnly
                };
                Ok(true)
            })?,
        )?;

        crate::storage::register_lua(&self.lua, &raw_table, store)?;

        let cli_api: mlua::Table = raw_table.get("cli")?;
        let allowed = Arc::clone(&self.allowed_cli);
        cli_api.set(
            "text",
            self.lua.create_function(
                move |lua, (tool, args, opts): (String, mlua::Table, Option<mlua::Table>)| {
                    run_cli(lua, &allowed, &tool, args, opts, false)
                },
            )?,
        )?;
        let allowed = Arc::clone(&self.allowed_cli);
        cli_api.set(
            "json",
            self.lua.create_function(
                move |lua, (tool, args, opts): (String, mlua::Table, Option<mlua::Table>)| {
                    run_cli(lua, &allowed, &tool, args, opts, true)
                },
            )?,
        )?;
        let tasks = self.tasks.clone();
        crate::http::register(&self.lua, &raw_table, tasks.clone())?;
        crate::ingest::register(&self.lua, &raw_table, ingest)?;
        crate::blob::register(
            &self.lua,
            &raw_table,
            blobs.clone(),
            Arc::clone(&self.allowed_cli),
        )?;
        crate::tasks::register(&self.lua, &raw_table, Arc::clone(&self.allowed_cli), tasks)?;
        crate::vfs::register(&self.lua, &raw_table, vfs, exposures, blobs)?;
        #[cfg(feature = "mcp-client")]
        crate::mcp_client::register(&self.lua, &raw_table)?;
        globals.set("sys", raw)?;
        self.install_raw_guards()?;

        let json_api = self.lua.create_table()?;
        json_api.set(
            "encode",
            self.lua
                .create_function(|lua, (value, pretty): (Value, Option<bool>)| {
                    let value = match lua_value_to_json(value) {
                        Ok(value) => value,
                        Err(error) => {
                            let (value, err) =
                                lua_error(lua, "JSON_ENCODE_FAILED", error.to_string(), false)?;
                            return Ok(MultiValue::from_vec(vec![value, err]));
                        }
                    };
                    let encoded = if pretty.unwrap_or(false) {
                        serde_json::to_string_pretty(&value)
                    } else {
                        serde_json::to_string(&value)
                    };
                    match encoded {
                        Ok(encoded) => Ok(MultiValue::from_vec(vec![Value::String(
                            lua.create_string(&encoded)?,
                        )])),
                        Err(error) => {
                            let (value, err) =
                                lua_error(lua, "JSON_ENCODE_FAILED", error.to_string(), false)?;
                            Ok(MultiValue::from_vec(vec![value, err]))
                        }
                    }
                })?,
        )?;
        json_api.set(
            "decode",
            self.lua.create_function(|lua, value: Value| match value {
                Value::String(text) => match text.to_str() {
                    Ok(text) => match serde_json::from_str::<JsonValue>(&text) {
                        Ok(value) => {
                            Ok(MultiValue::from_vec(vec![json_value_to_lua(lua, &value)?]))
                        }
                        Err(error) => codec_error(lua, "JSON_DECODE_FAILED", error),
                    },
                    Err(error) => codec_error(lua, "JSON_DECODE_FAILED", error),
                },
                _ => codec_error(
                    lua,
                    "INVALID_FIELD_VALUE",
                    "json.decode: json_string must be a string",
                ),
            })?,
        )?;
        json_api.set(
            "_empty_array",
            self.lua.create_function(|lua, ()| {
                let table = lua.create_table()?;
                let metatable = lua.create_table()?;
                metatable.set("__mcp_json_array", true)?;
                table.set_metatable(Some(metatable))?;
                Ok(table)
            })?,
        )?;
        json_api.set(
            "_mark_array",
            self.lua.create_function(|lua, table: mlua::Table| {
                let metatable = table.metatable().unwrap_or(lua.create_table()?);
                metatable.set("__mcp_json_array", true)?;
                table.set_metatable(Some(metatable))?;
                Ok(table)
            })?,
        )?;
        globals.set("json", json_api)?;

        let yaml_api = self.lua.create_table()?;
        yaml_api.set(
            "encode",
            self.lua.create_function(|lua, value: Value| {
                let value = match lua_value_to_json(value) {
                    Ok(value) => value,
                    Err(error) => {
                        let (value, err) =
                            lua_error(lua, "YAML_ENCODE_FAILED", error.to_string(), false)?;
                        return Ok(MultiValue::from_vec(vec![value, err]));
                    }
                };
                match serde_yaml::to_string(&value) {
                    Ok(encoded) => Ok(MultiValue::from_vec(vec![Value::String(
                        lua.create_string(&encoded)?,
                    )])),
                    Err(error) => {
                        let (value, err) =
                            lua_error(lua, "YAML_ENCODE_FAILED", error.to_string(), false)?;
                        Ok(MultiValue::from_vec(vec![value, err]))
                    }
                }
            })?,
        )?;
        yaml_api.set(
            "decode",
            self.lua.create_function(|lua, value: Value| match value {
                Value::String(text) => match text.to_str() {
                    Ok(text) => match serde_yaml::from_str::<JsonValue>(&text) {
                        Ok(value) => Ok(MultiValue::from_vec(vec![lua.to_value(&value)?])),
                        Err(error) => codec_error(lua, "YAML_DECODE_FAILED", error),
                    },
                    Err(error) => codec_error(lua, "YAML_DECODE_FAILED", error),
                },
                _ => codec_error(
                    lua,
                    "INVALID_FIELD_VALUE",
                    "yaml.decode: yaml_string must be a string",
                ),
            })?,
        )?;
        globals.set("yaml", yaml_api)?;

        let base64_api = self.lua.create_table()?;
        base64_api.set(
            "encode",
            self.lua.create_function(|lua, value: Value| match value {
                Value::String(bytes) => {
                    let encoded = BASE64_STANDARD.encode(bytes.as_bytes());
                    Ok(MultiValue::from_vec(vec![Value::String(
                        lua.create_string(encoded)?,
                    )]))
                }
                _ => codec_error(
                    lua,
                    "INVALID_FIELD_VALUE",
                    "base64.encode: bytes must be a string",
                ),
            })?,
        )?;
        base64_api.set(
            "decode",
            self.lua.create_function(|lua, value: Value| match value {
                Value::String(text) => match BASE64_STANDARD.decode(text.as_bytes()) {
                    Ok(bytes) => Ok(MultiValue::from_vec(vec![Value::String(
                        lua.create_string(bytes)?,
                    )])),
                    Err(error) => codec_error(lua, "BASE64_DECODE_FAILED", error),
                },
                _ => codec_error(
                    lua,
                    "INVALID_FIELD_VALUE",
                    "base64.decode: text must be a string",
                ),
            })?,
        )?;
        globals.set("base64", base64_api)?;

        globals.set("__runtime", self.lua.create_table()?)?;

        // The core Lua API has one source of truth: the modular preload files.
        // Keep their load order explicit because later modules may depend on
        // namespaces installed by earlier ones.
        for (name, source) in [
            ("@core/helpers.lua", include_str!("preload/helpers.lua")),
            ("@core/errutil.lua", include_str!("preload/errutil.lua")),
        ] {
            self.lua.load(source).set_name(name).exec()?;
        }
        self.lua
            .load(include_str!("preload/store.lua"))
            .set_name("@core/kv.lua")
            .exec()?;
        self.lua
            .load(include_str!("preload/snippets.lua"))
            .set_name("@core/snippets.lua")
            .exec()?;
        self.lua
            .load(include_str!("preload/test.lua"))
            .set_name("@core/test.lua")
            .exec()?;
        self.lua
            .load(include_str!("preload/task.lua"))
            .set_name("@core/task.lua")
            .exec()?;
        for (name, source) in [
            ("@core/vfs.lua", include_str!("preload/vfs.lua")),
            ("@core/ingest.lua", include_str!("preload/ingest.lua")),
            (
                "@core/capabilities.lua",
                include_str!("preload/capabilities.lua"),
            ),
        ] {
            self.lua.load(source).set_name(name).exec()?;
        }
        Ok(())
    }

    fn install_raw_guards(&self) -> Result<()> {
        let raw: mlua::Table = self.lua.globals().get("sys")?;
        self.wrap_raw_table(raw, "sys")
    }

    fn wrap_raw_table(&self, table: mlua::Table, prefix: &str) -> Result<()> {
        let entries = table
            .pairs::<String, Value>()
            .collect::<mlua::Result<Vec<_>>>()?;
        for (name, value) in entries {
            let operation = format!("{prefix}.{name}");
            match value {
                Value::Function(original) => {
                    let authorization = Arc::clone(&self.raw_authorization);
                    let operation_for_error = operation.clone();
                    let guard = self.lua.create_function(move |lua, args: MultiValue| {
                        let allowed = {
                            let state = authorization.lock();
                            state.bootstrap || state.direct_allowed || state.depth > 0
                        };
                        if !allowed {
                            let error = lua.create_table()?;
                            error.set("code", "RAW_OUTSIDE_SCHEMA")?;
                            error.set(
                                "message",
                                format!(
                                    "{operation_for_error} is internal; call a schema-backed public function"
                                ),
                            )?;
                            error.set("recoverable", false)?;
                            let context = lua.create_table()?;
                            context.set("operation", operation_for_error.as_str())?;
                            error.set("context", context)?;
                            return Ok(MultiValue::from_vec(vec![
                                Value::Nil,
                                Value::Table(error),
                            ]));
                        }
                        original.call::<MultiValue>(args)
                    })?;
                    table.set(name, guard)?;
                }
                Value::Table(child) => self.wrap_raw_table(child, &operation)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn finish_raw_authorization(&self, direct_allowed: bool) {
        let mut state = self.raw_authorization.lock();
        state.bootstrap = false;
        state.direct_allowed = direct_allowed;
    }

    fn install_security_wrappers(&self) -> Result<()> {
        Self::install_security_wrappers_on(
            &self.lua,
            Arc::clone(&self.mode),
            Arc::clone(&self.raw_authorization),
            self.store.clone(),
            Arc::clone(&self.metric_buffer),
            Arc::clone(&self.function_registry),
            Arc::clone(&self.session_env),
        )
    }

    fn install_security_wrappers_on(
        lua: &Lua,
        mode: Arc<Mutex<ExecutionMode>>,
        authorization: Arc<Mutex<RawAuthorization>>,
        _store: crate::storage::Store,
        metric_buffer: Arc<Mutex<HashMap<String, f64>>>,
        registry: Arc<Mutex<HashMap<String, RegisteredFunction>>>,
        session_env: Arc<Mutex<Option<SessionEnvironment>>>,
    ) -> Result<()> {
        let globals = lua.globals();
        let mut namespaces = Vec::new();
        let mut seen = Vec::new();
        for pair in globals.pairs::<Value, Value>() {
            let (_, value) = pair?;
            collect_schema_namespaces(value, &mut seen, &mut namespaces)?;
        }

        for namespace in namespaces {
            let schema: mlua::Table = namespace.get("__schema")?;
            let schema_namespace: String = schema.get("namespace")?;
            let functions: mlua::Table = schema.get("functions")?;
            for descriptor in functions.sequence_values::<mlua::Table>() {
                let descriptor = descriptor?;
                let Some(name) = descriptor.get::<Option<String>>("name")? else {
                    continue;
                };
                // Registry membership is core-owned wrapper bookkeeping.  Do
                // not annotate the service-owned schema descriptor: it is part
                // of the public capability contract and must remain unchanged.
                // A snippet replacement removes its path from this registry
                // before calling this installer, allowing just that operation
                // to be wrapped again.
                // Operation paths are core-owned identities. Deriving them from the
                // fully-qualified schema namespace keeps nested resources distinct and
                // prevents service metadata from overriding metric/policy keys.
                let operation = format!("{schema_namespace}.{name}");
                if registry.lock().contains_key(&operation) {
                    continue;
                }
                let Ok(original) = namespace.get::<mlua::Function>(name.as_str()) else {
                    continue;
                };
                let guarded = descriptor.get::<bool>("guarded").map_err(|_| {
                    anyhow::anyhow!("{operation} schema must declare guarded as a boolean")
                })?;
                let iterator = descriptor
                    .get::<Option<String>>("returns_contract")?
                    .as_deref()
                    == Some("core.iter");
                let registered = RegisteredFunction {
                    guarded,
                    iterator,
                    operation: operation.clone(),
                };
                let registered_for_call = registered.clone();
                let mode_for_call = Arc::clone(&mode);
                let auth_for_call = Arc::clone(&authorization);
                let metrics_for_call = Arc::clone(&metric_buffer);
                let operation_for_call = operation.clone();
                let original_for_call = original.clone();
                let wrapper = lua.create_function(move |lua, args: MultiValue| {
                    if registered_for_call.guarded
                        && *mode_for_call.lock() != ExecutionMode::Guarded
                    {
                        record_metric(&metrics_for_call, &operation_for_call, "blocked");
                        return mutation_blocked(lua, &operation_for_call);
                    }
                    record_metric(&metrics_for_call, &operation_for_call, "calls");
                    let result = {
                        let _scope = RawScope::enter(Arc::clone(&auth_for_call));
                        original_for_call.call::<MultiValue>(args)
                    };
                    let mut values = match result {
                        Ok(values) => values,
                        Err(error) => {
                            record_metric(&metrics_for_call, &operation_for_call, "err");
                            return Err(error);
                        }
                    };
                    if (values.len() >= 2)
                        && !matches!(values.get(1), Some(Value::Nil) | None)
                        && (registered_for_call.operation == operation_for_call)
                    {
                        record_metric(&metrics_for_call, &operation_for_call, "err");
                    }
                    if registered_for_call.iterator
                        && let Some(Value::Function(iterator_fn)) = values.front().cloned()
                    {
                        let iterator_auth = Arc::clone(&auth_for_call);
                        let iterator_wrapper =
                            lua.create_function(move |_, iterator_args: MultiValue| {
                                let _scope = RawScope::enter(Arc::clone(&iterator_auth));
                                iterator_fn.call::<MultiValue>(iterator_args)
                            })?;
                        *values.front_mut().expect("iterator result is present") =
                            Value::Function(iterator_wrapper);
                    }
                    Ok(values)
                })?;
                namespace.set(name, wrapper)?;
                registry.lock().insert(operation, registered);
            }
        }
        refresh_session_environment(lua, &session_env)?;
        Ok(())
    }

    fn install_snippet_hooks(&self) -> Result<()> {
        let snippets: mlua::Table = self.lua.globals().get("snippets")?;
        let original_save: mlua::Function = snippets.get("save")?;
        let mode = Arc::clone(&self.mode);
        let authorization = Arc::clone(&self.raw_authorization);
        let store = self.store.clone();
        let registry = Arc::clone(&self.function_registry);
        let metric_buffer = Arc::clone(&self.metric_buffer);
        let session_env = Arc::clone(&self.session_env);
        snippets.set(
            "save",
            self.lua
                .create_function(move |lua, definition: mlua::Table| {
                    let path = definition
                        .get::<Option<String>>("path")?
                        .or_else(|| {
                            let namespace =
                                definition.get::<Option<String>>("namespace").ok()??;
                            let name = definition.get::<Option<String>>("name").ok()??;
                            Some(format!("{namespace}.{name}"))
                        })
                        .ok_or_else(|| {
                            mlua::Error::runtime("snippet definition requires namespace and name")
                        })?;
                    let environment = session_env
                        .lock()
                        .as_ref()
                        .map(|environment| environment.table.clone());
                    let result: MultiValue = match environment {
                        Some(environment) => original_save.call((definition, environment))?,
                        None => original_save.call(definition)?,
                    };
                    if matches!(result.front(), Some(Value::Boolean(true))) {
                        registry.lock().remove(&path);
                        Self::install_security_wrappers_on(
                            lua,
                            Arc::clone(&mode),
                            Arc::clone(&authorization),
                            store.clone(),
                            Arc::clone(&metric_buffer),
                            Arc::clone(&registry),
                            Arc::clone(&session_env),
                        )
                        .map_err(mlua::Error::external)?;
                    }
                    Ok(result)
                })?,
        )?;
        let original_delete: mlua::Function = snippets.get("delete")?;
        let mode = Arc::clone(&self.mode);
        let authorization = Arc::clone(&self.raw_authorization);
        let store = self.store.clone();
        let registry = Arc::clone(&self.function_registry);
        let metric_buffer = Arc::clone(&self.metric_buffer);
        let session_env = Arc::clone(&self.session_env);
        snippets.set(
            "delete",
            self.lua.create_function(move |lua, args: MultiValue| {
                let mut values = args.clone().into_iter();
                let namespace = match values.next() {
                    Some(Value::String(value)) => value.to_string_lossy().to_owned(),
                    _ => return Err(mlua::Error::runtime("snippet delete requires namespace")),
                };
                let path = match values.next() {
                    Some(Value::String(name)) => format!("{namespace}.{}", name.to_string_lossy()),
                    None | Some(Value::Nil) => namespace,
                    _ => return Err(mlua::Error::runtime("snippet delete name must be a string")),
                };
                let result: MultiValue = original_delete.call(args)?;
                if matches!(result.front(), Some(Value::Boolean(true))) {
                    registry.lock().remove(&path);
                    Self::install_security_wrappers_on(
                        lua,
                        Arc::clone(&mode),
                        Arc::clone(&authorization),
                        store.clone(),
                        Arc::clone(&metric_buffer),
                        Arc::clone(&registry),
                        Arc::clone(&session_env),
                    )
                    .map_err(mlua::Error::external)?;
                }
                Ok(result)
            })?,
        )?;
        Ok(())
    }

    fn install_session_environment(&self) -> Result<()> {
        *self.session_env.lock() = Some(SessionEnvironment {
            table: self.lua.create_table()?,
            public_roots: HashSet::new(),
        });
        refresh_session_environment(&self.lua, &self.session_env)
    }

    fn discover_allowed_cli(&self) -> Result<()> {
        let globals = self.lua.globals();
        let mut commands = Vec::new();
        for pair in globals.pairs::<Value, Value>() {
            let (_, value) = pair?;
            let Value::Table(namespace) = value else {
                continue;
            };
            let Ok(list) = namespace.get::<mlua::Table>("__allowed_cli_commands") else {
                continue;
            };
            for command in list.sequence_values::<String>() {
                commands.push(command?);
            }
        }
        commands.sort();
        commands.dedup();
        *self.allowed_cli.lock() = commands;
        Ok(())
    }

    pub(crate) fn task_manager(&self) -> &crate::tasks::Manager {
        &self.tasks
    }

    fn flush_metrics(&self) -> Result<()> {
        let metrics = std::mem::take(&mut *self.metric_buffer.lock());
        self.store.increment_metrics_batch(&metrics)
    }

    pub fn execute(&self, code: &str, mode: ExecutionMode, chunk_name: &str) -> Result<Execution> {
        self.execute_with_timeout(code, mode, chunk_name, None)
    }

    pub fn execute_with_timeout(
        &self,
        code: &str,
        mode: ExecutionMode,
        chunk_name: &str,
        timeout: Option<std::time::Duration>,
    ) -> Result<Execution> {
        if code.trim().is_empty() {
            bail!("Lua code is required on stdin");
        }
        *self.mode.lock() = mode;
        self.output.lock().clear();
        if let Some(timeout) = timeout {
            let deadline = std::time::Instant::now() + timeout;
            self.lua.set_hook(
                HookTriggers::new().every_nth_instruction(10_000),
                move |_, _| {
                    if std::time::Instant::now() >= deadline {
                        return Err(mlua::Error::runtime(format!(
                            "execution timeout after {}ms - increase timeout_ms or optimize script",
                            timeout.as_millis()
                        )));
                    }
                    Ok(VmState::Continue)
                },
            )?;
        }
        let _deadline = crate::deadline::enter(timeout);
        let mut chunk = self.lua.load(code).set_name(chunk_name);
        if let Some(environment) = self.session_env.lock().as_ref() {
            chunk = chunk.set_environment(environment.table.clone());
        }
        let evaluation: mlua::Result<MultiValue> = chunk.eval();
        self.lua.remove_hook();
        self.flush_metrics()?;
        let values = evaluation.with_context(|| format!("Lua execution failed in {chunk_name}"))?;
        let mut results = values
            .into_iter()
            .map(|value| {
                lua_value_to_json(value.clone())
                    .unwrap_or_else(|_| json!(value.to_string().unwrap_or_default()))
            })
            .collect::<Vec<JsonValue>>();
        while results.last().is_some_and(JsonValue::is_null) {
            results.pop();
        }
        let result = match results.len() {
            0 => JsonValue::Null,
            1 => results.pop().expect("one result"),
            _ => JsonValue::Array(results),
        };
        Ok(Execution {
            output: self.output.lock().clone(),
            result,
        })
    }

    pub fn list_sys_primitives(&self) -> Result<Vec<(String, Vec<String>)>> {
        let raw: mlua::Table = self.lua.globals().get("sys")?;
        let mut namespaces = Vec::new();
        let mut root_functions = Vec::new();
        for pair in raw.pairs::<String, Value>() {
            let (name, value) = pair?;
            match value {
                Value::Function(_) => root_functions.push(name),
                Value::Table(table) => {
                    let mut functions = Vec::new();
                    for child in table.pairs::<String, Value>() {
                        let (child_name, child_value) = child?;
                        if matches!(child_value, Value::Function(_)) {
                            functions.push(child_name);
                        }
                    }
                    if !functions.is_empty() {
                        functions.sort();
                        namespaces.push((format!("sys.{name}"), functions));
                    }
                }
                _ => {}
            }
        }
        if !root_functions.is_empty() {
            root_functions.sort();
            namespaces.push(("sys".to_owned(), root_functions));
        }
        namespaces.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(namespaces)
    }

    pub fn eligible_function_paths(&self) -> Result<Vec<String>> {
        let globals = self.lua.globals();
        let mut out = Vec::new();
        let mut seen = Vec::new();
        for pair in globals.pairs::<Value, Value>() {
            let (_, value) = pair?;
            self.collect_schema_function_paths(value, &mut seen, &mut out)?;
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn collect_schema_function_paths(
        &self,
        value: Value,
        seen: &mut Vec<mlua::Table>,
        out: &mut Vec<String>,
    ) -> Result<()> {
        let Value::Table(table) = value else {
            return Ok(());
        };
        if seen.iter().any(|existing| existing == &table) {
            return Ok(());
        }
        seen.push(table.clone());

        if let Ok(schema) = table.get::<mlua::Table>("__schema") {
            let namespace = schema.get::<Option<String>>("namespace")?;
            if let Some(namespace) = namespace.filter(|namespace| !namespace.starts_with("__"))
                && let Ok(functions) = schema.get::<mlua::Table>("functions")
            {
                for descriptor in functions.sequence_values::<mlua::Table>() {
                    let descriptor = descriptor?;
                    let name = descriptor.get::<Option<String>>("name")?;
                    if let Some(name) = name.filter(|name| !name.is_empty()) {
                        // Match wrapper registration: paths are derived rather than
                        // accepted from mutable service schema metadata.
                        out.push(format!("{namespace}.{name}"));
                    }
                }
            }
        }

        for pair in table.pairs::<Value, Value>() {
            let (key, child) = pair?;
            if matches!(key, Value::String(ref key) if key.as_bytes() == b"__schema") {
                continue;
            }
            if matches!(child, Value::Table(_)) {
                self.collect_schema_function_paths(child, seen, out)?;
            }
        }
        Ok(())
    }

    pub fn ingest_text(&self, text: &str) -> Result<String> {
        self.ingest.store(text).map_err(anyhow::Error::msg)
    }

    /// Captured print output, including output produced before a failed execution.
    pub fn captured_output(&self) -> String {
        self.output.lock().clone()
    }

    pub(crate) fn set_server_id(&self, server_id: &str) -> Result<()> {
        let runtime: mlua::Table = self.lua.globals().get("__runtime")?;
        runtime.set("server_id", server_id)?;
        Ok(())
    }
}

struct RawScope {
    authorization: Arc<Mutex<RawAuthorization>>,
}

impl RawScope {
    fn enter(authorization: Arc<Mutex<RawAuthorization>>) -> Self {
        authorization.lock().depth += 1;
        Self { authorization }
    }
}

impl Drop for RawScope {
    fn drop(&mut self) {
        let mut state = self.authorization.lock();
        state.depth = state.depth.saturating_sub(1);
    }
}

fn codec_error(lua: &Lua, code: &str, error: impl std::fmt::Display) -> mlua::Result<MultiValue> {
    let details = lua.create_table()?;
    details.set("code", code)?;
    details.set("message", error.to_string())?;
    details.set("recoverable", false)?;
    Ok(MultiValue::from_vec(vec![
        Value::Nil,
        Value::Table(details),
    ]))
}

fn mutation_blocked(lua: &Lua, operation: &str) -> mlua::Result<MultiValue> {
    let error = lua.create_table()?;
    error.set("code", "GUARDED_TOOL_REQUIRED")?;
    error.set("message", "Guarded operation blocked in read-only mode")?;
    error.set("recoverable", false)?;
    let context = lua.create_table()?;
    context.set("operation", operation)?;
    error.set("context", context)?;
    Ok(MultiValue::from_vec(vec![Value::Nil, Value::Table(error)]))
}

fn refresh_session_environment(
    lua: &Lua,
    holder: &Arc<Mutex<Option<SessionEnvironment>>>,
) -> Result<()> {
    let Some((environment, previous_roots)) = holder
        .lock()
        .as_ref()
        .map(|environment| (environment.table.clone(), environment.public_roots.clone()))
    else {
        return Ok(());
    };
    let globals = lua.globals();
    for name in [
        "ctx_init",
        "schema",
        "examples",
        "assert",
        "error",
        "getmetatable",
        "ipairs",
        "next",
        "pairs",
        "pcall",
        "rawequal",
        "rawget",
        "rawlen",
        "rawset",
        "select",
        "setmetatable",
        "tonumber",
        "tostring",
        "type",
        "xpcall",
        "warn",
        "print",
    ] {
        if let Ok(value) = globals.get::<Value>(name) {
            environment.set(name, value)?;
        }
    }
    for name in ["coroutine", "math", "string", "table", "utf8"] {
        if let Ok(Value::Table(table)) = globals.get::<Value>(name) {
            let mut seen = Vec::new();
            environment.set(
                name,
                clone_public_value(lua, Value::Table(table), &mut seen)?,
            )?;
        }
    }

    let mut roots = Vec::new();
    for pair in globals.pairs::<String, Value>() {
        let (name, value) = pair?;
        if name.starts_with('_')
            // `sys` is never public, even if an old persisted snippet added
            // schema metadata to it. Snippet bodies remain trusted and can use
            // sys.* through their global environment, but MCP code cannot.
            || name == "sys"
            || name == "errutil"
            || name == "test"
            || SESSION_BLOCKED_GLOBALS.contains(&name.as_str())
            || SESSION_LIBRARY_EXPORTS
                .iter()
                .any(|(library, _)| *library == name)
        {
            continue;
        }
        if is_public_table(&value, &mut Vec::new())? {
            roots.push((name, value));
        }
    }
    let current_roots = roots
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<HashSet<_>>();
    // Preserve globals created by session code while removing only stale API
    // roots cloned by an earlier refresh.
    for name in previous_roots.difference(&current_roots) {
        environment.raw_set(name.as_str(), Value::Nil)?;
    }
    for (name, value) in roots {
        let mut seen = Vec::new();
        environment.set(name, clone_public_value(lua, value, &mut seen)?)?;
    }
    environment.raw_set("_G", environment.clone())?;
    for &name in SESSION_BLOCKED_GLOBALS {
        environment.raw_set(name, Value::Nil)?;
    }
    project_session_libraries(lua, &environment)?;
    if let Some(session_environment) = holder.lock().as_mut() {
        session_environment.public_roots = current_roots;
    }
    Ok(())
}

fn project_session_libraries(lua: &Lua, environment: &mlua::Table) -> Result<()> {
    let globals = lua.globals();
    for &(library, functions) in SESSION_LIBRARY_EXPORTS {
        let source = globals
            .raw_get::<mlua::Table>(library)
            .with_context(|| format!("Missing session library {library}"))?;
        let projection = lua.create_table()?;
        for &name in functions {
            let function = source
                .raw_get::<mlua::Function>(name)
                .with_context(|| format!("Invalid session library export {library}.{name}"))?;
            projection.raw_set(name, function)?;
        }
        environment.raw_set(library, projection)?;
    }
    Ok(())
}

fn is_public_table(value: &Value, seen: &mut Vec<mlua::Table>) -> Result<bool> {
    let Value::Table(table) = value else {
        return Ok(false);
    };
    if seen.iter().any(|existing| existing == table) {
        return Ok(false);
    }
    seen.push(table.clone());
    if table.get::<Option<mlua::Table>>("__schema")?.is_some() {
        return Ok(true);
    }
    for pair in table.pairs::<Value, Value>() {
        let (_, child) = pair?;
        if is_public_table(&child, seen)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn clone_public_value(
    lua: &Lua,
    value: Value,
    seen: &mut Vec<(mlua::Table, mlua::Table)>,
) -> Result<Value> {
    let Value::Table(source) = value else {
        return Ok(value);
    };
    if let Some((_, clone)) = seen.iter().find(|(original, _)| original == &source) {
        return Ok(Value::Table(clone.clone()));
    }
    let clone = lua.create_table()?;
    seen.push((source.clone(), clone.clone()));
    let entries = source
        .pairs::<Value, Value>()
        .collect::<mlua::Result<Vec<_>>>()?;
    for (key, child) in entries {
        if matches!(&key, Value::String(key) if key.as_bytes().starts_with(b"_") && key.as_bytes() != b"__schema")
        {
            continue;
        }
        clone.set(key, clone_public_value(lua, child, seen)?)?;
    }
    Ok(Value::Table(clone))
}

fn collect_schema_namespaces(
    value: Value,
    seen: &mut Vec<mlua::Table>,
    namespaces: &mut Vec<mlua::Table>,
) -> Result<()> {
    let Value::Table(table) = value else {
        return Ok(());
    };
    if seen.iter().any(|existing| existing == &table) {
        return Ok(());
    }
    seen.push(table.clone());
    if table.get::<Option<mlua::Table>>("__schema")?.is_some() {
        namespaces.push(table.clone());
    }
    for pair in table.pairs::<Value, Value>() {
        let (key, child) = pair?;
        if matches!(key, Value::String(ref key) if key.as_bytes() == b"__schema") {
            continue;
        }
        collect_schema_namespaces(child, seen, namespaces)?;
    }
    Ok(())
}

/// Normalize the Lua `{}` ambiguity only where the schema contract declares a
/// list. Empty application tables must continue to encode as JSON objects.
fn normalize_schema_empty_arrays(schema: &mut JsonValue) {
    let Some(schema) = schema.as_object_mut() else {
        return;
    };
    normalize_empty_object_as_array(schema, "functions");
    normalize_empty_object_as_array(schema, "resources");
    if let Some(functions) = schema
        .get_mut("functions")
        .and_then(JsonValue::as_array_mut)
    {
        for function in functions {
            let Some(function) = function.as_object_mut() else {
                continue;
            };
            normalize_empty_object_as_array(function, "params");
            normalize_empty_object_as_array(function, "returns_typed");
        }
    }
}

fn normalize_empty_object_as_array(object: &mut JsonMap<String, JsonValue>, key: &str) {
    if object
        .get(key)
        .is_some_and(|value| matches!(value, JsonValue::Object(entries) if entries.is_empty()))
    {
        object.insert(key.to_owned(), JsonValue::Array(Vec::new()));
    }
}

fn lua_value_to_json(value: Value) -> Result<JsonValue> {
    lua_value_to_json_with_limit(value, usize::MAX)
}

pub(crate) fn lua_value_to_json_with_limit(
    value: Value,
    mut remaining: usize,
) -> Result<JsonValue> {
    encode_lua_value(value, 0, &mut remaining)
}

fn encode_lua_value(value: Value, depth: usize, remaining: &mut usize) -> Result<JsonValue> {
    anyhow::ensure!(
        depth <= 128 && *remaining > 0,
        "Lua value exceeds JSON encoding limits"
    );
    *remaining -= 1;
    match value {
        Value::Nil => Ok(JsonValue::Null),
        Value::Boolean(value) => Ok(JsonValue::Bool(value)),
        Value::Integer(value) => Ok(JsonValue::Number(value.into())),
        Value::Number(value) => JsonNumber::from_f64(value)
            .map(JsonValue::Number)
            .ok_or_else(|| anyhow::anyhow!("cannot encode non-finite number as JSON")),
        Value::String(value) => Ok(JsonValue::String(value.to_string_lossy().to_string())),
        Value::Table(table) => lua_table_to_json(table, depth + 1, remaining),
        Value::LightUserData(data) if data.0.is_null() => Ok(JsonValue::Null),
        other => bail!("cannot encode Lua {} as JSON", other.type_name()),
    }
}

fn lua_table_to_json(table: mlua::Table, depth: usize, remaining: &mut usize) -> Result<JsonValue> {
    if is_marked_json_array(&table) {
        let len = table
            .raw_get::<Option<usize>>("n")?
            .unwrap_or_else(|| table.raw_len());
        anyhow::ensure!(len <= *remaining, "Lua array exceeds JSON encoding limits");
        let mut values = Vec::new();
        values.try_reserve(len)?;
        for index in 1..=len {
            values.push(encode_lua_value(
                table.raw_get::<Value>(index)?,
                depth,
                remaining,
            )?);
        }
        return Ok(JsonValue::Array(values));
    }

    let mut entries = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        anyhow::ensure!(
            entries.len() < *remaining,
            "Lua table exceeds JSON encoding limits"
        );
        entries.push(pair?);
    }

    if entries.is_empty() {
        return Ok(JsonValue::Object(JsonMap::new()));
    }

    if let Some(len) = contiguous_array_len(&entries) {
        let mut values = Vec::with_capacity(len);
        for index in 1..=len {
            values.push(encode_lua_value(
                table.raw_get::<Value>(index)?,
                depth,
                remaining,
            )?);
        }
        return Ok(JsonValue::Array(values));
    }

    let mut object = JsonMap::new();
    for (key, value) in entries {
        object.insert(
            lua_key_to_json_object_key(key)?,
            encode_lua_value(value, depth, remaining)?,
        );
    }
    Ok(JsonValue::Object(object))
}

fn is_marked_json_array(table: &mlua::Table) -> bool {
    table
        .metatable()
        .and_then(|metatable| metatable.raw_get::<Option<bool>>("__mcp_json_array").ok())
        .flatten()
        == Some(true)
}

fn contiguous_array_len(entries: &[(Value, Value)]) -> Option<usize> {
    let mut indexes = Vec::with_capacity(entries.len());
    for (key, _) in entries {
        let Value::Integer(index) = key else {
            return None;
        };
        if *index < 1 {
            return None;
        }
        indexes.push(*index as usize);
    }
    indexes.sort_unstable();
    indexes
        .iter()
        .enumerate()
        .all(|(offset, index)| *index == offset + 1)
        .then_some(indexes.len())
}

fn lua_key_to_json_object_key(key: Value) -> Result<String> {
    match key {
        Value::String(value) => Ok(value.to_string_lossy().to_string()),
        Value::Integer(value) => Ok(value.to_string()),
        Value::Number(value) => Ok(value.to_string()),
        Value::Boolean(value) => Ok(value.to_string()),
        other => bail!(
            "cannot encode Lua {} table key as JSON object key",
            other.type_name()
        ),
    }
}

pub(crate) fn json_value_to_lua(lua: &Lua, value: &JsonValue) -> mlua::Result<Value> {
    match value {
        JsonValue::Null => Ok(Value::NULL),
        JsonValue::Bool(value) => Ok(Value::Boolean(*value)),
        JsonValue::Number(value) => {
            if let Some(integer) = value.as_i64() {
                Ok(Value::Integer(integer))
            } else if let Some(number) = value.as_f64() {
                Ok(Value::Number(number))
            } else {
                Err(mlua::Error::external("JSON number is out of range"))
            }
        }
        JsonValue::String(value) => Ok(Value::String(lua.create_string(value)?)),
        JsonValue::Array(values) => {
            let table = lua.create_table()?;
            for (index, value) in values.iter().enumerate() {
                table.raw_set(index + 1, json_value_to_lua(lua, value)?)?;
            }
            table.raw_set("n", values.len())?;
            mark_json_array_table(lua, &table)?;
            Ok(Value::Table(table))
        }
        JsonValue::Object(values) => {
            let table = lua.create_table()?;
            for (key, value) in values {
                table.raw_set(key.as_str(), json_value_to_lua(lua, value)?)?;
            }
            Ok(Value::Table(table))
        }
    }
}

fn mark_json_array_table(lua: &Lua, table: &mlua::Table) -> mlua::Result<()> {
    let metatable = table.metatable().unwrap_or(lua.create_table()?);
    metatable.raw_set("__mcp_json_array", true)?;
    table.set_metatable(Some(metatable))?;
    Ok(())
}

fn run_cli(
    lua: &Lua,
    allowed: &Arc<Mutex<Vec<String>>>,
    tool: &str,
    args: mlua::Table,
    opts: Option<mlua::Table>,
    parse_json: bool,
) -> mlua::Result<(Value, Value)> {
    if !allowed.lock().iter().any(|candidate| candidate == tool) {
        return lua_error(
            lua,
            "CLI_NOT_ALLOWED",
            format!("CLI command '{tool}' is not allowed"),
            false,
        );
    }
    let mut command = std::process::Command::new(tool);
    for value in args.sequence_values::<Value>() {
        command.arg(match value? {
            Value::String(value) => value.to_string_lossy().to_string(),
            value => value.to_string()?,
        });
    }
    if let Some(opts) = opts.as_ref()
        && let Ok(cwd) = opts.get::<String>("cwd")
    {
        command.current_dir(cwd);
    }
    let timeout_secs = opts
        .as_ref()
        .and_then(|opts| opts.get::<f64>("timeout").ok());
    let _deadline = match crate::deadline::enter_transport(timeout_secs) {
        Ok(deadline) => deadline,
        Err(message) => return lua_error(lua, "VALIDATION", message.into(), false),
    };
    let Some(timeout) = crate::deadline::effective(std::time::Duration::MAX) else {
        return lua_error(lua, "TIMEOUT", "execution deadline exceeded".into(), true);
    };
    let output = match crate::process::capture(&mut command, timeout, 200 * 1024 * 1024) {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            return lua_error(lua, "TIMEOUT", error.to_string(), true);
        }
        Err(error) => return lua_error(lua, "CLI_ERROR", error.to_string(), true),
    };
    if output.timed_out {
        return lua_error(
            lua,
            "TIMEOUT",
            format!("CLI command timed out after {}ms", timeout.as_millis()),
            true,
        );
    }
    if output.stdout_exceeded {
        return lua_error(
            lua,
            "RESULT_TOO_LARGE",
            "CLI output exceeded 209715200 bytes".into(),
            false,
        );
    }
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return lua_error(
            lua,
            "CLI_ERROR",
            if detail.is_empty() {
                format!("command exited with {}", output.status)
            } else {
                detail
            },
            false,
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !parse_json {
        return Ok((Value::String(lua.create_string(&stdout)?), Value::Nil));
    }
    let decoded: JsonValue = match serde_json::from_str(&stdout) {
        Ok(value) => value,
        Err(error) => {
            return lua_error(
                lua,
                "CLI_ERROR",
                format!("failed to parse JSON: {error}"),
                true,
            );
        }
    };
    Ok((lua.to_value(&decoded)?, Value::Nil))
}

pub(crate) fn lua_error(
    lua: &Lua,
    code: &str,
    message: String,
    recoverable: bool,
) -> mlua::Result<(Value, Value)> {
    let error = lua.create_table()?;
    error.set("code", code)?;
    error.set("message", message)?;
    error.set("context", lua.create_table()?)?;
    error.set("recoverable", recoverable)?;
    Ok((Value::Nil, Value::Table(error)))
}

enum UrlEncoding {
    Query,
    Path,
}

fn percent_encode(value: &str, encoding: UrlEncoding) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        if matches!(encoding, UrlEncoding::Query) && byte == b' ' {
            output.push('+');
            continue;
        }
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (matches!(encoding, UrlEncoding::Path) && byte == b'+');
        if unreserved {
            output.push(byte as char);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

fn percent_decode(value: &str, plus_as_space: bool) -> std::result::Result<String, String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' if plus_as_space => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err("incomplete percent escape".into());
                }
                let high = hex_digit(bytes[index + 1])
                    .ok_or_else(|| "invalid percent escape".to_owned())?;
                let low = hex_digit(bytes[index + 2])
                    .ok_or_else(|| "invalid percent escape".to_owned())?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| "decoded value is not valid UTF-8".into())
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn url_decode_error(lua: &Lua, value: &str, message: String) -> mlua::Result<(Value, Value)> {
    let error = lua.create_table()?;
    error.set("code", "VALIDATION")?;
    error.set("message", message)?;
    error.set("recoverable", false)?;
    let context = lua.create_table()?;
    context.set("value", value)?;
    error.set("context", context)?;
    Ok((Value::Nil, Value::Table(error)))
}

pub fn read_script(path: Option<&Path>) -> Result<String> {
    match path {
        Some(path) => {
            fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
        }
        None => {
            use std::io::Read;
            let mut code = String::new();
            std::io::stdin().read_to_string(&mut code)?;
            Ok(code)
        }
    }
}
