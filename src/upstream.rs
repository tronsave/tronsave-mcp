//! Calls to the TronSave GraphQL and REST APIs: pooled HTTPS, retries for reads, circuit breaker.
use crate::config::{Config, Network};
use crate::error::{AppError, Error, Result};
use crate::{js, log};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, body::Incoming};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use serde_json::{Value, json};
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_ERROR_BODY_CHARS: usize = 300;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
pub const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const BACKOFF_MS: u64 = 150;
const PROBE_REUSE: Duration = Duration::from_secs(5);

fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Closed,
    OpenUntil(Instant),
    /// One trial request is allowed; `true` once it has started.
    HalfOpen(bool),
}

#[derive(Clone, Copy, Default)]
struct Bucket {
    second: u64,
    calls: u32,
    failures: u32,
}

/// Opens after more than half of at least 5 calls in 10 seconds failed to reach the server, then
/// lets one trial through after 30 seconds. HTTP error statuses are answers, not failures.
struct Breaker {
    client: &'static str,
    started: Instant,
    inner: Mutex<(State, [Bucket; 10])>,
}

impl Breaker {
    const RESET: Duration = Duration::from_secs(30);
    const MIN_CALLS: u32 = 5;

    fn new(client: &'static str) -> Self {
        Breaker { client, started: Instant::now(), inner: Mutex::new((State::Closed, [Bucket::default(); 10])) }
    }

    fn bucket(buckets: &mut [Bucket; 10], second: u64) -> &mut Bucket {
        let bucket = &mut buckets[(second % 10) as usize];
        if bucket.second != second {
            *bucket = Bucket { second, ..Bucket::default() };
        }
        bucket
    }

    /// Admits a call, or refuses it while the circuit is open.
    fn admit(&self, now: Instant) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (state, buckets) = &mut *inner;
        if let State::OpenUntil(at) = *state
            && now >= at
        {
            *state = State::HalfOpen(false);
            log::info("HTTP circuit breaker half-open", || json!({ "client": self.client }));
        }
        match state {
            State::Closed => {}
            State::HalfOpen(started @ false) => *started = true,
            _ => return false,
        }
        Self::bucket(buckets, now.duration_since(self.started).as_secs()).calls += 1;
        true
    }

    fn record(&self, now: Instant, reached: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (state, buckets) = &mut *inner;
        let second = now.duration_since(self.started).as_secs();
        if reached {
            if matches!(state, State::HalfOpen(_)) {
                *state = State::Closed;
                log::info("HTTP circuit breaker closed", || json!({ "client": self.client }));
            }
            return;
        }
        Self::bucket(buckets, second).failures += 1;
        let recent = buckets.iter().filter(|b| b.second + 10 > second);
        let (calls, failures) = recent.fold((0, 0), |(c, f), b| (c + b.calls, f + b.failures));
        let trip = match state {
            State::HalfOpen(_) => true,
            State::Closed => calls >= Self::MIN_CALLS && failures * 2 > calls,
            State::OpenUntil(_) => false,
        };
        if trip {
            *state = State::OpenUntil(now + Self::RESET);
            log::warn("HTTP circuit breaker opened", || json!({ "client": self.client }));
        }
    }

    fn cancel(&self) {
        let state = &mut self.inner.lock().unwrap_or_else(|e| e.into_inner()).0;
        if let State::HalfOpen(started) = state {
            *started = false;
        }
    }

    fn state(&self) -> &'static str {
        match self.inner.lock().unwrap_or_else(|e| e.into_inner()).0 {
            State::Closed => "closed",
            State::OpenUntil(at) if Instant::now() < at => "open",
            _ => "half-open",
        }
    }
}

/// An admitted call. One that is cancelled says nothing about TronSave, but if it was the trial of a
/// half-open circuit, the next call must be allowed to try instead.
struct Trial<'a> {
    breaker: &'a Breaker,
    done: bool,
}

impl Trial<'_> {
    fn finish(mut self, reached: bool) {
        self.done = true;
        self.breaker.record(Instant::now(), reached);
    }
}

impl Drop for Trial<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.breaker.cancel();
        }
    }
}

struct Target {
    name: &'static str,
    /// Errors that are not about credentials.
    error_code: &'static str,
    timeout: Duration,
    breaker: Breaker,
}

struct Endpoints {
    graphql: Target,
    rest: Target,
}

/// Why no HTTP response was obtained.
enum Failure {
    Timeout,
    Unreachable,
}

pub type Headers = Vec<(&'static str, String)>;

pub struct RestCall {
    pub method: Method,
    /// Path and query.
    pub path: String,
    pub headers: Headers,
    pub body: Option<String>,
    /// Repeating the call is harmless, so transient failures are retried.
    pub idempotent: bool,
}

pub struct Upstream {
    http: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    mainnet: Endpoints,
    testnet: Endpoints,
    retries: u32,
    probe_timeout: Duration,
    last_probe: tokio::sync::Mutex<Option<(Instant, bool)>>,
    origin_override: Option<String>,
}

/// Header text uses one char per byte (latin-1), like the header strings received from clients.
fn header_value(text: &str) -> Option<HeaderValue> {
    let bytes: Option<Vec<u8>> = js::trim(text).chars().map(|c| u8::try_from(c as u32).ok()).collect();
    HeaderValue::from_bytes(&bytes?).ok()
}

/// Constant headers TronSave has always received from this server.
fn base_headers() -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(16);
    for (name, value) in [
        ("accept", "*/*"),
        ("accept-language", "*"),
        ("sec-fetch-mode", "cors"),
        ("user-agent", "node"),
        ("accept-encoding", "br, gzip, deflate"),
    ] {
        headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
    }
    headers
}

async fn read_body(response: Response<Incoming>) -> Result<Vec<u8>> {
    let encoding =
        response.headers().get("content-encoding").and_then(|v| v.to_str().ok()).map(|v| v.trim().to_ascii_lowercase());
    let body = Limited::new(response.into_body(), MAX_BODY_BYTES);
    let read = tokio::time::timeout(BODY_TIMEOUT, body.collect()).await;
    let raw = read
        .map_err(|_| Error::Internal("Upstream body timed out".into()))?
        .map_err(|e| Error::Internal(format!("Upstream body failed: {e}")))?
        .to_bytes();
    let mut out = Vec::new();
    // One more byte than allowed tells a full body from a cut one.
    let limit = MAX_BODY_BYTES as u64 + 1;
    let decoded = match encoding.as_deref() {
        Some("gzip" | "x-gzip") => flate2::read::MultiGzDecoder::new(&raw[..]).take(limit).read_to_end(&mut out),
        Some("deflate") if raw.first().is_some_and(|b| b & 0x0f == 8) => {
            flate2::read::ZlibDecoder::new(&raw[..]).take(limit).read_to_end(&mut out)
        }
        Some("deflate") => flate2::read::DeflateDecoder::new(&raw[..]).take(limit).read_to_end(&mut out),
        Some("br") => brotli_decompressor::Decompressor::new(&raw[..], 8192).take(limit).read_to_end(&mut out),
        _ => return Ok(raw.into()),
    };
    decoded.map_err(|e| Error::Internal(format!("Upstream body is not valid {encoding:?}: {e}")))?;
    if out.len() > MAX_BODY_BYTES {
        return Err(Error::Internal("Upstream body is too large".into()));
    }
    Ok(out)
}

async fn read_json(response: Response<Incoming>) -> Result<Value> {
    let body = read_body(response).await?;
    serde_json::from_slice(&body).map_err(|e| Error::Internal(format!("Upstream sent invalid JSON: {e}")))
}

fn jitter() -> u64 {
    u64::from(u16::from_le_bytes(crate::crypto::random())) % BACKOFF_MS
}

/// Errors reported in a GraphQL response body.
fn graphql_error(errors: &[Value]) -> Error {
    let messages: Vec<_> = errors.iter().map(|e| e["message"].as_str().unwrap_or("")).collect();
    let message = messages.join("; ");
    let by_code = errors.iter().filter_map(|e| e["extensions"]["code"].as_str()).any(|code| {
        let code = code.to_ascii_uppercase();
        code.contains("UNAUTH") || code.contains("FORBIDDEN")
    });
    let text = message.to_ascii_lowercase();
    let by_text = [
        "unauthorized",
        "unauthorised",
        "unauthenticated",
        "not logged in",
        "jwt expired",
        "jwt malformed",
        "token expired",
    ]
    .iter()
    .any(|p| text.contains(p));
    if by_code || by_text {
        return AppError::new(message, 401, "UPSTREAM_UNAUTHORIZED")
            .retryable(false)
            .hint("The session credentials were rejected by TronSave. Re-run `tronsave_get_sign_message` → `tronsave_login`, then retry.")
            .into();
    }
    AppError::new(message, 400, "GRAPHQL_ERROR").retryable(false).into()
}

impl Upstream {
    pub fn new(config: &Config) -> Self {
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        tcp.set_keepalive(Some(Duration::from_secs(30)));
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::aws_lc_rs::default_provider())
            .expect("the provider supports the default TLS versions")
            .https_or_http()
            .enable_http1()
            .wrap_connector(tcp);
        let http = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(50))
            .pool_max_idle_per_host(64)
            .build(https);
        let endpoints = || Endpoints {
            graphql: Target {
                name: "GraphQLClient",
                error_code: "GRAPHQL_HTTP_ERROR",
                timeout: Duration::from_millis(config.graphql_timeout_ms),
                breaker: Breaker::new("GraphQLClient"),
            },
            rest: Target {
                name: "RestClient",
                error_code: "REST_ERROR",
                timeout: Duration::from_millis(config.rest_timeout_ms),
                breaker: Breaker::new("RestClient"),
            },
        };
        Upstream {
            http,
            mainnet: endpoints(),
            testnet: endpoints(),
            retries: config.rest_retries,
            probe_timeout: Duration::from_millis(config.readiness_timeout_ms),
            last_probe: tokio::sync::Mutex::default(),
            origin_override: config.upstream_override.clone(),
        }
    }

    pub fn breakers(&self, network: Network) -> [(&'static str, &'static str); 2] {
        let endpoints = self.endpoints(network);
        [("graphql", endpoints.graphql.breaker.state()), ("rest", endpoints.rest.breaker.state())]
    }

    fn endpoints(&self, network: Network) -> &Endpoints {
        match network {
            Network::Mainnet => &self.mainnet,
            Network::Testnet => &self.testnet,
        }
    }

    fn uri(&self, url: &str) -> Option<hyper::Uri> {
        match &self.origin_override {
            None => url.parse().ok(),
            Some(origin) => format!("{origin}/{}", url.strip_prefix("https://")?).parse().ok(),
        }
    }

    async fn attempt(
        &self,
        method: &Method,
        uri: &hyper::Uri,
        headers: &HeaderMap,
        body: &Bytes,
        timeout: Duration,
    ) -> Result<Response<Incoming>, Failure> {
        let mut request = Request::new(Full::new(body.clone()));
        *request.method_mut() = method.clone();
        *request.uri_mut() = uri.clone();
        *request.headers_mut() = headers.clone();
        match tokio::time::timeout(timeout, self.http.request(request)).await {
            Err(_) => Err(Failure::Timeout),
            Ok(Err(e)) => {
                log::debug("Upstream attempt failed", || json!({ "error": format!("{e:?}") }));
                Err(Failure::Unreachable)
            }
            Ok(Ok(response)) => Ok(response),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        target: &Target,
        method: Method,
        url: &str,
        log_path: &str,
        headers: Headers,
        body: Bytes,
        idempotent: bool,
    ) -> Result<Response<Incoming>> {
        let started = Instant::now();
        let unreachable = || -> Error {
            AppError::new(format!("{} could not reach TronSave upstream", target.name), 502, "UPSTREAM_UNREACHABLE")
                .retryable(true)
                .into()
        };
        let mut map = base_headers();
        map.insert("content-type", HeaderValue::from_static("application/json"));
        for (name, value) in &headers {
            map.insert(HeaderName::from_static(name), header_value(value).ok_or_else(unreachable)?);
        }
        let uri = self.uri(url).ok_or_else(unreachable)?;

        if !target.breaker.admit(Instant::now()) {
            return Err(AppError::new(
                "TronSave upstream is temporarily unavailable (circuit open)",
                503,
                "UPSTREAM_UNAVAILABLE",
            )
            .retryable(true)
            .hint("Wait ~30 seconds before retrying.")
            .into());
        }
        let trial = Trial { breaker: &target.breaker, done: false };
        // A write whose first attempt may have reached TronSave is never repeated.
        let retries = if idempotent { self.retries } else { 0 };
        let mut attempt = 0;
        let outcome = loop {
            let result = self.attempt(&method, &uri, &map, &body, target.timeout).await;
            let again = match &result {
                Ok(response) => retryable_status(response.status().as_u16()),
                Err(_) => true,
            };
            if !again || attempt >= retries {
                break result;
            }
            drop(result);
            tokio::time::sleep(Duration::from_millis(BACKOFF_MS * (1 << attempt.min(16)) + jitter())).await;
            attempt += 1;
        };
        trial.finish(outcome.is_ok());
        let response = outcome.map_err(|failure| match failure {
            Failure::Unreachable => unreachable(),
            Failure::Timeout => AppError::new(format!("{} request timed out", target.name), 504, "UPSTREAM_TIMEOUT")
                .retryable(true)
                .into(),
        })?;

        let status = response.status().as_u16();
        log::info("HTTP request completed", || {
            json!({
                "client": target.name,
                "path": log_path,
                "requestDurationMs": started.elapsed().as_millis() as u64,
                "status": status,
                "breakerState": target.breaker.state(),
            })
        });
        if response.status().is_success() {
            return Ok(response);
        }
        let body = read_body(response).await.unwrap_or_default();
        let body = String::from_utf8_lossy(&body);
        let body = js::head(&body, MAX_ERROR_BODY_CHARS);
        let gap = if body.is_empty() { "" } else { " " };
        // GraphQL answers 500 when it does not accept a wallet signature. Nothing was executed then.
        let unauthorized = matches!(status, 401 | 403) || body.contains("SIGNATURE_INVALID");
        let code = if unauthorized { "UPSTREAM_UNAUTHORIZED" } else { target.error_code };
        let error = AppError::new(
            format!("{} request failed: {status}{gap}{body}", target.name),
            if unauthorized && status >= 500 { 401 } else { status },
            code,
        )
        .retryable(!unauthorized && retryable_status(status));
        Err(match status {
            _ if unauthorized => error.hint(
                "Credentials were rejected upstream. Re-run `tronsave_login` (or refresh the ApiKey header) and retry.",
            ),
            429 => error.hint("Rate limited by TronSave. Wait a few seconds before retrying read-only calls."),
            _ => error,
        }
        .into())
    }

    /// Runs a GraphQL operation and returns its `data`. Mutations are never retried.
    pub async fn graphql(&self, network: Network, query: &str, variables: &Value, headers: Headers) -> Result<Value> {
        let url = network.graphql_url();
        let body = format!("{{\"query\":{},\"variables\":{}}}", js::stringify(query), js::stringify(variables));
        let idempotent = !query.trim_start().starts_with("mutation");
        let target = &self.endpoints(network).graphql;
        let response = self.send(target, Method::POST, url, url, headers, body.into(), idempotent).await?;
        let mut payload = read_json(response).await?;
        if payload.is_null() {
            return Err(Error::Internal("Upstream sent null instead of a GraphQL response".into()));
        }
        if let Some(errors) = payload["errors"].as_array().filter(|e| !e.is_empty()) {
            return Err(graphql_error(errors));
        }
        js::take(&mut payload, &["data"])
            .ok_or_else(|| AppError::new("GraphQL response missing data", 502, "GRAPHQL_NO_DATA").into())
    }

    /// Calls a REST endpoint and returns the `data` field (`None` when the field is absent).
    pub async fn rest(&self, network: Network, call: RestCall) -> Result<Option<Value>> {
        let url = format!("{}{}", network.rest_base(), call.path);
        let target = &self.endpoints(network).rest;
        let body = call.body.unwrap_or_default().into();
        let response = self.send(target, call.method, &url, &call.path, call.headers, body, call.idempotent).await?;
        match read_json(response).await? {
            Value::Null => Err(Error::Internal("Upstream answered null".into())),
            // A refused write must not look like one that went through.
            payload if !call.idempotent && payload["error"] == true => {
                let message = payload["message"].as_str().unwrap_or("TronSave refused the request").to_owned();
                Err(AppError::new(message, 400, "REST_ERROR").retryable(false).into())
            }
            mut payload => Ok(payload.get_mut("data").map(Value::take)),
        }
    }

    /// Tests only: what the stand-in of [`Config::upstream_override`] has at `url`.
    pub async fn stand_in(&self, url: &str) -> std::result::Result<(u16, Bytes), String> {
        let uri = self.uri(url).ok_or("invalid URL")?;
        let answer = self.attempt(&Method::GET, &uri, &base_headers(), &Bytes::new(), self.probe_timeout).await;
        let answer = answer.map_err(|_| "no answer")?;
        let status = answer.status().as_u16();
        read_body(answer).await.map(|body| (status, body.into())).map_err(|e| e.to_string())
    }

    /// Whether the mainnet REST API answers at all (readiness detail).
    /// The answer is reused for a few seconds, so public health checks cannot be turned into load
    /// on TronSave.
    pub async fn reachable(&self) -> bool {
        let mut last = self.last_probe.lock().await;
        if let Some((at, reachable)) = *last
            && at.elapsed() < PROBE_REUSE
        {
            return reachable;
        }
        let reachable = self.probe().await;
        *last = Some((Instant::now(), reachable));
        reachable
    }

    async fn probe(&self) -> bool {
        let Some(uri) = self.uri(Network::Mainnet.rest_base()) else { return false };
        let (headers, body) = (base_headers(), Bytes::new());
        let probe = self.attempt(&Method::HEAD, &uri, &headers, &body, self.probe_timeout);
        probe.await.is_ok_and(|response| response.status().as_u16() < 500)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaker_opens_on_failures_then_allows_one_trial() {
        let b = Breaker::new("t");
        let t = Instant::now();
        for _ in 0..4 {
            assert!(b.admit(t));
            b.record(t, false);
        }
        assert_eq!(b.state(), "closed");
        assert!(b.admit(t));
        b.record(t, false);
        assert_eq!(b.state(), "open");
        assert!(!b.admit(t + Duration::from_secs(29)));
        let later = t + Duration::from_secs(31);
        assert!(b.admit(later) && !b.admit(later));
        b.cancel();
        assert!(b.admit(later) && !b.admit(later));
        b.record(later, true);
        assert!(b.admit(later) && b.state() == "closed");
    }

    #[test]
    fn breaker_tolerates_a_failing_half() {
        let b = Breaker::new("t");
        let t = Instant::now();
        for i in 0..20 {
            assert!(b.admit(t));
            b.record(t, i % 2 == 0);
        }
        assert_eq!(b.state(), "closed");
    }

    #[test]
    fn graphql_auth_errors_are_recognised() {
        let code = |v: Value| match graphql_error(v.as_array().unwrap()) {
            Error::App(e) => e.code.to_string(),
            _ => unreachable!(),
        };
        assert_eq!(code(json!([{"message": "JWT expired"}])), "UPSTREAM_UNAUTHORIZED");
        assert_eq!(code(json!([{"message": "x", "extensions": {"code": "UNAUTHENTICATED"}}])), "UPSTREAM_UNAUTHORIZED");
        assert_eq!(code(json!([{"message": "bad amount"}])), "GRAPHQL_ERROR");
    }

    #[test]
    fn header_values_are_latin1() {
        assert_eq!(header_value(" é ").unwrap().as_bytes(), [0xe9]);
        assert!(header_value("€").is_none() && header_value("a\nb").is_none());
    }
}
