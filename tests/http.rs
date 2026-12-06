use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
};

use mcp_server::runtime::{ExecutionMode, LuaRuntime};

fn one_shot_server(response: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request).unwrap();
        stream.write_all(response.as_bytes()).unwrap();
    });
    format!("http://{address}/api")
}

fn response_server(responses: Vec<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    format!("http://{address}")
}

#[test]
#[ignore = "requires loopback TCP permissions unavailable in the managed sandbox"]
fn http_request_preserves_base_path_and_decodes_json() {
    let base = one_shot_server(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
    );
    let runtime = LuaRuntime::new(None).unwrap();
    let code = format!(
        "local value, err = sys.http.request('GET', '{}', '/items', {{ query = {{ page = 2 }} }})\nif err then error(err.message) end\nreturn value",
        base
    );
    let result = runtime
        .execute(&code, ExecutionMode::ReadOnly, "<test>")
        .unwrap();
    assert_eq!(result.result["ok"], true);
}

#[test]
#[ignore = "requires loopback TCP permissions unavailable in the managed sandbox"]
fn http_retry_cannot_outlive_the_transport_timeout() {
    let base = one_shot_server(
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let runtime = LuaRuntime::new(None).unwrap();
    let code = format!(
        "local _, err = sys.http.request('GET', '{base}', '/items', {{ timeout = 0.5 }})\nreturn err"
    );
    let result = runtime
        .execute(&code, ExecutionMode::ReadOnly, "<test>")
        .unwrap();
    assert_eq!(result.result["code"], "TIMEOUT");
    assert_eq!(
        result.result["message"],
        "execution deadline would expire before HTTP retry"
    );
}

#[test]
#[ignore = "requires loopback TCP permissions unavailable in the managed sandbox"]
fn graphql_request_returns_data_by_default() {
    let base = one_shot_server(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 28\r\nConnection: close\r\n\r\n{\"data\":{\"viewer\":{\"id\":7}}}",
    );
    let runtime = LuaRuntime::new(None).unwrap();
    let code = format!(
        "local value, err = sys.graphql.request('{}', 'query {{ viewer {{ id }} }}', {{ path = '/graphql' }})\nif err then error(err.message) end\nreturn value.viewer.id",
        base
    );
    let result = runtime
        .execute(&code, ExecutionMode::ReadOnly, "<test>")
        .unwrap();
    assert_eq!(result.result, 7);
}

#[test]
#[ignore = "requires loopback TCP permissions unavailable in the managed sandbox"]
fn http_list_supports_page_pagination() {
    let base = response_server(vec![
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 29\r\nConnection: close\r\n\r\n{\"items\":[{\"id\":1},{\"id\":2}]}",
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"items\":[]}",
    ]);
    let runtime = LuaRuntime::new(None).unwrap();
    let code = format!(
        "local iter = sys.http.list('GET', '{}', '/items', {{ per_page = 2, pagination = {{ kind = 'page', items_path = 'items' }} }})\nlocal values, err = helpers.collect(iter)\nif err then error(err.message) end\nreturn #values",
        base
    );
    let result = runtime
        .execute(&code, ExecutionMode::ReadOnly, "<test>")
        .unwrap();
    assert_eq!(result.result, 2);
}
