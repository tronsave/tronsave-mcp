//! Streamable HTTP transport. Requests are independent: session state lives in the store, so any
//! replica (or a restarted process) can serve any session.
use super::Request;
use super::reply::Reply;
use super::sse;
use crate::app::App;
use crate::auth::{AuthHeaders, header};
use crate::config::Network;
use crate::error::{Error, Result};
use crate::mcp::{self, Message, PROTOCOL_VERSIONS, classify, error_body, is_initialize, respond_all};
use crate::modern::{self, Accepted, Failure, Identity};
use crate::tools::Ctx;
use crate::{crypto, js, log};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;

const SIGN_IN: &str = "Authorization required: sign in to TronSave via OAuth.";

/// Messages one POST may carry. Every answer of a batch is held in memory until all are ready.
const MAX_BATCH: usize = 32;

/// Errors raised before the transport looks at the messages.
fn refuse(status: u16, code: i64, message: &str) -> Reply {
    Reply::text(status, "application/json; charset=utf-8", error_body(code, message, &Value::Null))
}

/// Errors of the transport itself.
fn reject(status: u16, code: i64, message: &str) -> Reply {
    Reply::raw(status, "application/json", error_body(code, message, &Value::Null))
}

/// Tells OAuth clients where to sign in (RFC 6750 and the MCP authorization spec).
fn challenge(app: &App, network: Network, oauth: bool, invalid_token: Option<&str>) -> Option<String> {
    let base = app.config.public_base_url.as_deref()?;
    let prefix = if oauth { "/oauth" } else { "" };
    let network = if network == Network::Testnet { "/testnet" } else { "" };
    let mut value = format!(
        "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource{prefix}{network}/mcp\", scope=\"tronsave\""
    );
    if let Some(description) = invalid_token {
        let description = description.replace('"', "'");
        value.push_str(&format!(", error=\"invalid_token\", error_description=\"{description}\""));
    }
    Some(value)
}

fn unauthorized(challenge: Option<String>, message: &str) -> Reply {
    let reply = refuse(401, -32001, message);
    match challenge {
        Some(value) => reply.with("www-authenticate", &value),
        None => reply,
    }
}

pub async fn post(app: &Arc<App>, request: &mut Request, network: Network, oauth: bool) -> Reply {
    let started = Instant::now();
    let reply = handle(app, request, network, oauth, started).await.unwrap_or_else(|e| {
        log::error("MCP POST request failed", || json!({ "error": e.to_string() }));
        match e {
            Error::App(e) => refuse(e.status, -32001, &e.message),
            _ => refuse(500, mcp::INTERNAL_ERROR, "Internal server error"),
        }
    });
    let status = reply.status.to_string();
    // Paths match in any case: one label per route, whatever the client typed.
    let route = request.path.trim_end_matches('/').to_ascii_lowercase();
    app.metrics.http_requests.add(&[&route, &status], 1);
    reply
}

async fn handle(
    app: &Arc<App>,
    request: &mut Request,
    network: Network,
    oauth: bool,
    started: Instant,
) -> Result<Reply> {
    let version = header(&request.headers, "mcp-protocol-version");
    if let Some(message) = request.json.take_if(|m| modern::is_modern(m, version.as_deref())) {
        return stateless(app, request, message, network, oauth, started).await;
    }
    let headers = AuthHeaders::from_http(&request.headers);
    let initializing = match &request.json {
        Some(Value::Array(batch)) => batch.iter().any(is_initialize),
        Some(message) => is_initialize(message),
        None => false,
    };
    // Both lookups share one round trip.
    let session = async {
        match &headers.session_id {
            Some(id) if !initializing => app.use_connection(id).await,
            _ => Ok(false),
        }
    };
    let (auth, session_exists) = tokio::join!(app.detect(&headers, network), session);
    let auth = auth?;
    if let Some((_, message)) = auth.rejected.as_ref().filter(|_| auth.is_invalid_token()) {
        return Ok(unauthorized(challenge(app, network, oauth, Some(message)), message));
    }
    if oauth && !auth.oauth {
        return Ok(unauthorized(challenge(app, network, oauth, None), SIGN_IN));
    }
    if !initializing {
        if headers.session_id.is_none() {
            let message = "Bad Request: Mcp-Session-Id header is required. Send `initialize` first.";
            return Ok(refuse(400, -32000, message));
        }
        if !session_exists? {
            // Clients re-initialize on 404.
            let message =
                "Session not found or expired. Re-send `initialize` (and `tronsave_login` if you were logged in).";
            return Ok(refuse(404, -32001, message));
        }
    }

    let accept = header(&request.headers, "accept").unwrap_or_default();
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        let message = "Not Acceptable: Client must accept both application/json and text/event-stream";
        return Ok(reject(406, -32000, message));
    }
    // Compared exactly: browsers send types that only contain it to any site without asking first.
    let media = header(&request.headers, "content-type").unwrap_or_default();
    if !media.split(';').next().is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json")) {
        return Ok(reject(415, -32000, "Unsupported Media Type: Content-Type must be application/json"));
    }
    let body = request.json.take().or_else(|| serde_json::from_slice(request.raw.bytes()).ok());
    let messages = match body {
        None => return Ok(reject(400, mcp::PARSE_ERROR, "Parse error: Invalid JSON")),
        Some(Value::Array(batch)) => batch,
        Some(message) => vec![message],
    };
    if messages.len() > MAX_BATCH {
        let message = format!("Invalid Request: a batch may hold at most {MAX_BATCH} messages");
        return Ok(reject(400, mcp::INVALID_REQUEST, &message));
    }
    let Some(kinds) = messages.iter().map(classify).collect::<Option<Vec<_>>>() else {
        return Ok(reject(400, mcp::PARSE_ERROR, "Parse error: Invalid JSON-RPC message"));
    };
    let session_id = if initializing {
        if messages.len() > 1 {
            let message = "Invalid Request: Only one initialization request is allowed";
            return Ok(reject(400, mcp::INVALID_REQUEST, message));
        }
        let verdict = app.limits.initialize.hit(request.client.clone());
        if !verdict.allowed {
            return Ok(verdict.apply(reject(429, -32000, "Too many new sessions, please try again later.")));
        }
        let id = crypto::uuid_v4();
        if let Err(e) = app.register_connection(&id).await {
            log::error("MCP session could not be stored", || json!({ "error": e.to_string() }));
            return Ok(reject(400, mcp::PARSE_ERROR, "Parse error"));
        }
        id
    } else {
        if let Some(version) = header(&request.headers, "mcp-protocol-version")
            && !PROTOCOL_VERSIONS.contains(&version.as_str())
        {
            let supported = PROTOCOL_VERSIONS.join(", ");
            let message =
                format!("Bad Request: Unsupported protocol version: {version} (supported versions: {supported})");
            return Ok(reject(400, -32000, &message));
        }
        headers.session_id.clone().unwrap_or_default()
    };

    let requests: Vec<Value> =
        messages.into_iter().zip(kinds).filter(|(_, kind)| *kind == Message::Request).map(|(m, _)| m).collect();
    if requests.is_empty() {
        return Ok(Reply::raw(202, "text/plain; charset=UTF-8", ""));
    }
    let caller = auth.log_identity();
    let ctx = Arc::new(Ctx {
        app: app.clone(),
        auth,
        network,
        session_id: headers.session_id,
        challenge: challenge(app, network, oauth, None),
        trace_parent: None,
    });
    let answer = respond_all(ctx, requests).await;
    log::info("MCP POST handled", || {
        json!({
            "path": request.path,
            "caller": caller,
            "network": network.as_str(),
            "initialize": initializing,
            "durationMs": started.elapsed().as_millis() as u64,
        })
    });
    Ok(Reply::raw(200, "application/json", answer).with("mcp-session-id", &session_id))
}

/// Serves the versions without sessions. `Mcp-Session-Id` and `Last-Event-ID` mean nothing to them.
async fn stateless(
    app: &Arc<App>,
    request: &Request,
    mut message: Value,
    network: Network,
    oauth: bool,
    started: Instant,
) -> Result<Reply> {
    let id = modern::id_of(&message);
    let accepts = header(&request.headers, "accept").unwrap_or_default();
    let accepts = |media: &str| accepts.contains(media) || accepts.contains("*/*");
    if !accepts("application/json") || !accepts("text/event-stream") {
        let message = "Not Acceptable: Client must accept both application/json and text/event-stream";
        return Ok(Failure::new(406, mcp::INVALID_REQUEST, message).reply(&id));
    }
    let accepted = match modern::accept(&message, Some(&request.headers)) {
        Ok(accepted) => accepted,
        Err(failure) => return Ok(failure.reply(&id)),
    };
    let method = js::head(message["method"].as_str().unwrap_or_default(), 60).to_owned();
    let client = modern::client_label(&message);
    let headers = AuthHeaders::from_http(&request.headers);
    let identity = match modern::identify(app, headers, network, &mut message).await {
        Err(e) => {
            log::error("MCP POST request failed", || json!({ "error": e.to_string() }));
            return Ok(Failure::new(500, mcp::INTERNAL_ERROR, "Internal server error").reply(&id));
        }
        Ok(Identity { auth, .. }) if auth.is_invalid_token() || (oauth && !auth.oauth) => {
            let reason = auth.is_invalid_token().then_some(auth.rejected).flatten().map(|(_, reason)| reason);
            let text = reason.as_deref().unwrap_or(SIGN_IN);
            let reply = Failure::new(401, -32001, text).reply(&id);
            return Ok(match challenge(app, network, oauth, reason.as_deref()) {
                Some(value) => reply.with("www-authenticate", &value),
                None => reply,
            });
        }
        Ok(identity) => identity,
    };
    let reply = match accepted {
        Accepted::Notification => Reply::raw(202, "", ""),
        Accepted::Listen => match modern::subscription(app, &message) {
            Ok((opened, closed)) => sse::listen(app, &request.client, &opened, &closed),
            Err(failure) => failure.reply(&id),
        },
        Accepted::Request => {
            let challenge = challenge(app, network, oauth, None);
            let (status, body) = modern::respond(app, identity, network, challenge, message).await;
            Reply::raw(status, "application/json", body)
        }
    };
    log::info("MCP POST handled", || {
        json!({
            "path": request.path,
            "method": method,
            "client": client,
            "network": network.as_str(),
            "protocol": modern::VERSION,
            "status": reply.status,
            "durationMs": started.elapsed().as_millis() as u64,
        })
    });
    Ok(reply)
}

pub fn no_stream() -> Reply {
    let message = "Method Not Allowed: this server does not open a standalone SSE stream; use POST (Streamable HTTP).";
    Reply::html(405, message).with("allow", "POST, DELETE")
}

pub async fn delete(app: &App, request: &Request) -> Reply {
    let Some(id) = header(&request.headers, "mcp-session-id") else {
        return Reply::html(400, "Missing mcp-session-id");
    };
    let outcome = async {
        if !app.connection_exists(&id).await? {
            return Ok(Reply::html(404, "Unknown MCP session"));
        }
        app.end_connection(&id).await?;
        Ok::<_, Error>(Reply::json(200, &json!({ "status": "closed", "sessionId": id })))
    };
    outcome.await.unwrap_or_else(|e| {
        log::error("MCP DELETE failed", || json!({ "error": e.to_string() }));
        Reply::html(503, "Session store unavailable")
    })
}
