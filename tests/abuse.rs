//! What one caller must not be able to do to TronSave, to other callers, or to their own credentials.
mod common;

use common::{Answer, Harness, tool_error};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Duration, sleep};

fn healthy() -> Answer {
    Answer::json(200, r#"{"data":{"orderBook":[]}}"#)
}

#[tokio::test]
async fn a_batch_reaches_upstream_a_few_calls_at_a_time() {
    let h = Harness::start(Arc::new(|_| Answer::Hang), &[("GRAPHQL_TIMEOUT_MS", "60000")]).await;
    let session = h.initialize("/mcp").await;
    let call = |id: usize| {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": "tronsave_list_order_books", "arguments": { "resourceType": "ENERGY" } } })
    };
    let batch: Vec<Value> = (0..32).map(call).collect();
    let headers = [("mcp-session-id", &*session)];
    let seen = AtomicUsize::new(0);
    tokio::select! {
        _ = h.rpc("/mcp", None, &headers, json!(batch)) => panic!("upstream never answers"),
        () = async {
            for _ in 0..20 {
                sleep(Duration::from_millis(50)).await;
                seen.fetch_add(h.take_calls().len(), Ordering::Relaxed);
            }
        } => {}
    }
    assert_eq!(seen.into_inner(), 8);
}

#[tokio::test]
async fn a_batch_is_answered_in_full_and_in_order() {
    let h = Harness::start(Arc::new(|_| healthy()), &[]).await;
    let session = h.initialize("/mcp").await;
    let batch: Vec<Value> = (0..32).map(|id| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" })).collect();
    let reply = h.rpc("/mcp", None, &[("mcp-session-id", &*session)], json!(batch)).await.json();
    let ids: Vec<_> = reply.as_array().unwrap().iter().map(|r| r["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, (0..32).collect::<Vec<_>>());
    let batch: Vec<Value> = (0..33).map(|id| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" })).collect();
    let reply = h.rpc("/mcp", None, &[("mcp-session-id", &*session)], json!(batch)).await;
    assert_eq!((reply.status, &reply.json()["error"]["code"]), (400, &json!(-32600)));
}

#[tokio::test]
async fn a_login_stays_on_its_network() {
    let h = Harness::start(Arc::new(|_| Answer::json(200, r#"{"data":{"id":"1"}}"#)), &[]).await;
    let session = h.initialize("/mcp").await;
    h.tool(&session, &[], "tronsave_login", json!({ "apiKey": "mainnet-key-1" })).await;
    h.take_calls();
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "tronsave_internal_order_history", "arguments": {} } });
    let headers = [("mcp-session-id", &*session)];
    let reply = h.rpc("/testnet/mcp", None, &headers, call.clone()).await.json();
    assert_eq!(tool_error(&reply["result"])["code"], "SESSION_REQUIRED", "{reply}");
    assert!(h.take_calls().is_empty(), "the key went to the other network");
    h.rpc("/mcp", None, &headers, call).await;
    assert_eq!(h.take_calls()[0].headers["apikey"], "mainnet-key-1");
}

#[tokio::test]
async fn an_order_id_cannot_name_another_endpoint() {
    let h = Harness::start(Arc::new(|_| healthy()), &[]).await;
    let session = h.initialize("/mcp").await;
    h.tool(&session, &[], "tronsave_login", json!({ "apiKey": "key-1" })).await;
    h.take_calls();
    for id in [".", ".."] {
        let result = h.tool(&session, &[], "tronsave_internal_order_details", json!({ "orderId": id })).await;
        assert!(tool_error(&result)["message"].as_str().unwrap().contains("ORDER_NOT_FOUND"));
    }
    assert!(h.take_calls().is_empty());
}

#[tokio::test]
async fn request_metrics_have_one_series_per_route() {
    let (h, health) = Harness::start_with_health(Arc::new(|_| healthy()), &[]).await;
    for path in ["/mcp", "/MCP", "/Mcp/", "/mCP"] {
        h.rpc(path, None, &[], json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })).await;
    }
    let metrics = h.send("GET", "/metrics", &[], None).await.body;
    let series: Vec<_> = metrics.lines().filter(|l| l.starts_with("tronsave_mcp_http_requests_total{")).collect();
    assert_eq!(series, [r#"tronsave_mcp_http_requests_total{route="/mcp",status="400"} 4"#], "{health}");
}

#[tokio::test]
async fn an_unread_stream_does_not_pile_up_answers() {
    let h = Harness::start(Arc::new(|_| healthy()), &[]).await;
    let mut stream = TcpStream::connect(h.origin.strip_prefix("http://").unwrap()).await.unwrap();
    stream.write_all(b"GET /sse HTTP/1.1\r\nhost: x\r\n\r\n").await.unwrap();
    let mut head = vec![0; 2048];
    let mut read = 0;
    while !String::from_utf8_lossy(&head[..read]).contains("sessionId=") {
        let more = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut head[read..])).await;
        let more = more.expect("the stream stays silent").unwrap();
        assert!(more > 0, "stream ended");
        read += more;
    }
    let text = String::from_utf8_lossy(&head[..read]).into_owned();
    let path = text.split("data: ").nth(1).unwrap().lines().next().unwrap().to_owned();
    let mut refused = 0;
    for id in 0..400 {
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" });
        match h.rpc(&path, None, &[], message).await.status {
            202 => {}
            429 => refused += 1,
            other => panic!("{other}"),
        }
    }
    assert!(refused > 200, "only {refused} of 400 were refused");
}

#[tokio::test]
async fn rate_limits_count_the_address_the_proxy_reports() {
    let h = Harness::start(Arc::new(|_| healthy()), &[("PUBLIC_BASE_URL", "http://127.0.0.1")]).await;
    let mut accepted = 0;
    for i in 0..30 {
        let forged = format!("10.0.0.{i}");
        let headers =
            [("content-type", "application/json"), ("x-forwarded-for", &*forged), ("x-forwarded-for", "203.0.113.9")];
        let body = json!({ "redirect_uris": ["https://a.test/cb"] }).to_string();
        accepted += usize::from(h.send("POST", "/register", &headers, Some(body)).await.status == 201);
    }
    assert_eq!(accepted, 20);
}

#[tokio::test]
async fn registration_refuses_what_no_client_needs() {
    let h = Harness::start(Arc::new(|_| healthy()), &[("PUBLIC_BASE_URL", "http://127.0.0.1")]).await;
    for body in [
        json!({ "redirect_uris": ["file:///etc/passwd"] }),
        json!({ "redirect_uris": ["blob:https://claude.ai/x"] }),
        json!({ "redirect_uris": ["https://a.test/cb"], "client_name": "x".repeat(9000) }),
    ] {
        let headers = [("content-type", "application/json")];
        let reply = h.send("POST", "/register", &headers, Some(body.to_string())).await;
        assert_eq!((reply.status, &reply.json()["error"]), (400, &json!("invalid_client_metadata")));
    }
}
