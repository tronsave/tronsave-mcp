//! Discovery documents, and clients that bring their own metadata document.
mod common;

use common::{Answer, Harness};
use serde_json::{Value, json};
use std::sync::Arc;

const BASE: &str = "https://mcp.example.test";

#[tokio::test]
async fn documents_are_published_and_agree_with_each_other() {
    let h = Harness::start(Arc::new(|_| Answer::Drop), &[("PUBLIC_BASE_URL", BASE)]).await;
    let get = async |url: &str| {
        let path = url.strip_prefix(BASE).unwrap_or(url);
        let reply = h.send("GET", path, &[], None).await;
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(reply.headers["access-control-allow-origin"], "*", "{path}");
        assert!(reply.headers.contains_key("etag") && reply.headers["cache-control"].contains("max-age"));
        reply
    };
    let catalog = get("/.well-known/ai-catalog.json").await;
    assert_eq!(catalog.headers["content-type"], "application/ai-catalog+json");
    let mut kinds = vec![];
    for entry in catalog.json()["entries"].as_array().unwrap() {
        let document = get(entry["url"].as_str().unwrap()).await;
        let kind = entry["type"].as_str().unwrap().to_owned();
        if kind == "application/mcp-server-card+json" {
            assert_eq!(document.headers["content-type"], kind);
            let card = document.json();
            assert!(card["description"].as_str().unwrap().len() <= 100);
            assert_eq!(card["version"], entry["version"]);
            assert_eq!(card["remotes"][0]["supportedProtocolVersions"][0], "2026-07-28");
        } else {
            let digest = format!("sha256:{}", tronsave_mcp::crypto::sha256_hex(&document.body));
            assert_eq!(entry["digest"], digest);
        }
        kinds.push(kind);
    }
    assert_eq!(kinds.len(), 3, "a self-hosted server only lists what it serves: {kinds:?}");

    let index = get("/.well-known/agent-skills/index.json").await.json();
    get(index["skills"][0]["url"].as_str().unwrap()).await;
    let links = get("/.well-known/api-catalog").await;
    assert!(links.headers["content-type"].starts_with("application/linkset+json"));
    for link in links.json()["linkset"].as_array().unwrap() {
        get(link["service-desc"][0]["href"].as_str().unwrap()).await;
    }
    let tag = catalog.headers["etag"].clone();
    let cached = h.send("GET", "/.well-known/ai-catalog.json", &[("if-none-match", &tag)], None).await;
    assert_eq!(cached.status, 304);
}

fn document(id: &str) -> Value {
    json!({ "client_id": id, "client_name": "Example", "redirect_uris": ["https://app.example.com/cb"], "token_endpoint_auth_method": "none" })
}

#[tokio::test]
async fn a_client_can_identify_itself_with_a_document() {
    let id = "https://app.example.com/client.json";
    let script = Arc::new(move |call: &common::Call| match (&*call.host, &*call.path) {
        ("app.example.com", "/client.json") => Answer::json(200, document(id).to_string()),
        ("app.example.com", "/copied.json") => Answer::json(200, document(id).to_string()),
        _ => Answer::json(200, r#"{"data":{"id":"1"}}"#),
    });
    let h = Harness::start(script, &[("PUBLIC_BASE_URL", BASE)]).await;
    let metadata = h.send("GET", "/.well-known/oauth-authorization-server", &[], None).await.json();
    assert_eq!(metadata["client_id_metadata_document_supported"], true);

    let authorize = async |id: &str, redirect: &str| {
        let query = format!(
            "/authorize?response_type=code&client_id={id}&redirect_uri={redirect}&state=s&code_challenge={}&code_challenge_method=S256",
            tronsave_mcp::crypto::code_challenge("verifier-verifier-verifier-verifier-verifier")
        );
        h.send("GET", &query, &[], None).await
    };
    let page = authorize(id, "https://app.example.com/cb").await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("published by <strong>app.example.com</strong>"));
    assert_eq!(authorize(id, "https://evil.example/cb").await.status, 400);
    // A document that names another address is somebody else's.
    assert_eq!(authorize("https://app.example.com/copied.json", "https://app.example.com/cb").await.status, 400);
    assert_eq!(authorize("https://app.example.com/copied.json", "https://app.example.com/cb").await.status, 400);
    let calls = h.take_calls();
    for path in ["/client.json", "/copied.json"] {
        assert_eq!(calls.iter().filter(|c| c.path == path).count(), 1, "{path} is fetched once");
    }

    let form = [("content-type", "application/x-www-form-urlencoded")];
    let request_id = page.body.split("name=\"request_id\" value=\"").nth(1).unwrap().split('"').next().unwrap();
    let body = format!("request_id={request_id}&method=apikey&api_key=good-key");
    let back = h.send("POST", "/oauth/signin", &form, Some(body)).await;
    let location = url::Url::parse(&back.headers["location"]).unwrap();
    let param = |name: &str| location.query_pairs().find(|(k, _)| k == name).unwrap().1.into_owned();
    assert_eq!(param("iss"), metadata["issuer"].as_str().unwrap());
    let body = format!(
        "grant_type=authorization_code&client_id={id}&code={}&code_verifier=verifier-verifier-verifier-verifier-verifier",
        param("code")
    );
    let tokens = h.send("POST", "/token", &form, Some(body)).await;
    assert_eq!(tokens.status, 200, "{}", tokens.body);
    assert!(tokens.json()["access_token"].is_string());
}
