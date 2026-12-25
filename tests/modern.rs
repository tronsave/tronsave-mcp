//! MCP 2026-07-28: requests without sessions, on the endpoints that also serve older clients.
mod common;

use common::{Answer, Harness, Reply, tool_error};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const VERSION: &str = "2026-07-28";

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn request(method: &str, mut params: Value) -> Value {
    params["_meta"] = meta();
    json!({ "jsonrpc": "2.0", "id": "r-1", "method": method, "params": params })
}

/// Sends a request with the headers a client derives from it.
async fn send(h: &Harness, path: &str, extra: &[(&str, &str)], message: &Value) -> Reply {
    let params = &message["params"];
    let name = params["name"].as_str().or(params["uri"].as_str()).unwrap_or_default().to_owned();
    let mut headers = vec![("mcp-protocol-version", VERSION), ("mcp-method", message["method"].as_str().unwrap())];
    if matches!(message["method"].as_str(), Some("tools/call" | "prompts/get" | "resources/read")) {
        headers.push(("mcp-name", &name));
    }
    headers.extend_from_slice(extra);
    h.rpc(path, None, &headers, message.clone()).await
}

async fn call(h: &Harness, path: &str, tool: &str, arguments: Value) -> Value {
    let reply = send(h, path, &[], &request("tools/call", json!({ "name": tool, "arguments": arguments }))).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()["result"].take()
}

async fn start() -> Harness {
    Harness::start(Arc::new(|_| Answer::json(200, r#"{"data":{"id":"1","balance":"5"}}"#)), &[]).await
}

#[tokio::test]
async fn lists_need_no_session_and_can_be_cached() {
    let h = start().await;
    for (method, field, count) in [
        ("server/discover", "supportedVersions", 1),
        ("tools/list", "tools", 53),
        ("resources/list", "resources", 2),
        ("resources/templates/list", "resourceTemplates", 0),
        ("prompts/list", "prompts", 2),
        ("skills/list", "skills", 1),
    ] {
        // A session id from an older connection means nothing here.
        let reply = send(&h, "/mcp", &[("mcp-session-id", "stale")], &request(method, json!({}))).await;
        assert_eq!(reply.status, 200, "{method}: {}", reply.body);
        assert!(!reply.headers.contains_key("mcp-session-id"));
        let answer = reply.json();
        let result = &answer["result"];
        assert_eq!((&answer["id"], &result["resultType"]), (&json!("r-1"), &json!("complete")));
        assert_eq!(result[field].as_array().unwrap().len(), count, "{method}");
        assert_eq!((&result["cacheScope"], result["ttlMs"].is_u64()), (&json!("public"), true));
        assert_eq!(result["_meta"]["io.modelcontextprotocol/serverInfo"]["title"], "TronSave");
    }
    let bad = send(&h, "/mcp", &[], &request("tools/list", json!({ "cursor": "x" }))).await.json();
    assert_eq!(bad["error"]["code"], -32602);
}

#[tokio::test]
async fn tools_carry_the_login_as_an_argument() {
    let h = start().await;
    let list = send(&h, "/mcp", &[], &request("tools/list", json!({}))).await.json();
    for tool in list["result"]["tools"].as_array().unwrap() {
        let takes_login = tool["inputSchema"]["properties"].get("sessionId").is_some();
        let public = tool["_meta"]["io.tronsave/auth"] == "public";
        assert!(takes_login || public, "{}", tool["name"]);
        assert!(tool.get("execution").is_none() && tool["inputSchema"].get("$schema").is_none());
    }
    let discover = send(&h, "/mcp", &[], &request("server/discover", json!({}))).await.json();
    let instructions = discover["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("pass it as the sessionId argument") && !instructions.contains("never put session"));

    let login = call(&h, "/mcp", "tronsave_login", json!({ "apiKey": "key-1" })).await;
    let session = login["structuredContent"]["sessionId"].as_str().unwrap().to_owned();
    h.take_calls();
    let account = call(&h, "/mcp", "tronsave_get_internal_account", json!({ "sessionId": session })).await;
    assert_eq!(account["isError"], false, "{account}");
    let calls = h.take_calls();
    assert_eq!(calls[0].headers["apikey"], "key-1");
    assert!(!calls[0].headers["x-mcp-session-id"].contains(&session), "the handle left the server");

    // Without the handle nobody is logged in, and it works on its own network only.
    let refused = call(&h, "/mcp", "tronsave_get_internal_account", json!({})).await;
    assert_eq!(tool_error(&refused)["code"], "SESSION_REQUIRED");
    let refused = call(&h, "/testnet/mcp", "tronsave_get_internal_account", json!({ "sessionId": session })).await;
    assert_eq!(tool_error(&refused)["code"], "SESSION_REQUIRED");

    let status = call(&h, "/mcp", "tronsave_get_session_status", json!({ "sessionId": session })).await;
    assert_eq!(status["structuredContent"]["authMode"], "api-key");
    call(&h, "/mcp", "tronsave_logout", json!({ "sessionId": session })).await;
    let gone =
        call(&h, "/mcp", "tronsave_list_order_books", json!({ "sessionId": session, "resourceType": "ENERGY" })).await;
    assert!(tool_error(&gone)["hint"].as_str().unwrap().contains("tronsave_login"));
    let status = call(&h, "/mcp", "tronsave_get_session_status", json!({ "sessionId": session })).await;
    assert_eq!(status["structuredContent"]["authMode"], "none");
}

#[tokio::test]
async fn malformed_requests_get_the_defined_errors() {
    let h = start().await;
    let error =
        |reply: Reply| (reply.status, reply.json()["error"]["code"].as_i64().unwrap(), reply.json()["id"].clone());
    let id = json!("r-1");
    let list = request("tools/list", json!({}));

    let wrong = send(&h, "/mcp", &[], &request("ping", json!({}))).await;
    assert_eq!(error(wrong), (404, -32601, id.clone()));
    let mut no_capabilities = list.clone();
    no_capabilities["params"]["_meta"].as_object_mut().unwrap().remove("io.modelcontextprotocol/clientCapabilities");
    assert_eq!(error(send(&h, "/mcp", &[], &no_capabilities).await), (400, -32602, id.clone()));

    let headers = [("mcp-protocol-version", VERSION)];
    assert_eq!(error(h.rpc("/mcp", None, &headers, list.clone()).await), (400, -32020, id.clone()));
    let headers = [("mcp-protocol-version", VERSION), ("mcp-method", "prompts/list")];
    assert_eq!(error(h.rpc("/mcp", None, &headers, list.clone()).await), (400, -32020, id.clone()));

    let mut future = list.clone();
    future["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let headers = [("mcp-protocol-version", "2099-01-01"), ("mcp-method", "tools/list")];
    let reply = h.rpc("/mcp", None, &headers, future).await;
    assert_eq!(reply.json()["error"]["data"], json!({ "supported": [VERSION], "requested": "2099-01-01" }));
    assert_eq!(error(reply), (400, -32022, id.clone()));

    let unknown = request("tools/call", json!({ "name": "nope", "arguments": {} }));
    assert_eq!(error(send(&h, "/mcp", &[], &unknown).await).1, -32602);
    let missing = request("resources/read", json!({ "uri": "skill://none/SKILL.md" }));
    assert_eq!(send(&h, "/mcp", &[], &missing).await.json()["error"]["data"]["uri"], "skill://none/SKILL.md");
    // Requests come one at a time.
    let reply = h.rpc("/mcp", None, &[("mcp-protocol-version", VERSION)], json!([list])).await;
    assert_eq!(reply.status, 400);
}

#[tokio::test]
async fn arguments_may_be_left_out() {
    let h = start().await;
    let reply = send(&h, "/mcp", &[], &request("tools/call", json!({ "name": "tronsave_get_session_status" }))).await;
    assert_eq!(reply.json()["result"]["isError"], false, "{}", reply.body);
}

#[tokio::test]
async fn malformed_fields_are_refused() {
    let h = start().await;
    let code = async |message: &Value| send(&h, "/mcp", &[], message).await.json()["error"]["code"].as_i64().unwrap();
    let status = "tronsave_get_session_status";
    let handle = request("tools/call", json!({ "name": status, "arguments": { "sessionId": 5 } }));
    assert_eq!(code(&handle).await, -32602);
    let filter = request("subscriptions/listen", json!({ "notifications": { "toolsListChanged": "yes" } }));
    assert_eq!(code(&filter).await, -32602);
    let mut client = request("tools/list", json!({}));
    client["params"]["_meta"]["io.modelcontextprotocol/clientInfo"] = json!(42);
    assert_eq!(code(&client).await, -32602);
    let mut long = request("subscriptions/listen", json!({ "notifications": {} }));
    long["id"] = json!("x".repeat(300));
    assert_eq!(code(&long).await, -32600);

    // An id that cannot be repeated is left out of the answer.
    let mut fraction = request("tools/list", json!({}));
    fraction["id"] = json!(1.5);
    let reply = send(&h, "/mcp", &[], &fraction).await;
    assert_eq!((reply.status, reply.json().get("id")), (400, None));
    let headers = [("mcp-protocol-version", VERSION), ("content-type", "application/json")];
    let reply = h.send("POST", "/mcp", &headers, Some("{oops".into())).await;
    assert_eq!((reply.status, &reply.json()["error"]["code"]), (400, &json!(-32700)));
    assert!(reply.json().get("id").is_none());
}

#[tokio::test]
async fn an_encoded_name_header_is_decoded() {
    let h = start().await;
    let message = request("resources/read", json!({ "uri": "tronsave://guide/agent" }));
    let headers = [
        ("mcp-protocol-version", VERSION),
        ("mcp-method", "resources/read"),
        ("mcp-name", "=?base64?dHJvbnNhdmU6Ly9ndWlkZS9hZ2VudA==?="),
    ];
    let guide = h.rpc("/mcp", None, &headers, message).await.json();
    let text = guide["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("pass it as the sessionId argument"));
}

#[tokio::test]
async fn skills_match_their_manifest() {
    let h = start().await;
    let list = send(&h, "/mcp", &[], &request("skills/list", json!({}))).await.json();
    let skill = &list["result"]["skills"][0];
    let got = send(&h, "/mcp", &[], &request("skills/get", json!({ "uri": skill["uri"] }))).await.json();
    assert_eq!(&got["result"]["skill"], skill);
    let read = send(&h, "/mcp", &[], &request("resources/read", json!({ "uri": skill["uri"] }))).await.json();
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(skill["resources"][0]["size"], text.len());
    assert_eq!(skill["resources"][0]["digest"], format!("sha256:{}", tronsave_mcp::crypto::sha256_hex(text)));
}

#[tokio::test]
async fn prompt_arguments_are_completed() {
    let h = start().await;
    let params = json!({ "ref": { "type": "ref/prompt", "name": "buy_resource" }, "argument": { "name": "resourceType", "value": "en" } });
    let reply = send(&h, "/mcp", &[], &request("completion/complete", params)).await.json();
    assert_eq!(reply["result"]["completion"]["values"], json!(["ENERGY"]));
}

#[tokio::test]
async fn a_subscription_is_acknowledged_first() {
    let h = start().await;
    let mut stream = TcpStream::connect(h.origin.strip_prefix("http://").unwrap()).await.unwrap();
    let body = request("subscriptions/listen", json!({ "notifications": { "toolsListChanged": true } })).to_string();
    let head = format!(
        "POST /mcp HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\nmcp-protocol-version: {VERSION}\r\nmcp-method: subscriptions/listen\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = String::new();
    while !answer.contains("\n\ndata") && !answer.contains("}\n\n") {
        let mut chunk = [0; 2048];
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk)).await;
        let n = read.expect("the stream stays silent").unwrap();
        assert!(n > 0, "stream ended: {answer}");
        answer.push_str(std::str::from_utf8(&chunk[..n]).unwrap());
    }
    assert!(answer.contains("text/event-stream") && answer.contains("x-accel-buffering: no"), "{answer}");
    let data = answer.split("data: ").nth(1).unwrap().lines().next().unwrap();
    let first: Value = serde_json::from_str(data).unwrap();
    assert_eq!(first["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(first["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], "r-1");
}

#[tokio::test]
async fn a_trace_reaches_tronsave() {
    let h = start().await;
    let trace = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    for (given, sent) in [(trace, Some(trace)), ("00-zz\r\nx: y", None)] {
        let mut message = request("tools/call", json!({ "name": "tronsave_get_market_overview", "arguments": {} }));
        message["params"]["_meta"]["traceparent"] = json!(given);
        h.take_calls();
        send(&h, "/mcp", &[], &message).await;
        assert_eq!(h.take_calls()[0].headers.get("traceparent").map(String::as_str), sent);
    }
}

#[tokio::test]
async fn web_pages_cannot_reach_a_private_server() {
    let h = start().await;
    let list = request("tools/list", json!({}));
    for (origin, status) in [("http://evil.example", 403), ("null", 403), ("http://localhost:6274", 200)] {
        assert_eq!(send(&h, "/mcp", &[("origin", origin)], &list).await.status, status, "{origin}");
    }
    let hosted = Harness::start(Arc::new(|_| Answer::Drop), &[("PUBLIC_BASE_URL", "https://mcp.example.test")]).await;
    assert_eq!(send(&hosted, "/mcp", &[("origin", "https://app.example")], &list).await.status, 200);
}

#[tokio::test]
async fn the_oauth_endpoint_asks_for_a_sign_in() {
    let h = Harness::start(Arc::new(|_| Answer::Drop), &[("PUBLIC_BASE_URL", "https://mcp.example.test")]).await;
    let list = request("tools/list", json!({}));
    let reply = send(&h, "/oauth/mcp", &[], &list).await;
    assert_eq!((reply.status, &reply.json()["id"]), (401, &json!("r-1")));
    assert!(reply.headers["www-authenticate"].contains("/.well-known/oauth-protected-resource/oauth/mcp"));
    let reply = send(&h, "/mcp", &[("authorization", "Bearer tsv_at_unknown")], &list).await;
    assert_eq!(reply.status, 401);
    assert!(reply.headers["www-authenticate"].contains("invalid_token"));
}
