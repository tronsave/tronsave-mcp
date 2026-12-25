//! Test harness: a real server on a loopback port with a scripted TronSave behind it.
#![allow(dead_code)]
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tronsave_mcp::{app::App, config::Config, http};

pub const WALLET_KEY: [u8; 32] = [0x11; 32];

/// One request as TronSave saw it.
#[derive(Clone, Debug)]
pub struct Call {
    pub host: String,
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// What TronSave does with a request.
pub enum Answer {
    Reply(u16, Vec<(&'static str, String)>, Vec<u8>),
    /// Close the connection without answering.
    Drop,
    /// Never answer.
    Hang,
}

impl Answer {
    pub fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Answer::Reply(status, vec![("content-type", "application/json".into())], body.into())
    }
}

pub type Script = Arc<dyn Fn(&Call) -> Answer + Send + Sync>;

pub struct Harness {
    pub origin: String,
    pub calls: Arc<Mutex<Vec<Call>>>,
    client: Client<HttpConnector, Full<Bytes>>,
    server: Mutex<Option<(oneshot::Sender<()>, JoinHandle<()>)>>,
}

pub struct Reply {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn header_map(headers: &hyper::HeaderMap) -> BTreeMap<String, String> {
    headers.iter().map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect()
}

async fn upstream(script: Script, calls: Arc<Mutex<Vec<Call>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let (script, calls) = (script.clone(), calls.clone());
            let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                let (script, calls) = (script.clone(), calls.clone());
                async move {
                    let (head, body) = request.into_parts();
                    let body = body.collect().await.map(|b| b.to_bytes()).unwrap_or_default();
                    // `/<original host>/<path>`, see `Config::upstream_override`.
                    let target = head.uri.path_and_query().map_or("/", |p| p.as_str())[1..].to_owned();
                    let (host, path) = target.split_once('/').unwrap_or((&target, ""));
                    let mut headers = header_map(&head.headers);
                    ["host", "content-length", "accept-encoding"].iter().for_each(|h| drop(headers.remove(*h)));
                    let call = Call {
                        host: host.to_owned(),
                        method: head.method.to_string(),
                        path: format!("/{path}"),
                        headers,
                        body: String::from_utf8_lossy(&body).into_owned(),
                    };
                    calls.lock().unwrap().push(call.clone());
                    match script(&call) {
                        Answer::Drop => Err(std::io::Error::other("dropped")),
                        Answer::Hang => std::future::pending().await,
                        Answer::Reply(status, headers, body) => {
                            let mut response = Response::builder().status(status);
                            for (name, value) in headers {
                                response = response.header(name, value);
                            }
                            Ok(response.body(Full::new(Bytes::from(body))).unwrap())
                        }
                    }
                }
            });
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket), service));
        }
    });
    port
}

impl Harness {
    pub async fn start(script: Script, settings: &[(&str, &str)]) -> Self {
        Self::start_with_health(script, settings).await.0
    }

    /// Also returns the origin of the health listener.
    pub async fn start_with_health(script: Script, settings: &[(&str, &str)]) -> (Self, String) {
        let calls = Arc::<Mutex<Vec<Call>>>::default();
        let port = upstream(script, calls.clone()).await;
        let mut vars: HashMap<String, String> = [
            ("NODE_ENV", "test".to_owned()),
            ("REDIS_URL", "memory".into()),
            ("TRONSAVE_UPSTREAM_OVERRIDE", format!("http://127.0.0.1:{port}")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        vars.extend(settings.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let app = App::new(Config::parse(&vars, false).unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let health = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let health_origin = format!("http://{}", health.local_addr().unwrap());
        tokio::spawn(tronsave_mcp::health::serve(app.clone(), health));
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(http::serve(app, listener, async move {
            // A test that ends without `stop` only drops the sender.
            if stopped.await.is_err() {
                std::future::pending::<()>().await;
            }
        }));
        let client = Client::builder(TokioExecutor::new()).build_http();
        let harness = Harness { origin, calls, client, server: Mutex::new(Some((stop, server))) };
        (harness, health_origin)
    }

    pub async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<String>) -> Reply {
        let mut request = Request::builder().method(method).uri(format!("{}{path}", self.origin));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        // Like fetch: a body, even an empty one, always announces its length.
        if let Some(body) = &body {
            request = request.header("content-length", body.len());
        }
        let request = request.body(Full::new(Bytes::from(body.unwrap_or_default()))).unwrap();
        let response = self.client.request(request).await.unwrap();
        let (head, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        Reply {
            status: head.status.as_u16(),
            headers: header_map(&head.headers),
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    pub async fn rpc(&self, path: &str, session: Option<&str>, extra: &[(&str, &str)], message: Value) -> Reply {
        let mut headers = vec![("content-type", "application/json"), ("accept", "application/json, text/event-stream")];
        headers.extend(session.map(|id| ("mcp-session-id", id)));
        headers.extend_from_slice(extra);
        self.send("POST", path, &headers, Some(message.to_string())).await
    }

    pub async fn initialize(&self, path: &str) -> String {
        let params = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } });
        let message = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params });
        self.rpc(path, None, &[], message).await.headers["mcp-session-id"].clone()
    }

    /// Calls a tool and returns the `CallToolResult`.
    pub async fn tool(&self, session: &str, extra: &[(&str, &str)], name: &str, arguments: Value) -> Value {
        let params = json!({ "name": name, "arguments": arguments });
        let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
        self.rpc("/mcp", Some(session), extra, message).await.json()["result"].take()
    }

    /// Shuts the server down and waits until it has.
    pub async fn stop(&self) {
        let (stop, server) = self.server.lock().unwrap().take().unwrap();
        stop.send(()).unwrap();
        server.await.unwrap();
    }

    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

/// `{ code, message, retryable, hint }` of a failed tool call.
pub fn tool_error(result: &Value) -> Value {
    assert_eq!(result["isError"], true, "{result}");
    serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()["error"].take()
}
