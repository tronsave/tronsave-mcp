//! Legacy SSE, stdio, and the manifests that describe the hosted server.
mod common;

use base64::Engine;
use common::{Answer, Harness};
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Reads the stream until it contains `needle`.
async fn read_until(stream: &mut TcpStream, seen: &mut String, needle: &str) {
    let mut chunk = [0; 4096];
    while !seen.contains(needle) {
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk)).await;
        let n = read.unwrap_or_else(|_| panic!("no {needle} in {seen}")).unwrap();
        assert!(n > 0, "stream ended: {seen}");
        seen.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }
}

#[tokio::test]
async fn legacy_sse_sessions_carry_a_login() {
    let h = Harness::start(Arc::new(|_| Answer::json(200, r#"{"data":{"id":"1"}}"#)), &[]).await;
    let mut stream = TcpStream::connect(h.origin.strip_prefix("http://").unwrap()).await.unwrap();
    stream.write_all(b"GET /sse HTTP/1.1\r\nhost: x\r\n\r\n").await.unwrap();
    let mut seen = String::new();
    read_until(&mut stream, &mut seen, "sessionId=").await;
    read_until(&mut stream, &mut seen, "\n\n").await;
    assert!(seen.contains("content-type: text/event-stream"));
    let endpoint = seen.split("data: ").nth(1).unwrap().lines().next().unwrap().to_owned();

    let call = async |id: u32, name: &str, arguments: Value| {
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } });
        let reply = h.rpc(&endpoint, None, &[], message).await;
        assert_eq!((reply.status, &*reply.body), (202, "Accepted"));
    };
    call(1, "tronsave_login", json!({ "apiKey": "test-key-1234" })).await;
    read_until(&mut stream, &mut seen, "\"id\":1}").await;
    call(2, "tronsave_get_session_status", json!({})).await;
    read_until(&mut stream, &mut seen, "\"id\":2}").await;
    assert!(seen.rsplit("event: message").next().unwrap().contains(r#""authMode":"api-key""#));

    drop(stream);
    for _ in 0..100 {
        if h.rpc(&endpoint, None, &[], json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" })).await.status == 404 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the session outlived its stream");
}

#[test]
fn stdio_answers_in_order_on_stdout_only() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tronsave-mcp"))
        .arg("stdio")
        .env_clear()
        .env("TRONSAVE_NETWORK", "testnet")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let call = |id: u32, name: &str| {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": {} } })
            .to_string()
    };
    let input = [
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } }).to_string(),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        "not json".into(),
        call(1, "tronsave_get_sign_message"),
        call(2, "tronsave_get_session_status"),
        json!({ "jsonrpc": "2.0", "id": "last", "method": "ping" }).to_string(),
    ];
    child.stdin.take().unwrap().write_all((input.join("\n") + "\n").as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let answers: Vec<Value> =
        String::from_utf8(output.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ids: Vec<_> = answers.iter().map(|a| a["id"].clone()).collect();
    assert_eq!(ids, [json!(0), json!(1), json!(2), json!("last")]);
    assert_eq!(answers[2]["result"]["structuredContent"]["network"], "testnet");
    assert!(String::from_utf8_lossy(&output.stderr).contains("stdio server started"));
}

fn manifest(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn manifests_match_the_release() {
    let server = manifest("server.json");
    assert_eq!(server["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest(".cursor-plugin/plugin.json")["version"], env!("CARGO_PKG_VERSION"));
    let cursor = manifest(".cursor-plugin/mcp.json");
    assert_eq!(cursor["mcpServers"]["tronsave"]["url"], "https://mcp.tronsave.io/oauth/mcp");
    // Limits of the MCP registry.
    assert!(server["name"].as_str().unwrap().starts_with("io.github.tronsave/"));
    assert!(server["description"].as_str().unwrap().len() <= 100);
    for remote in server["remotes"].as_array().unwrap() {
        assert_eq!(remote["type"], "streamable-http");
        assert!(remote["url"].as_str().unwrap().starts_with("https://mcp.tronsave.io/"));
    }
}

#[test]
fn the_setup_guide_installs_the_oauth_endpoint() {
    let guide = std::fs::read_to_string("docs/CONNECT.md").unwrap();
    assert!(guide.contains("claude mcp add --transport http --scope user tronsave"));
    let config: String = guide
        .split("config=")
        .nth(1)
        .unwrap()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "+/=".contains(*c))
        .collect();
    let config = base64::engine::general_purpose::STANDARD.decode(config).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&config).unwrap(),
        json!({ "url": "https://mcp.tronsave.io/oauth/mcp" })
    );
}

/// Agents and registries read descriptions to fill arguments; an undescribed one is a guess.
#[test]
fn every_input_is_described() {
    fn undescribed(schema: &Value, path: &str, out: &mut Vec<String>) {
        for (key, field) in schema["properties"].as_object().into_iter().flatten() {
            let path = format!("{path}.{key}");
            if field["description"].as_str().unwrap_or_default().is_empty() {
                out.push(path.clone());
            }
            undescribed(field, &path, out);
        }
        undescribed_children(schema, path, out);
    }
    fn undescribed_children(schema: &Value, path: &str, out: &mut Vec<String>) {
        if schema["items"].is_object() {
            undescribed(&schema["items"], &format!("{path}[]"), out);
        }
        schema["anyOf"].as_array().into_iter().flatten().for_each(|option| undescribed(option, path, out));
    }
    let mut missing = vec![];
    for tool in &tronsave_mcp::catalog::Catalog::load().tools {
        undescribed(&tool.source["inputSchema"], &tool.name, &mut missing);
    }
    assert!(missing.is_empty(), "{missing:?}");
}
