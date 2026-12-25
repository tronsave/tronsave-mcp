//! What happens when TronSave is slow, broken or unreachable. Above all: a write is sent once.
mod common;

use common::{Answer, Harness, tool_error};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const KEY: &[(&str, &str)] = &[("authorization", "ApiKey test-key-1234")];
const FAST: &[(&str, &str)] = &[("GRAPHQL_TIMEOUT_MS", "150"), ("REST_TIMEOUT_MS", "150")];

fn healthy() -> String {
    json!({ "data": { "market": { "orderBook": [] }, "orders": { "create": { "code": 200, "success": true, "message": "ok" } } } })
        .to_string()
}

fn order() -> Value {
    json!({
        "paymentMethod": "internal", "orderReceiver": "TPWRQ2oDapD3YcgtKNYckQ9Vv7DF4yGNpJ", "orderResourceType": "ENERGY",
        "orderResourceAmount": 65000, "orderUnitPrice": 60, "orderDurationSec": 3600, "paymentPaymentAmount": 3900000,
    })
}

/// A server whose GraphQL upstream follows `answer` (given the attempt number, from 1). API keys
/// are always accepted.
async fn server(answer: impl Fn(usize) -> Answer + Send + Sync + 'static) -> (Harness, String) {
    let attempts = AtomicUsize::new(0);
    let script = move |call: &common::Call| {
        if !call.host.contains("dashboard") {
            return Answer::json(200, r#"{"data":{"id":"1"}}"#);
        }
        answer(attempts.fetch_add(1, Ordering::SeqCst) + 1)
    };
    let harness = Harness::start(Arc::new(script), FAST).await;
    let session = harness.initialize("/mcp").await;
    (harness, session)
}

async fn read(h: &Harness, session: &str) -> (Value, usize) {
    h.take_calls();
    let result = h.tool(session, &[], "tronsave_list_order_books", json!({ "resourceType": "ENERGY" })).await;
    (result, h.take_calls().len())
}

async fn write(h: &Harness, session: &str) -> (Value, usize) {
    h.tool(session, KEY, "tronsave_get_session_status", json!({})).await;
    h.take_calls();
    let result = h.tool(session, KEY, "tronsave_create_order", order()).await;
    (result, h.take_calls().len())
}

#[tokio::test]
async fn reads_are_retried_after_transient_failures() {
    let (h, s) = server(|n| if n <= 2 { Answer::json(503, "x") } else { Answer::json(200, healthy()) }).await;
    let (result, calls) = read(&h, &s).await;
    assert_eq!((&result["isError"], calls), (&json!(false), 3));

    let (h, s) = server(|_| Answer::json(503, "down")).await;
    let (result, calls) = read(&h, &s).await;
    let error = tool_error(&result);
    assert_eq!((&error["code"], &error["retryable"], calls), (&json!("GRAPHQL_HTTP_ERROR"), &json!(true), 3));
}

#[tokio::test]
async fn writes_are_never_repeated() {
    type Case = (fn() -> Answer, &'static str, bool);
    let cases: [Case; 8] = [
        (|| Answer::Drop, "UPSTREAM_UNREACHABLE", true),
        (|| Answer::Hang, "UPSTREAM_TIMEOUT", true),
        (|| Answer::json(503, "x"), "GRAPHQL_HTTP_ERROR", true),
        (|| Answer::json(504, "x"), "GRAPHQL_HTTP_ERROR", true),
        (|| Answer::json(200, "{}"), "GRAPHQL_NO_DATA", true),
        (|| Answer::json(200, r#"{"data":{}}"#), "ORDER_CREATE_EMPTY", true),
        (
            || Answer::json(200, r#"{"data":{"orders":{"create":{"success":true,"code":"x"}}}}"#),
            "WRITE_RESPONSE_UNEXPECTED",
            true,
        ),
        (|| Answer::json(400, "x"), "GRAPHQL_HTTP_ERROR", false),
    ];
    for (answer, code, unknown_outcome) in cases {
        let (h, s) = server(move |_| answer()).await;
        let (result, calls) = write(&h, &s).await;
        let error = tool_error(&result);
        assert_eq!((&error["code"], calls), (&json!(code), 1));
        if unknown_outcome {
            assert_eq!(error["retryable"], false);
            assert!(error["hint"].as_str().unwrap().contains("Do NOT repeat it"));
        }
    }
}

#[tokio::test]
async fn a_rest_order_without_an_id_is_not_a_success() {
    let input = json!({ "receiver": "TPWRQ2oDapD3YcgtKNYckQ9Vv7DF4yGNpJ", "resourceAmount": 65000 });
    for (body, code, unknown_outcome) in [
        (r#"{"error":true,"message":"NOT_ENOUGH_BALANCE","data":null}"#, "REST_ERROR", false),
        (r#"{"error":false,"data":{}}"#, "WRITE_RESPONSE_UNEXPECTED", true),
        ("{}", "WRITE_RESPONSE_UNEXPECTED", true),
    ] {
        let script = move |call: &common::Call| {
            Answer::json(200, if call.path.contains("buy-resource") { body } else { r#"{"data":{"id":"1"}}"# })
        };
        let h = Harness::start(Arc::new(script), FAST).await;
        let s = h.initialize("/mcp").await;
        let error = tool_error(&h.tool(&s, KEY, "tronsave_internal_order_create", input.clone()).await);
        assert_eq!((&error["code"], &error["retryable"]), (&json!(code), &json!(false)));
        let hint = error["hint"].as_str().unwrap_or_default();
        assert_eq!(hint.contains("Do NOT repeat it"), unknown_outcome, "{error}");
    }
}

#[tokio::test]
async fn a_wallet_login_is_checked() {
    use tronsave_mcp::{js, signature};
    const KEY: [u8; 32] = [0x11; 32];
    let wallet = signature::wallet_address(&KEY).unwrap();
    let refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let refuse = refused.clone();
    let script = move |_: &common::Call| match refuse.load(Ordering::SeqCst) {
        true => Answer::json(500, r#"{"errors":[{"message":"Context creation failed: TSAS:200 SIGNATURE_INVALID"}]}"#),
        false => Answer::json(200, r#"{"data":{"user":{"internalAcc":null}}}"#),
    };
    let h = Harness::start(Arc::new(script), FAST).await;
    let s = h.initialize("/mcp").await;
    let signed_at = js::now_unix() - 1_000;
    let login = async |text: &str, address: &str| {
        let token = format!("{}_{signed_at}", signature::sign_message(text, &KEY).unwrap());
        h.tool(&s, &[], "tronsave_login", json!({ "signature": token, "walletAddress": address })).await
    };
    let decimal = signed_at.to_string();
    let message = tronsave_mcp::crypto::hex(decimal.as_bytes());

    let good = login(&message, &wallet).await;
    assert_eq!(good["structuredContent"]["walletAddress"], json!(wallet), "{good}");
    let expires = good["structuredContent"]["expiresAt"].as_str().unwrap();
    assert!(
        expires < &*js::iso_from_unix(js::now_unix() + 86_400 - 900),
        "the login outlives its signature: {expires}"
    );
    assert_eq!(login(&message, "").await["isError"], false);
    assert_eq!(tool_error(&login(&decimal, &wallet).await)["code"], "SIGNATURE_ADDRESS_MISMATCH");
    refused.store(true, Ordering::SeqCst);
    assert_eq!(tool_error(&login(&message, &wallet).await)["code"], "UPSTREAM_UNAUTHORIZED");
}

#[tokio::test]
async fn a_busy_upstream_does_not_make_a_key_invalid() {
    for (status, code, retryable) in [(429, "REST_ERROR", true), (401, "INVALID_API_KEY", false)] {
        let h = Harness::start(Arc::new(move |_| Answer::json(status, "{}")), FAST).await;
        let s = h.initialize("/mcp").await;
        let error = tool_error(&h.tool(&s, KEY, "tronsave_get_internal_account", json!({})).await);
        assert_eq!((&error["code"], &error["retryable"]), (&json!(code), &json!(retryable)), "{error}");
    }
}

#[tokio::test]
async fn a_client_that_disconnects_does_not_cancel_its_write() {
    use tokio::io::AsyncWriteExt;
    let finished = Arc::new(AtomicUsize::new(0));
    let seen = finished.clone();
    let (h, s) = server(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Answer::json(200, healthy())
    })
    .await;
    h.tool(&s, KEY, "tronsave_get_session_status", json!({})).await;
    let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "tronsave_create_order", "arguments": order() } }).to_string();
    let mut socket = tokio::net::TcpStream::connect(h.origin.strip_prefix("http://").unwrap()).await.unwrap();
    let head = format!(
        "POST /mcp HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\nauthorization: ApiKey test-key-1234\r\nmcp-session-id: {s}\r\ncontent-length: {}\r\n\r\n{message}",
        message.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    // Leaves once the write is at TronSave: before that, nothing needs protection.
    while finished.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    drop(socket);
    let done = r#"{outcome="ok",tool="tronsave_create_order"} 1"#;
    let mut metrics = String::new();
    for _ in 0..100 {
        metrics = h.send("GET", "/metrics", &[], None).await.body;
        if metrics.contains(done) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(metrics.contains(done), "{metrics}");
}

#[tokio::test]
async fn shutdown_waits_for_a_write_in_flight() {
    let (h, s) = server(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        Answer::json(200, healthy())
    })
    .await;
    let (result, ()) = tokio::join!(write(&h, &s), async {
        while !h.calls.lock().unwrap().iter().any(|c| c.host.contains("dashboard")) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        h.stop().await;
    });
    assert_eq!((&result.0["isError"], result.1), (&json!(false), 1));
}

#[tokio::test]
async fn the_circuit_opens_after_repeated_connection_failures() {
    let (h, s) = server(|_| Answer::Drop).await;
    for _ in 0..5 {
        assert_eq!(tool_error(&read(&h, &s).await.0)["code"], "UPSTREAM_UNREACHABLE");
    }
    let (result, calls) = read(&h, &s).await;
    let error = tool_error(&result);
    assert_eq!((&error["code"], &error["retryable"], calls), (&json!("UPSTREAM_UNAVAILABLE"), &json!(true), 0));
    let (result, calls) = write(&h, &s).await;
    let error = tool_error(&result);
    assert_eq!((&error["code"], &error["retryable"], calls), (&json!("UPSTREAM_UNAVAILABLE"), &json!(false), 0));
}

#[tokio::test]
async fn compressed_answers_are_decoded() {
    let gzip = {
        let mut out = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
        out.write_all(healthy().as_bytes()).unwrap();
        out.finish().unwrap()
    };
    let deflate = {
        let mut out = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
        out.write_all(healthy().as_bytes()).unwrap();
        out.finish().unwrap()
    };
    let raw_deflate = {
        let mut out = flate2::write::DeflateEncoder::new(vec![], flate2::Compression::fast());
        out.write_all(healthy().as_bytes()).unwrap();
        out.finish().unwrap()
    };
    for (encoding, body) in [("gzip", gzip), ("deflate", deflate), ("deflate", raw_deflate)] {
        let (h, s) =
            server(move |_| Answer::Reply(200, vec![("content-encoding", encoding.into())], body.clone())).await;
        assert_eq!(read(&h, &s).await.0["structuredContent"], json!({ "orderBook": [] }), "{encoding}");
    }
}

#[tokio::test]
async fn unusable_answers_are_reported_without_details() {
    for (body, code) in [("not json", "INTERNAL_ERROR"), ("null", "INTERNAL_ERROR"), ("[]", "GRAPHQL_NO_DATA")] {
        let (h, s) = server(move |_| Answer::json(200, body)).await;
        let error = tool_error(&read(&h, &s).await.0);
        assert_eq!(error["code"], code, "{body}: {error}");
    }
}
