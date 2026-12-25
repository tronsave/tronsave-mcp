//! The health listener that monitoring reads, and the public checks next to it.
mod common;

use common::{Answer, Harness};
use serde_json::json;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn get(origin: &str, method: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(origin.strip_prefix("http://").unwrap()).await.unwrap();
    let request = format!("{method} {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), body.to_owned())
}

#[tokio::test]
async fn reports_a_healthy_server() {
    let (h, health) = Harness::start_with_health(Arc::new(|_| Answer::json(200, "{}")), &[]).await;
    h.initialize("/mcp").await;
    for path in ["/health", "/ready", "/"] {
        let (status, body) = get(&health, "GET", path).await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!((status, &body["status"], &body["ready"]), (200, &json!("ok"), &json!(true)), "{path}");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["upstream"]["breakers"]["mainnet"], json!({ "graphql": "closed", "rest": "closed" }));
        assert!(body["traffic"]["http_requests"].as_u64().unwrap() > 0);
    }
    let (_, metrics) = get(&health, "GET", "/metrics").await;
    for line in ["tronsave_mcp_redis_up 1", "tronsave_mcp_upstream_up 1", "tronsave_mcp_http_requests_total{"] {
        assert!(metrics.contains(line), "{line} is missing in {metrics}");
    }
    assert_eq!(get(&health, "GET", "/mcp").await.0, 404);
    assert_eq!(get(&health, "POST", "/health").await.0, 405);
    assert_eq!(get(&health, "HEAD", "/health").await, (200, String::new()));
}

#[tokio::test]
async fn an_unreachable_upstream_degrades_and_a_lost_redis_takes_the_server_down() {
    let (_h, health) = Harness::start_with_health(Arc::new(|_| Answer::Drop), &[]).await;
    let (status, body) = get(&health, "GET", "/health").await;
    assert_eq!(status, 200);
    assert!(body.contains(r#""status":"degraded""#) && body.contains("upstream_unreachable"), "{body}");

    let settings = [("REDIS_URL", "redis://user:secret@127.0.0.1:1")];
    let (h, health) = Harness::start_with_health(Arc::new(|_| Answer::json(200, "{}")), &settings).await;
    for path in ["/health", "/ready"] {
        let (status, body) = get(&health, "GET", path).await;
        assert_eq!(status, 503);
        assert!(body.contains(r#""status":"down""#) && body.contains("redis_unreachable"), "{body}");
        assert!(!body.contains("secret") && !body.contains("127.0.0.1"), "{body}");
    }
    // The public port has neither endpoint, and answers `initialize` as it always has.
    assert_eq!(h.send("GET", "/health", &[], None).await.status, 404);
    let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } });
    let reply = h.rpc("/mcp", None, &[], message).await;
    assert_eq!(reply.status, 400);
    assert_eq!(reply.json()["error"], json!({ "code": -32700, "message": "Parse error" }));
    assert_eq!(reply.headers["x-powered-by"], "Express");
}
