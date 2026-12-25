//! HTTP server: connection handling, routing and the endpoints around the MCP transport.
pub mod body;
mod discovery;
pub mod ratelimit;
pub mod reply;
pub mod sse;
mod streamable;

use crate::app::App;
use crate::config::Network;
use crate::oauth::handlers as oauth;
use crate::upstream::BODY_TIMEOUT;
use crate::{crypto, log, modern};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use ratelimit::{Limiter, Style, client_key};
use reply::{Body, Reply};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// Longer than the idle timeout of reverse proxies, so they never reuse a closing connection.
const HEADER_TIMEOUT: Duration = Duration::from_secs(75);
/// Connections served at once; more wait in the accept queue instead of using up file descriptors.
const MAX_CONNECTIONS: usize = 16_384;
const STREAM_PING: Duration = Duration::from_secs(30);

pub struct Limits {
    authorize: Limiter,
    token: Limiter,
    revoke: Limiter,
    register: Limiter,
    sign_in: Limiter,
    /// Anonymous sessions are records in Redis. Hosted clients open many from few addresses.
    pub initialize: Limiter,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            authorize: Limiter::new(100, 15, Style::Draft6),
            token: Limiter::new(50, 15, Style::Draft6),
            revoke: Limiter::new(50, 15, Style::Draft6),
            register: Limiter::new(20, 60, Style::Draft6),
            sign_in: Limiter::new(30, 15, Style::Draft7),
            initialize: Limiter::new(3_000, 1, Style::Draft7),
        }
    }
}

/// A request whose body was read and, for JSON, parsed.
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
    pub raw: body::RawBody,
    pub json: Option<Value>,
    client: String,
}

fn network_of(testnet: bool) -> Network {
    if testnet { Network::Testnet } else { Network::Mainnet }
}

async fn ready(app: &App) -> Reply {
    match app.store.probe().await {
        Ok(pong) => {
            let reachable = app.upstream.reachable().await;
            Reply::json(200, &json!({ "status": "ok", "checks": { "redis": pong, "upstreamReachable": reachable } }))
        }
        Err(e) => {
            log::error("Readiness check failed", || json!({ "error": e.to_string() }));
            Reply::json(
                503,
                &json!({
                    "status": "not_ready",
                    "checks": { "redis": "FAILED", "upstreamReachable": false },
                    "error": "Redis is not available",
                }),
            )
        }
    }
}

fn metrics(app: &App, request: &Request) -> Reply {
    if let Some(token) = &app.config.metrics_token {
        let given = request.headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !crypto::safe_equal(given, &format!("Bearer {token}")) {
            return Reply::plain(401, "Unauthorized").with("www-authenticate", "Bearer realm=\"metrics\"");
        }
    }
    Reply::text(200, "text/plain; version=0.0.4; charset=utf-8", app.metrics.render())
}

const MARKDOWN: &str = "text/markdown; charset=utf-8";

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Mcp {
        testnet: bool,
        oauth: bool,
    },
    Info,
    Quickstart,
    Connect,
    Llms,
    Discovery,
    ServerCard {
        testnet: bool,
        oauth: bool,
    },
    AiCatalog,
    ApiCatalog,
    SkillIndex,
    Skill,
    SecurityTxt,
    Health,
    Ready,
    Metrics,
    Sse,
    Messages,
    SignIn,
    /// Index into [`oauth::RESOURCE_PATHS`].
    ResourceMetadata(usize),
}

impl Route {
    /// `path` is lower-case and has no trailing slash.
    fn find(path: &str, oauth: bool) -> Option<Self> {
        if let Some(resource) = path.strip_prefix("/.well-known/oauth-protected-resource") {
            let at = oauth::RESOURCE_PATHS.iter().position(|p| *p == resource);
            // The bare path describes the primary OAuth endpoint.
            let at = if resource.is_empty() { Some(2) } else { at };
            return at.filter(|_| oauth).map(Route::ResourceMetadata);
        }
        Some(match path {
            "/mcp" => Route::Mcp { testnet: false, oauth: false },
            "/testnet/mcp" => Route::Mcp { testnet: true, oauth: false },
            "/oauth/mcp" if oauth => Route::Mcp { testnet: false, oauth: true },
            "/oauth/testnet/mcp" if oauth => Route::Mcp { testnet: true, oauth: true },
            "" => Route::Info,
            "/quickstart" | "/quickstart.md" => Route::Quickstart,
            "/connect" | "/connect.md" => Route::Connect,
            "/llms.txt" => Route::Llms,
            "/.well-known/mcp.json" => Route::Discovery,
            "/mcp/server-card" => Route::ServerCard { testnet: false, oauth: false },
            "/testnet/mcp/server-card" => Route::ServerCard { testnet: true, oauth: false },
            "/oauth/mcp/server-card" if oauth => Route::ServerCard { testnet: false, oauth: true },
            "/oauth/testnet/mcp/server-card" if oauth => Route::ServerCard { testnet: true, oauth: true },
            "/.well-known/ai-catalog.json" => Route::AiCatalog,
            "/.well-known/api-catalog" => Route::ApiCatalog,
            discovery::SKILL_INDEX_PATH => Route::SkillIndex,
            "/.well-known/agent-skills/tronsave-mcp/skill.md" => Route::Skill,
            "/.well-known/security.txt" => Route::SecurityTxt,
            "/healthz" => Route::Health,
            "/readyz" => Route::Ready,
            "/metrics" => Route::Metrics,
            "/sse" => Route::Sse,
            "/messages" => Route::Messages,
            "/oauth/signin" if oauth => Route::SignIn,
            _ => return None,
        })
    }

    fn methods(self) -> &'static str {
        match self {
            Route::Mcp { .. } => "DELETE, GET, HEAD, POST",
            Route::Messages | Route::SignIn => "POST",
            _ => "GET, HEAD",
        }
    }
}

fn not_found(request: &Request) -> Reply {
    Reply::error_page(404, &format!("Cannot {} {}", request.method, request.path))
}

async fn route(app: &Arc<App>, request: &mut Request) -> Reply {
    let lower = request.path.to_ascii_lowercase();
    let path = lower.strip_suffix('/').unwrap_or(&lower);
    let base = app.config.public_base_url.as_deref();
    let route = Route::find(path, base.is_some());
    let read = matches!(request.method, Method::GET | Method::HEAD);

    // The OAuth handlers answer methods and sub-paths that no route below would match.
    let has_reader = matches!(route, Some(Route::ResourceMetadata(_))) && read;
    if let (Some(base), false) = (base, has_reader)
        && let Some(reply) = oauth_endpoint(app, request, path, base).await
    {
        return reply;
    }
    let Some(route) = route else { return not_found(request) };
    if request.method == Method::OPTIONS {
        let methods = route.methods();
        return Reply::raw(200, "text/plain", methods).with("allow", methods).with("x-content-type-options", "nosniff");
    }
    if !route.methods().split(", ").any(|m| m == request.method.as_str()) {
        return not_found(request);
    }
    if matches!(route, Route::Mcp { .. } | Route::Sse | Route::Messages)
        && let Some(origin) = crate::auth::header(&request.headers, "origin")
        && !modern::origin_allowed(&origin, base.is_some())
    {
        return modern::forbidden_origin(&request.json.as_ref().map(modern::id_of).unwrap_or_default());
    }
    match route {
        Route::Mcp { testnet, oauth } => match request.method {
            Method::POST => streamable::post(app, request, network_of(testnet), oauth).await,
            Method::DELETE => streamable::delete(app, request).await,
            _ => streamable::no_stream(),
        },
        Route::Info => discovery::info(app),
        Route::Quickstart => Reply::text(200, MARKDOWN, include_str!("../../MCP_SERVER_QUICKSTART.md")),
        Route::Connect => Reply::text(200, MARKDOWN, include_str!("../../docs/CONNECT.md")),
        Route::Llms => Reply::text(200, "text/plain; charset=utf-8", discovery::llms_txt(app)),
        Route::Discovery => discovery::mcp_json(app),
        Route::ServerCard { testnet, oauth } => discovery::server_card(app, testnet, oauth),
        Route::AiCatalog => discovery::ai_catalog(app),
        Route::ApiCatalog => discovery::api_catalog(app),
        Route::SkillIndex => discovery::skill_index(app),
        Route::Skill => discovery::skill(),
        Route::SecurityTxt => discovery::security_txt(),
        Route::Health => Reply::json(200, &json!({ "status": "ok" })),
        Route::Ready => ready(app).await,
        Route::Metrics => metrics(app, request),
        Route::Sse => sse::open(app, &request.client),
        Route::Messages => sse::message(app, request).await,
        Route::SignIn => sign_in(app, request).await,
        Route::ResourceMetadata(at) => {
            Reply::json(200, &oauth::resource_metadata(base.unwrap_or_default(), oauth::RESOURCE_PATHS[at]))
        }
    }
}

async fn sign_in(app: &App, request: &Request) -> Reply {
    let verdict = app.limits.sign_in.hit(request.client.clone());
    if !verdict.allowed {
        return verdict.apply(Reply::html(429, "Too many requests, please try again later."));
    }
    let reply = match request.raw.form(&request.headers, 16 * 1024) {
        Err(reply) => reply,
        Ok(form) => app.oauth_sign_in(form.as_ref().or(request.json.as_ref())).await.unwrap_or_else(Reply::from),
    };
    verdict.apply(reply)
}

/// Any browser app may call these endpoints.
fn cors_preflight(request: &Request) -> Reply {
    let reply = Reply::raw(204, "", "")
        .with("access-control-allow-origin", "*")
        .with("access-control-allow-methods", "GET,HEAD,PUT,PATCH,POST,DELETE")
        .with("vary", "Access-Control-Request-Headers");
    match request.headers.get("access-control-request-headers").and_then(|v| v.to_str().ok()) {
        Some(wanted) => reply.with("access-control-allow-headers", wanted),
        None => reply,
    }
}

/// Endpoints of the authorization server. They own every path below their prefix: checks run for
/// sub-paths too, which are then not found.
async fn oauth_endpoint(app: &App, request: &Request, path: &str, base: &str) -> Option<Reply> {
    const METADATA: [&str; 2] =
        ["/.well-known/oauth-protected-resource/oauth/mcp", "/.well-known/oauth-authorization-server"];
    let under = |prefix: &str| path.strip_prefix(prefix).filter(|rest| rest.is_empty() || rest.starts_with('/'));
    let method = request.method.as_str();

    if let Some(at) = METADATA.iter().position(|prefix| under(prefix).is_some()) {
        let reply = match method {
            "OPTIONS" => return Some(cors_preflight(request)),
            "GET" if path == METADATA[1] => Reply::json(200, &oauth::server_metadata(base)),
            "GET" => not_found(request),
            _ => oauth::method_not_allowed(method, "GET, OPTIONS"),
        };
        debug_assert!(at < METADATA.len());
        return Some(reply.with("access-control-allow-origin", "*"));
    }

    if let Some(rest) = under("/authorize") {
        if !matches!(method, "GET" | "POST") {
            return Some(oauth::method_not_allowed(method, "GET, POST"));
        }
        let form = match request.raw.form(&request.headers, body::LIMIT) {
            Ok(form) => form,
            Err(reply) => return Some(reply),
        };
        let verdict = app.limits.authorize.hit(request.client.clone());
        let reply = if !verdict.allowed {
            Reply::json(429, &oauth::too_many_requests("authorization"))
        } else if !rest.is_empty() {
            not_found(request)
        } else if method == "GET" {
            let query = body::parse_form(request.query.as_deref().unwrap_or_default());
            app.oauth_authorize(Some(&query)).await
        } else {
            app.oauth_authorize(form.as_ref().or(request.json.as_ref())).await
        };
        return Some(verdict.apply(reply));
    }

    let (prefix, limiter, what) = [
        ("/token", &app.limits.token, "token"),
        ("/revoke", &app.limits.revoke, "token revocation"),
        ("/register", &app.limits.register, "client registration"),
    ]
    .into_iter()
    .find(|(prefix, ..)| under(prefix).is_some())?;
    if method == "OPTIONS" {
        return Some(cors_preflight(request));
    }
    if method != "POST" {
        let reply = oauth::method_not_allowed(method, "POST");
        return Some(reply.with("access-control-allow-origin", "*"));
    }
    let exact = path == prefix;
    let form = if prefix == "/register" { Ok(None) } else { request.raw.form(&request.headers, body::LIMIT) };
    let form = match form {
        Ok(form) => form,
        Err(reply) => return Some(reply.with("access-control-allow-origin", "*")),
    };
    let body = form.as_ref().or(request.json.as_ref());
    let verdict = limiter.hit(request.client.clone());
    let reply = if !verdict.allowed {
        Reply::json(429, &oauth::too_many_requests(what))
    } else if prefix == "/register" {
        if exact { app.oauth_register(body).await } else { not_found(request) }
    } else {
        app.oauth_client_request(prefix == "/token", exact, body).await.unwrap_or_else(|| not_found(request))
    };
    Some(verdict.apply(reply).with("access-control-allow-origin", "*"))
}

/// Answers one HTTP request.
async fn answer(app: Arc<App>, peer: IpAddr, request: hyper::Request<Incoming>) -> Response<Body> {
    let (head, incoming) = request.into_parts();
    let raw = body::read(&head.headers, incoming).await;
    let (method, headers) = (head.method.clone(), head.headers.clone());
    let reply = match raw {
        None => Reply::error_page(400, "Bad Request").with("connection", "close"),
        Some(raw) => match raw.json(&head.headers) {
            Err(reply) => modern::unreadable(head.uri.path(), &head.headers).unwrap_or(reply),
            Ok(json) => {
                // Proxies may add a line of their own; all lines together are one list.
                let lines = head.headers.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok());
                let forwarded = lines.collect::<Vec<_>>().join(",");
                let mut request = Request {
                    method: head.method,
                    path: head.uri.path().to_owned(),
                    query: head.uri.query().map(str::to_owned),
                    headers: head.headers,
                    raw,
                    json,
                    client: client_key(peer, Some(&forwarded), app.config.trust_proxy),
                };
                // Detached: a client that disconnects must not cancel a write already on its way
                // to TronSave.
                let running = app.running.clone();
                let task = running.spawn(async move { route(&app, &mut request).await });
                task.await.unwrap_or_else(|_| Reply::error_page(500, "Internal Server Error"))
            }
        },
    };
    reply.finish(&method, &headers)
}

/// Serves until `stop` resolves, then lets requests in flight finish.
pub async fn serve(app: Arc<App>, listener: TcpListener, stop: impl Future<Output = ()>) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT);
    let graceful = GracefulShutdown::new();
    let janitor = {
        let app = app.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(STREAM_PING);
            loop {
                tick.tick().await;
                app.streams.ping();
                app.streams.close_older_than(Duration::from_secs(app.config.session_ttl));
            }
        })
    };
    let mut stop = std::pin::pin!(stop);
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let slot = tokio::select! {
            () = &mut stop => break,
            slot = slots.clone().acquire_owned() => slot,
        };
        let (socket, peer) = tokio::select! {
            () = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(connection) => connection,
                Err(e) => {
                    // Usually "too many open files": give connections time to close.
                    log::error("Accept failed", || json!({ "error": e.to_string() }));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let _ = socket.set_nodelay(true);
        let app = app.clone();
        let service = service_fn(move |request| {
            let app = app.clone();
            async move { Ok::<_, Infallible>(answer(app, peer.ip(), request).await) }
        });
        let connection = graceful.watch(http.serve_connection(TokioIo::new(socket), service));
        tokio::spawn(async move {
            // Errors here are clients that went away.
            let _ = connection.await;
            drop(slot);
        });
    }
    drop(listener);
    janitor.abort();
    app.streams.close_all();
    let drained = async {
        // Connections first: one that is still open may start more work.
        graceful.shutdown().await;
        app.running.close();
        app.running.wait().await;
    };
    // As long as a call to TronSave may take, so that no order is cut off.
    let call = Duration::from_millis(app.config.graphql_timeout_ms.max(app.config.rest_timeout_ms)) + BODY_TIMEOUT;
    if tokio::time::timeout(call + Duration::from_secs(2), drained).await.is_err() {
        log::warn("Shutdown cut off running requests", || json!({}));
    }
}
