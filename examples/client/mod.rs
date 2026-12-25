//! Minimal MCP client shared by the examples.
#![allow(dead_code)] // each example uses a part of it
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use std::sync::Mutex;
use tronsave_mcp::{js, signature};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

pub struct Http(Client<HttpsConnector<HttpConnector>, Full<Bytes>>);

pub struct Answer {
    pub status: u16,
    pub session: Option<String>,
    pub body: Value,
}

impl Http {
    pub fn new() -> Self {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::aws_lc_rs::default_provider())
            .expect("TLS configuration")
            .https_or_http()
            .enable_http1()
            .build();
        Http(Client::builder(TokioExecutor::new()).build(https))
    }

    pub async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<Answer> {
        let mut request = Request::builder()
            .method(method)
            .uri(url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("user-agent", "tronsave-mcp-check");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let body = body.map(js::stringify).unwrap_or_default();
        let response = self.0.request(request.body(Full::new(body.into()))?).await?;
        let status = response.status().as_u16();
        let session = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let bytes = response.into_body().collect().await?.to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        Ok(Answer { status, session, body })
    }
}

/// A failed tool call: `{ code, message, retryable }`, whatever form the failure took.
#[derive(Debug)]
pub struct Failure(pub Value);

impl Failure {
    pub fn code(&self) -> &str {
        self.0["code"].as_str().unwrap_or("REJECTED")
    }
    pub fn message(&self) -> &str {
        self.0["message"].as_str().unwrap_or_default()
    }
}

/// A connection that starts with `initialize`, or, with `STATELESS=1`, a series of independent
/// requests as MCP 2026-07-28 defines them.
pub struct Session<'a> {
    http: &'a Http,
    url: String,
    headers: Vec<(String, String)>,
    /// `sessionId` of the login, which stateless calls carry as an argument.
    login: Option<Mutex<Option<String>>>,
    /// Result of `initialize` or `server/discover`.
    pub server: Value,
}

impl<'a> Session<'a> {
    pub async fn open(http: &'a Http, url: &str, authorization: Option<String>) -> Result<Self> {
        let mut headers: Vec<_> = authorization.map(|a| ("authorization".to_owned(), a)).into_iter().collect();
        if std::env::var_os("STATELESS").is_some() {
            let login = Some(Mutex::default());
            let mut session = Session { http, url: url.to_owned(), headers, login, server: Value::Null };
            let mut result = session.rpc("server/discover", json!({})).await?.body["result"].take();
            result["serverInfo"] = result["_meta"]["io.modelcontextprotocol/serverInfo"].take();
            session.server = result;
            return Ok(session);
        }
        let params = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "check", "version": "1" } });
        let message = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params });
        let mut answer = http.send("POST", url, &headers, Some(&message)).await?;
        let id = answer.session.ok_or_else(|| format!("initialize failed: {} {}", answer.status, answer.body))?;
        headers.push(("mcp-session-id".into(), id));
        let session = Session { http, url: url.to_owned(), headers, login: None, server: answer.body["result"].take() };
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        http.send("POST", url, &session.headers, Some(&initialized)).await?;
        Ok(session)
    }

    pub fn is_stateless(&self) -> bool {
        self.login.is_some()
    }

    pub async fn rpc(&self, method: &str, mut params: Value) -> Result<Answer> {
        let mut headers = self.headers.clone();
        if let Some(login) = &self.login {
            const VERSION: &str = "2026-07-28";
            let handle = login.lock().unwrap().clone();
            if let (Some(handle), Some(arguments)) = (handle, params["arguments"].as_object_mut()) {
                arguments.insert("sessionId".into(), json!(handle));
            }
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": VERSION,
                "io.modelcontextprotocol/clientInfo": { "name": "check", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            headers.push(("mcp-protocol-version".into(), VERSION.into()));
            headers.push(("mcp-method".into(), method.into()));
            let name = params["name"].as_str().or(params["uri"].as_str());
            headers.extend(name.map(|name| ("mcp-name".into(), name.into())));
        }
        let message = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.http.send("POST", &self.url, &headers, Some(&message)).await
    }

    pub async fn close(&self) -> Result<u16> {
        Ok(self.http.send("DELETE", &self.url, &self.headers, None).await?.status)
    }

    /// Calls a tool; the outer error is a transport problem.
    pub async fn try_tool(&self, name: &str, arguments: Value) -> Result<std::result::Result<Value, Failure>> {
        let mut body = self.rpc("tools/call", json!({ "name": name, "arguments": arguments })).await?.body;
        if !body["error"].is_null() {
            return Ok(Err(Failure(json!({ "code": "JSONRPC", "message": body["error"]["message"] }))));
        }
        let mut result = body["result"].take();
        if result["isError"] != true {
            return Ok(Ok(result["structuredContent"].take()));
        }
        let text = result["content"][0]["text"].as_str().unwrap_or_default().to_owned();
        Ok(Err(Failure(match serde_json::from_str::<Value>(&text) {
            Ok(mut envelope) if envelope["error"].is_object() => envelope["error"].take(),
            Ok(envelope) if envelope["success"] == false => envelope,
            _ => json!({ "code": "TEXT", "message": js::head(&text, 300) }),
        })))
    }

    pub async fn tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.try_tool(name, arguments).await?.map_err(|f| format!("{name}: {}", f.0).into())
    }

    /// The tool must fail with `code`.
    pub async fn refused(&self, name: &str, arguments: Value, code: &str) -> Result<Value> {
        match self.try_tool(name, arguments).await? {
            Err(failure) if failure.code() == code => Ok(json!(code)),
            other => Err(format!("{name}: expected {code}, got {other:?}").into()),
        }
    }

    /// Signs the server's login message like a wallet does.
    pub async fn login(&self, key: &[u8]) -> Result<Value> {
        let sign = self.tool("tronsave_get_sign_message", json!({})).await?;
        let signature = signature::sign_message(sign["message"].as_str().unwrap_or_default(), key).ok_or("bad key")?;
        let token = format!("{signature}_{}", sign["timestamp"]);
        let result = self.tool("tronsave_login", json!({ "signature": token })).await?;
        if let Some(login) = &self.login {
            *login.lock().unwrap() = result["sessionId"].as_str().map(str::to_owned);
        }
        Ok(result)
    }
}
