use assert_cmd::{Command, cargo::cargo_bin};
use predicates::prelude::PredicateBooleanExt;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{ChildStdin, ChildStdout, Command as ProcessCommand, Stdio},
    time::{Duration, Instant},
};

fn line(value: Value) -> String {
    format!("{}\n", serde_json::to_string(&value).unwrap())
}

fn exchange(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, value: Value) -> Value {
    stdin.write_all(line(value).as_bytes()).unwrap();
    stdin.flush().unwrap();
    let mut response = String::new();
    stdout.read_line(&mut response).unwrap();
    serde_json::from_str(&response).unwrap()
}

fn discover_then_initialize(params: Value) -> Value {
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let discovery = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":0,"method":"server/discover","params":params}),
    );
    assert_eq!(discovery["id"], 0);

    let initialized = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    stdin
        .write_all(line(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).as_bytes())
        .unwrap();
    let listed = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 2);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    discovery
}

#[test]
fn mcp_accepts_initialize_after_discovery_without_metadata() {
    let discovery = discover_then_initialize(json!({}));
    assert_eq!(discovery["error"]["code"], -32602, "{discovery}");
}

#[test]
fn mcp_accepts_initialize_after_successful_discovery() {
    let discovery = discover_then_initialize(json!({
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    }));
    let versions = discovery["result"]["supportedVersions"]
        .as_array()
        .unwrap_or_else(|| panic!("expected successful discovery: {discovery}"));
    assert!(versions.contains(&json!("2026-07-28")), "{discovery}");
}

#[test]
fn mcp_initializes_lists_tools_and_reuses_session_state() {
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut request = |value: Value| {
        stdin.write_all(line(value).as_bytes()).unwrap();
        stdin.flush().unwrap();
        let mut response = String::new();
        stdout.read_line(&mut response).unwrap();
        serde_json::from_str::<Value>(&response).unwrap()
    };
    let initialized = request(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        env!("CARGO_PKG_NAME")
    );
    let listed = request(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    for (id, name) in [(6, "runLuaScript"), (7, "runGuardedLuaScript")] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        let schema = &tool["inputSchema"];
        assert_eq!(schema["properties"]["script"]["type"], "string");
        assert!(schema["properties"].get("code").is_none());
        assert!(
            schema["properties"]["sid"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("Lua session ID")),
            "{schema}"
        );
        assert!(schema["properties"].get("session_id").is_none());
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("sid"))
        );
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("script"))
        );
        let response = request(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": {"code": "return 42"}}
        }));
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("missing field `script`")),
            "{response}"
        );
    }
    let response = request(
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"answer = 41; return answer"}}}),
    );
    let payload: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let sid = payload["sid"].as_str().unwrap();
    assert_eq!(sid.len(), 4);
    assert!(sid.ends_with('0'));
    assert!(payload.get("session_id").is_none());
    let response = request(
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"answer = answer + 1; return answer","sid":sid}}}),
    );
    let payload: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["sid"], sid);
    assert_eq!(payload["result"], 42);
    let context_response = request(
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"return ctx_init().runtime.server_id","sid":sid}}}),
    );
    let context_payload: Value = serde_json::from_str(
        context_response["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        context_payload["result"],
        serde_json::json!(child.id().to_string())
    );
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn initialize_instructions_include_loaded_service_introductions() {
    let services = tempfile::tempdir().unwrap();
    let src = services.path().join("demo/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("init.lua"),
        "demo = { __intro = 'Use Demo for compact integration calls.' }",
    )
    .unwrap();

    Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .args(["--svc-dir", services.path().to_str().unwrap(), "mcp"])
        .write_stdin(line(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})))
        .assert()
        .success()
        .stdout(predicates::str::contains("How to use munray MCP"))
        .stdout(predicates::str::contains("Available service integrations"))
        .stdout(predicates::str::contains("Use Demo for compact integration calls."));
}

#[test]
fn guarded_tool_requires_elicitation_before_execution_and_honors_the_decision() {
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"elicitation":{"form":{}}},"clientInfo":{"name":"test","version":"1"}}}),
    );
    stdin
        .write_all(
            line(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))
                .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    for index in 0..64 {
        let response = exchange(
            &mut stdin,
            &mut stdout,
            json!({
                "jsonrpc":"2.0", "id":100 + index, "method":"tools/call",
                "params":{"name":"runLuaScript","arguments":{
                    "script":"_G.retained_value = 41; return true",
                    "sid":format!("retained-{index}")
                }}
            }),
        );
        let payload: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["result"], true);
    }
    stdin
        .write_all(
            line(json!({
                "jsonrpc":"2.0", "id":2, "method":"tools/call",
                "params":{"name":"runGuardedLuaScript","arguments":{
                    "script":"_G.guarded_test_value = 42; return true",
                    "sid":"elicitation-test"
                }}
            }))
            .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();

    let mut elicitation_line = String::new();
    stdout.read_line(&mut elicitation_line).unwrap();
    let elicitation: Value = serde_json::from_str(&elicitation_line).unwrap();
    assert_eq!(
        elicitation["method"], "elicitation/create",
        "unexpected server message: {elicitation}"
    );
    assert!(
        elicitation["params"]["message"]
            .as_str()
            .unwrap()
            .contains("guarded_test_value")
    );
    stdin
        .write_all(
            line(json!({
                "jsonrpc":"2.0",
                "id":elicitation["id"].clone(),
                "result":{"action":"accept","content":{"decision":"Reject"}}
            }))
            .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();

    let mut rejected_line = String::new();
    stdout.read_line(&mut rejected_line).unwrap();
    let rejected: Value = serde_json::from_str(&rejected_line).unwrap();
    let payload: Value =
        serde_json::from_str(rejected["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["sid"], "elicitation-test");
    assert_eq!(payload["error"]["code"], "REJECTED_BY_GUARD");

    let prompt = exchange(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0", "id":201, "method":"tools/call",
            "params":{"name":"runGuardedLuaScript","arguments":{
                "script":"_G.guarded_test_value = 99", "sid":"elicitation-test"
            }}
        }),
    );
    assert_eq!(prompt["method"], "elicitation/create");
    let cancelled_prompt = exchange(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":201}
        }),
    );
    assert_eq!(cancelled_prompt["method"], "notifications/cancelled");
    assert_eq!(cancelled_prompt["params"]["requestId"], prompt["id"]);
    let oldest = exchange(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0", "id":200, "method":"tools/call",
            "params":{"name":"runLuaScript","arguments":{
                "script":"return _G.retained_value",
                "sid":"retained-0"
            }}
        }),
    );
    let payload: Value =
        serde_json::from_str(oldest["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        payload["result"], 41,
        "a rejected call must not evict a session"
    );

    let read = exchange(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0", "id":3, "method":"tools/call",
            "params":{"name":"runLuaScript","arguments":{
                "script":"return _G.guarded_test_value",
                "sid":"elicitation-test"
            }}
        }),
    );
    let read_payload: Value =
        serde_json::from_str(read["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(read_payload["result"], Value::Null);

    stdin
        .write_all(
            line(json!({
                "jsonrpc":"2.0", "id":4, "method":"tools/call",
                "params":{"name":"runGuardedLuaScript","arguments":{
                    "script":"_G.guarded_test_value = 42; return _G.guarded_test_value",
                    "sid":"elicitation-test"
                }}
            }))
            .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    let mut approval_line = String::new();
    stdout.read_line(&mut approval_line).unwrap();
    let approval: Value = serde_json::from_str(&approval_line).unwrap();
    assert_eq!(approval["method"], "elicitation/create");
    stdin
        .write_all(
            line(json!({
                "jsonrpc":"2.0",
                "id":approval["id"].clone(),
                "result":{"action":"accept","content":{"decision":"Approve"}}
            }))
            .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    let mut approved_line = String::new();
    stdout.read_line(&mut approved_line).unwrap();
    let approved: Value = serde_json::from_str(&approved_line).unwrap();
    let approved_payload: Value =
        serde_json::from_str(approved["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(approved_payload["result"], 42);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn guarded_tool_without_form_elicitation_capability_is_rejected_by_default() {
    let input = [
        line(json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }
        })),
        line(json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"runGuardedLuaScript","arguments":{
                "script":"_G.fallback_mutation = 42; return _G.fallback_mutation",
                "sid":"fallback-test"
            }}
        })),
    ]
    .concat();

    Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .arg("mcp")
        .write_stdin(input)
        .assert()
        .success()
        .stdout(predicates::str::contains("fallback-test"))
        .stdout(predicates::str::contains("ELICITATION_UNAVAILABLE"))
        .stdout(predicates::str::contains(
            "munray mcp --delegate-guarded-approval-to-harness",
        ))
        .stdout(predicates::str::contains("42").not());
}

#[test]
fn guarded_tool_without_form_elicitation_can_delegate_to_the_harness() {
    let input = [
        line(json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }
        })),
        line(json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"runGuardedLuaScript","arguments":{
                "script":"_G.delegated_mutation = 42; return _G.delegated_mutation",
                "sid":"delegated-test"
            }}
        })),
    ]
    .concat();

    Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .args(["mcp", "--delegate-guarded-approval-to-harness"])
        .write_stdin(input)
        .assert()
        .success()
        .stdout(predicates::str::contains("delegated-test"))
        .stdout(predicates::str::contains("42"));
}

#[test]
fn saved_mcp_snippets_capture_the_public_session_environment() {
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .args(["mcp", "--delegate-guarded-approval-to-harness"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );
    let saved = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"runGuardedLuaScript","arguments":{"script":"assert(snippets.save({namespace='probe',name='environment',code='function() return os.getenv == nil and sys == nil and os.date(\"!%Y\", 0) == \"1970\" end'})); return probe.environment()","sid":"snippet-environment"}}}),
    );
    let saved_payload: Value =
        serde_json::from_str(saved["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(saved_payload["result"], true);

    let called = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"return probe.environment()","sid":"snippet-environment"}}}),
    );
    let called_payload: Value =
        serde_json::from_str(called["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(called_payload["result"], true);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn mcp_hides_raw_calls_from_session_code() {
    let input = [
        line(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})),
        line(json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"runLuaScript","arguments":{"script":"return sys == nil"}}
        })),
    ].concat();
    Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .arg("mcp")
        .write_stdin(input)
        .assert()
        .success()
        .stdout(predicates::str::contains("true"));
}

#[test]
fn read_only_mcp_enforces_vfs_exposure_policy() {
    let temp = tempfile::tempdir().unwrap();
    let input = [
        line(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})),
        line(json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"runLuaScript","arguments":{"script":r#"
                assert(vfs.mkdirp('reports/nested'))
                assert(vfs.stat('reports/nested').is_dir)
                local path = 'reports/nested/proof.txt'
                assert(vfs.write_text(path, 'ok'))
                local text = assert(vfs.read_text(path))
                local exposed, err = vfs.expose({path})
                assert(exposed == nil)
                assert(vfs.remove('reports'))
                return {text = text, exposure_error = err.code, removed = vfs.stat(path) == nil}
            "#}}
        })),
    ]
    .concat();
    let output = Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .arg("--svc-dir")
        .arg(temp.path())
        .arg("--store-path")
        .arg(temp.path().join("store.db"))
        .arg("mcp")
        .write_stdin(input)
        .assert()
        .success();
    let response = String::from_utf8_lossy(&output.get_output().stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|response| response["id"] == 2)
        .unwrap();
    let payload: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["error"], Value::Null);
    assert_eq!(
        payload["result"],
        json!({"text": "ok", "exposure_error": "GUARDED_TOOL_REQUIRED", "removed": true})
    );
}

#[test]
fn mcp_preserves_printed_output_when_lua_fails() {
    let input = [
        line(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})),
        line(json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"runLuaScript","arguments":{"script":"print('before failure'); error('boom')","sid":"failure-output"}}
        })),
    ]
    .concat();
    Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .arg("mcp")
        .write_stdin(input)
        .assert()
        .success()
        .stdout(predicates::str::contains("before failure"))
        .stdout(predicates::str::contains("boom"));
}

#[test]
fn cancelled_replacement_preserves_the_old_session() {
    let temp = tempfile::tempdir().unwrap();
    let services = temp.path().join("services");
    let source = services.join("fixture/src");
    fs::create_dir_all(&source).unwrap();
    let init = source.join("init.lua");
    fs::write(&init, "fixture = {}").unwrap();
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .arg("--svc-dir")
        .arg(&services)
        .arg("--store-path")
        .arg(temp.path().join("store.db"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    exchange(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}
        }),
    );
    let call = |id, session_id: &str, code: &str| {
        json!({
            "jsonrpc":"2.0", "id":id, "method":"tools/call",
            "params":{"name":"runLuaScript","arguments":{"sid":session_id,"script":code}}
        })
    };
    let payload = |response: Value| -> Value {
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    for index in 0..64 {
        let response = exchange(
            &mut stdin,
            &mut stdout,
            call(
                100 + index,
                &format!("live-{index}"),
                "answer = 42; return true",
            ),
        );
        assert_eq!(payload(response)["result"], true);
    }

    let ready = temp.path().join("build-ready");
    let release = temp.path().join("release-build");
    let ready_lua = serde_json::to_string(&ready.to_string_lossy()).unwrap();
    let release_lua = serde_json::to_string(&release.to_string_lossy()).unwrap();
    fs::write(
        &init,
        format!(
            r#"
        assert(io.open({ready_lua}, 'w')):close()
        local deadline = os.time() + 8
        repeat
            local gate = io.open({release_lua}, 'r')
            if gate then gate:close(); break end
        until os.time() >= deadline
        fixture = {{}}
    "#
        ),
    )
    .unwrap();
    stdin
        .write_all(line(call(2, "replacement", "return 'unexpected execution'")).as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "replacement build did not reach the gate"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    stdin
        .write_all(
            line(json!({
                "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}
            }))
            .as_bytes(),
        )
        .unwrap();
    // The following response confirms that the server processed the cancellation.
    let reply = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":5,"method":"ping"}),
    );
    assert_eq!(reply["id"], 5);
    assert_eq!(reply["result"], json!({}));

    // A follow-up for the same ID waits for the cancelled build's FIFO permit.
    // It must run a fresh build and fail without evicting any existing session.
    fs::write(&init, "error('test: reject subsequent builds')").unwrap();
    fs::write(release, "").unwrap();
    let retry = exchange(
        &mut stdin,
        &mut stdout,
        call(3, "replacement", "return false"),
    );
    assert_eq!(retry["result"]["isError"], true, "{retry}");
    let retained = exchange(&mut stdin, &mut stdout, call(4, "live-0", "return answer"));
    assert_eq!(payload(retained)["result"], 42);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn independent_sessions_overlap_and_reused_session_is_fifo() {
    let services = tempfile::tempdir().unwrap();
    let src = services.path().join("demo/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("init.lua"),
        r#"
local raw_text = sys.cli.text
demo = {
  __allowed_cli_commands = {"sh"},
  __schema = {namespace="demo",service="demo",functions={{name="pause",guarded=false,returns_contract="core.result"}}}
}
function demo.pause()
  local _, err = raw_text("sh", {"-c", "sleep 0.25"})
  if err then return nil, err end
  return true, nil
end
"#,
    )
    .unwrap();
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .args(["--svc-dir", services.path().to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );

    let started = Instant::now();
    stdin
        .write_all(
            [
                line(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"return demo.pause()","sid":"parallel-a"}}})),
                line(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"return demo.pause()","sid":"parallel-b"}}})),
            ]
            .concat()
            .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    for _ in 0..2 {
        let mut response = String::new();
        stdout.read_line(&mut response).unwrap();
    }
    assert!(started.elapsed() < Duration::from_millis(1000));

    // Admission sequence, rather than JSON-RPC IDs, defines FIFO. Give the
    // first request a turn through the transport before admitting the second.
    stdin
        .write_all(line(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"demo.pause(); ordered = 42; return ordered","sid":"fifo"}}})).as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    stdin
        .write_all(line(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"return ordered","sid":"fifo"}}})).as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    let mut payloads = std::collections::HashMap::new();
    for _ in 0..2 {
        let mut response = String::new();
        stdout.read_line(&mut response).unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        let payload: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        payloads.insert(response["id"].as_i64().unwrap(), payload);
    }
    assert_eq!(payloads[&5]["result"], 42);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
#[ignore = "requires Unix socket permissions unavailable in the managed sandbox"]
fn cli_ingest_targets_an_existing_mcp_session() {
    let mut child = ProcessCommand::new(cargo_bin(env!("CARGO_PKG_NAME")))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let server_id = child.id().to_string();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );
    exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":"return true","sid":"ingest-session"}}}),
    );

    let output = Command::cargo_bin(env!("CARGO_PKG_NAME"))
        .unwrap()
        .args([
            "ingest",
            "--server",
            &server_id,
            "--session",
            "ingest-session",
            "--json",
        ])
        .write_stdin("piped text")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ingest: Value = serde_json::from_slice(&output.stdout).unwrap();
    let token = ingest["token"].as_str().unwrap();

    let response = exchange(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"runLuaScript","arguments":{"script":format!("return ingest.get('{token}')"),"sid":"ingest-session"}}}),
    );
    let payload: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["result"], "piped text");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}
