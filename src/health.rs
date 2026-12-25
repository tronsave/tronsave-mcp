//! Health listener for monitoring: `/health`, `/ready` and `/metrics` on a port of their own.
//! It reports internals without authentication, so it must only be reachable from the host.
use crate::app::App;
use crate::config::Network;
use crate::http::reply::Reply;
use crate::js;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

const REDIS_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Report {
    /// The server can serve sessions: false while Redis does not take writes.
    pub ready: bool,
    pub body: Value,
}

/// `ok`, `degraded` (serving, but TronSave mainnet calls fail) or `down` (sessions do not work).
pub async fn report(app: &App) -> Report {
    let started = Instant::now();
    let redis = async {
        let answered = matches!(tokio::time::timeout(REDIS_TIMEOUT, app.store.probe()).await, Ok(Ok(_)));
        (answered, started.elapsed())
    };
    let ((ready, latency), reachable) = tokio::join!(redis, app.upstream.reachable());
    let mut reasons = vec![];
    if !ready {
        reasons.push("redis_unreachable".to_owned());
    }
    if !reachable {
        reasons.push("upstream_unreachable".to_owned());
    }
    if app.config.production && app.store.kind() == "memory" {
        reasons.push("sessions_only_in_memory".to_owned());
    }
    let mut breakers = json!({});
    for network in Network::ALL {
        for (client, state) in app.upstream.breakers(network) {
            breakers[network.as_str()][client] = json!(state);
            if network == Network::Mainnet && state == "open" {
                reasons.push(format!("breaker_open_{client}"));
            }
        }
    }
    let status = match (ready, reasons.is_empty()) {
        (false, _) => "down",
        (true, false) => "degraded",
        (true, true) => "ok",
    };
    let body = json!({
        "status": status,
        "ready": ready,
        "reasons": reasons,
        "version": env!("CARGO_PKG_VERSION"),
        "commit": option_env!("MCP_COMMIT").unwrap_or("unknown"),
        "uptime_secs": app.started.elapsed().as_secs(),
        "redis": { "ok": ready, "latency_ms": latency.as_millis() as u64, "store": app.store.kind() },
        "upstream": { "reachable": reachable, "breakers": breakers },
        "traffic": {
            "http_requests": app.metrics.http_requests.total(|_| true),
            "http_5xx": app.metrics.http_requests.total(|labels| labels.contains("status=\"5")),
            "tool_calls": app.metrics.tool_calls.total(|_| true),
            "tool_errors": app.metrics.tool_calls.total(|labels| labels.contains("outcome=\"error\"")),
            "sse_streams": app.streams.len(),
        },
    });
    Report { ready, body }
}

/// The counters of `/metrics` plus the state of the server as gauges.
fn metrics(app: &App, report: &Report) -> String {
    let mut out = app.metrics.render();
    let mut gauge = |name: &str, help: &str, values: &[(String, u64)]| {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
        values.iter().for_each(|(labels, value)| out.push_str(&format!("{name}{labels} {value}\n")));
    };
    let body = &report.body;
    let one = |value: u64| vec![(String::new(), value)];
    let flag = |value: &Value| u64::from(value == true);
    let build = format!("{{commit={},version={}}}", js::stringify(&body["commit"]), js::stringify(&body["version"]));
    gauge("tronsave_mcp_build_info", "Version that runs.", &[(build, 1)]);
    gauge("tronsave_mcp_uptime_seconds", "Seconds since start.", &one(app.started.elapsed().as_secs()));
    gauge("tronsave_mcp_redis_up", "Whether Redis answers.", &one(flag(&body["redis"]["ok"])));
    gauge("tronsave_mcp_upstream_up", "Whether TronSave answers.", &one(flag(&body["upstream"]["reachable"])));
    gauge("tronsave_mcp_sse_streams", "Open legacy SSE streams.", &one(app.streams.len() as u64));
    let breakers: Vec<_> = Network::ALL
        .into_iter()
        .flat_map(|n| app.upstream.breakers(n).map(|(client, state)| (n.as_str(), client, state)))
        .map(|(n, client, state)| (format!("{{client=\"{client}\",network=\"{n}\"}}"), u64::from(state == "open")))
        .collect();
    gauge("tronsave_mcp_breaker_open", "Whether the circuit breaker refuses calls.", &breakers);
    out
}

async fn answer(app: &App, method: &Method, path: &str) -> Reply {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return Reply::json(405, &json!({ "error": "method not allowed" }));
    }
    if !matches!(path, "/" | "/health" | "/ready" | "/metrics") {
        return Reply::json(404, &json!({ "error": "not found" }));
    }
    let report = report(app).await;
    if path == "/metrics" {
        return Reply::raw(200, "text/plain; version=0.0.4; charset=utf-8", metrics(app, &report));
    }
    Reply::raw(if report.ready { 200 } else { 503 }, "application/json", js::stringify(&report.body))
}

pub async fn serve(app: Arc<App>, listener: TcpListener) {
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let app = app.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let app = app.clone();
            async move {
                let reply = answer(&app, request.method(), request.uri().path()).await;
                let response = reply.with("cache-control", "no-store").finish(request.method(), request.headers());
                Ok::<_, Infallible>(response)
            }
        });
        tokio::spawn(async move {
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(10));
            let _ = http.serve_connection(TokioIo::new(socket), service).await;
        });
    }
}
