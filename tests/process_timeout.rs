use std::fs;
use std::time::{Duration, Instant};

use mcp_server::runtime::{ExecutionMode, LuaRuntime};

fn runtime_with_shell() -> (tempfile::TempDir, LuaRuntime) {
    let services = tempfile::tempdir().unwrap();
    let src = services.path().join("demo/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("init.lua"),
        "demo = { __allowed_cli_commands = {'sh'} }",
    )
    .unwrap();
    let runtime = LuaRuntime::new(Some(services.path())).unwrap();
    (services, runtime)
}

#[test]
fn synchronous_cli_honors_timeout_option() {
    let (_services, runtime) = runtime_with_shell();
    let execution = runtime
        .execute(
            "local value, err = sys.cli.text('sh', {'-c', 'while :; do :; done'}, {timeout=0.02}); return err.code",
            ExecutionMode::ReadOnly,
            "<test>",
        )
        .unwrap();
    assert_eq!(execution.result, "TIMEOUT");
}

#[test]
fn cli_blob_honors_timeout_option() {
    let (_services, runtime) = runtime_with_shell();
    let execution = runtime
        .execute(
            "local value, err = sys.blob.from_cli('sh', {'-c', 'while :; do :; done'}, {timeout=0.02}); return err.code",
            ExecutionMode::ReadOnly,
            "<test>",
        )
        .unwrap();
    assert_eq!(execution.result, "TIMEOUT");
}

#[test]
fn cli_blob_reports_timeout_when_the_deadline_expires_before_spawn() {
    let (_services, runtime) = runtime_with_shell();
    let execution = runtime
        .execute(
            r#"
            local opts = setmetatable({timeout = 0.01}, {
                __index = function(_, key)
                    if key == "cwd" then
                        local stop = os.clock() + 0.03
                        repeat until os.clock() >= stop
                    end
                end,
            })
            local _, err = sys.blob.from_cli('sh', {'-c', 'printf done'}, opts)
            return err and err.code
            "#,
            ExecutionMode::ReadOnly,
            "<test>",
        )
        .unwrap();
    assert_eq!(execution.result, "TIMEOUT");
}

#[test]
fn cli_inherits_the_active_lua_execution_deadline() {
    let (_services, runtime) = runtime_with_shell();
    let started = Instant::now();
    let execution = runtime
        .execute_with_timeout(
            "local value, err = sys.cli.text('sh', {'-c', 'while :; do :; done'}, {timeout=5}); return err.code",
            ExecutionMode::ReadOnly,
            "<test>",
            Some(Duration::from_millis(30)),
        )
        .unwrap();
    assert_eq!(execution.result, "TIMEOUT");
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[cfg(unix)]
#[test]
fn cli_capture_times_out_if_a_descendant_keeps_the_pipes_open() {
    let (_services, runtime) = runtime_with_shell();
    for code in [
        "local _, err = sys.cli.text('sh', {'-c', 'sleep 2 &'}, {timeout=0.1}); return err and err.code",
        "local _, err = sys.blob.from_cli('sh', {'-c', 'sleep 2 &'}, {timeout=0.1}); return err and err.code",
        "local id = assert(sys.cli.start_text('sh', {'-c', 'sleep 2 &'}, {timeout=0.1})); local _, err = async_task.wait(id, 1000); return err and err.code",
    ] {
        let started = Instant::now();
        let execution = runtime
            .execute(code, ExecutionMode::ReadOnly, "<test>")
            .unwrap();
        assert_eq!(execution.result, "TIMEOUT", "{code}");
        assert!(started.elapsed() < Duration::from_secs(1), "{code}");
    }
}

#[cfg(unix)]
#[test]
fn cli_capture_collects_descendant_output_within_the_deadline() {
    let (_services, runtime) = runtime_with_shell();
    let execution = runtime
        .execute(
            "return assert(sys.cli.text('sh', {'-c', '(sleep 0.05; printf done) &'}, {timeout=1}))",
            ExecutionMode::ReadOnly,
            "<test>",
        )
        .unwrap();
    assert_eq!(execution.result, "done");
}
