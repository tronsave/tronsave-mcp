//! MCP 2026-07-28 and later: every request stands on its own. It names its protocol version and
//! client in `_meta`, there is no `initialize` and no session. Earlier versions are in [`crate::mcp`];
//! both are served on the same endpoints.
//!
//! A login cannot hang on a connection here. `tronsave_login` returns a random `sessionId`, and
//! later calls pass it back as an argument.
use crate::app::App;
use crate::auth::{Auth, AuthHeaders, Kind, header};
use crate::config::{Config, Network};
use crate::error::{AppError, Error, ToolErrorPayload};
use crate::http::reply::Reply;
use crate::mcp::{self, Message, RpcError, classify};
use crate::skill::SKILL;
use crate::tools::{Ctx, ToolResult, failure};
use crate::{crypto, js};
use base64::Engine;
use hyper::HeaderMap;
use serde_json::{Value, json};
use std::sync::Arc;

pub const VERSION: &str = "2026-07-28";
/// What `server/discover` offers. Older versions start with `initialize` instead.
pub const VERSIONS: [&str; 1] = [VERSION];

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

/// How long clients may reuse lists, which only change when a new version is deployed.
const LIST_TTL_MS: u64 = 300_000;

/// The argument that carries a login from call to call.
const SESSION_ARGUMENT: &str = "sessionId";
const CONNECTION_LINE: &str =
    "- Login is bound to this MCP connection automatically; never put session ids in tool arguments.";
const HANDLE_LINE: &str = "- tronsave_login returns a sessionId: pass it as the sessionId argument of every later call that needs the login. It is a secret and expires at expiresAt. Leave it out when the client itself sends credentials.";

/// Tools that use a login when there is one, besides those that require it.
const OPTIONAL_LOGIN: [&str; 5] = [
    "tronsave_get_session_status",
    "tronsave_logout",
    "tronsave_create_order",
    "tronsave_list_orders",
    "tronsave_estimate_buy_resource",
];

pub struct Failure {
    pub status: u16,
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Failure {
    pub fn new(status: u16, code: i64, message: impl Into<String>) -> Self {
        Failure { status, code, message: message.into(), data: None }
    }

    fn params(message: impl Into<String>) -> Self {
        Self::new(200, mcp::INVALID_PARAMS, message)
    }

    pub fn body(&self, id: &Value) -> String {
        let error = js::object([
            ("code", Some(json!(self.code))),
            ("message", Some(json!(self.message))),
            ("data", self.data.clone()),
        ]);
        // These versions leave the id out when it is not known, instead of sending null.
        let id = Some(id.clone()).filter(|id| !id.is_null());
        js::stringify(&js::object([("jsonrpc", Some(json!("2.0"))), ("id", id), ("error", Some(error))]))
    }

    pub fn reply(&self, id: &Value) -> Reply {
        Reply::raw(self.status, "application/json", self.body(id))
    }
}

/// Every fault that the shared code finds in a request is a fault in its parameters.
impl From<RpcError> for Failure {
    fn from(e: RpcError) -> Self {
        let prefix = format!("MCP error {}: ", mcp::INVALID_PARAMS);
        Self::params(e.message.strip_prefix(&prefix).unwrap_or(&e.message))
    }
}

/// Results that never change while the process runs, as JSON text.
#[derive(Default)]
pub struct Modern {
    /// `"resultType":"complete","_meta":{"io.modelcontextprotocol/serverInfo":{…}`, left open so
    /// that a result can add metadata of its own.
    head: String,
    discover: String,
    tools: String,
    resources: String,
    templates: String,
    guide: String,
    skill: String,
    prompts: String,
    skills: String,
    skill_entry: String,
}

impl Modern {
    pub fn new(config: &Config, server: &mcp::Server, tools: &[Value]) -> Self {
        let head = |identity: &Value| {
            let identity = js::stringify(identity);
            format!("\"resultType\":\"complete\",\"_meta\":{{\"io.modelcontextprotocol/serverInfo\":{identity}")
        };
        let short = head(&json!({ "name": config.server_name, "title": "TronSave", "version": config.server_version }));
        let cacheable = |head: &str, fields: Value| {
            let hints = format!("\"ttlMs\":{LIST_TTL_MS},\"cacheScope\":\"public\"");
            format!("{{{head}}},{hints},{}", &js::stringify(&fields)[1..])
        };
        let complete = |fields: Value| cacheable(&short, fields);
        let instructions = instructions();
        let markdown =
            |uri: &str, text: &str| json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }] });
        let mut resources = server.resources.clone();
        resources.push(json!({
            "uri": SKILL.uri(),
            "name": SKILL.name(),
            "title": "TronSave skill",
            "description": SKILL.description(),
            "mimeType": "text/markdown",
        }));
        Modern {
            discover: cacheable(
                &head(&server.server_info),
                json!({
                    "supportedVersions": VERSIONS,
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "prompts": {},
                        "completions": {},
                        "extensions": { "io.modelcontextprotocol/skills": {} },
                    },
                    "instructions": instructions,
                }),
            ),
            tools: complete(json!({ "tools": tools.iter().map(stateless_tool).collect::<Vec<_>>() })),
            resources: complete(json!({ "resources": resources })),
            templates: complete(json!({ "resourceTemplates": [] })),
            guide: complete(markdown(mcp::GUIDE_URI, &mcp::agent_guide(&instructions))),
            skill: complete(markdown(&SKILL.uri(), SKILL.text)),
            prompts: complete(json!({ "prompts": server.prompt_list })),
            skills: complete(json!({ "skills": [SKILL.entry()] })),
            skill_entry: complete(json!({ "skill": SKILL.entry() })),
            head: short,
        }
    }

    /// Completes the JSON text of a result that has no metadata of its own.
    fn complete(&self, result: &str) -> String {
        format!("{{{}}},{}", self.head, &result[1..])
    }

    fn tool_result(&self, mut result: ToolResult) -> String {
        let meta = result.meta.take().map(|own| format!(",{}", &own[1..own.len() - 1])).unwrap_or_default();
        let mut body = String::with_capacity(result.text.len() * 2 + 512);
        result.write(&mut body);
        format!("{{{}{meta}}},{}", self.head, &body[1..])
    }
}

/// The server instructions, with the login described as these versions work.
fn instructions() -> String {
    assert!(mcp::INSTRUCTIONS.contains(CONNECTION_LINE), "instructions.md does not describe the login as expected");
    mcp::INSTRUCTIONS.replace(CONNECTION_LINE, HANDLE_LINE)
}

/// A `tools/list` entry for clients without sessions.
fn stateless_tool(tool: &Value) -> Value {
    let mut tool = tool.clone();
    let name = tool["name"].as_str().unwrap_or_default().to_owned();
    let public = tool["_meta"]["io.tronsave/auth"] == "public";
    if let Some(tool) = tool.as_object_mut() {
        // Tasks became an extension, which this server does not need.
        tool.shift_remove("execution");
    }
    for schema in ["inputSchema", "outputSchema"] {
        // Without `$schema` the dialect is 2020-12. The catalog only uses keywords that mean the same.
        tool[schema].as_object_mut().map(|s| s.shift_remove("$schema"));
    }
    if !public || OPTIONAL_LOGIN.contains(&&*name) {
        tool["inputSchema"]["properties"][SESSION_ARGUMENT] = json!({
            "type": "string",
            "description": "`sessionId` returned by `tronsave_login`. Omit it when the client sends credentials itself.",
        });
    }
    if name == "tronsave_login" {
        tool["description"] = json!(
            "Log in to TronSave. Provide EXACTLY ONE of: `signature` = `<signature>_<timestamp>` produced by the user's wallet over the `message` from `tronsave_get_sign_message` (unlocks wallet tools; also loads the wallet's internal API key if it has one), or `apiKey` = raw TronSave internal API key (unlocks internal-account tools and `paymentMethod=internal`). Returns `{ sessionId, authMode, walletAddress?, hasInternalApiKey, expiresAt, unlocked }`: pass `sessionId` as the `sessionId` argument of every later call that needs the login, until `expiresAt`. It is a secret; do not show it. After a wallet login, check that `walletAddress` is the user's wallet, or pass it to have it checked. Signed timestamps older than the server limit (default 24h) are rejected with `SIGNATURE_EXPIRED`. Never ask the user for private keys or seed phrases."
        );
        tool["outputSchema"]["properties"][SESSION_ARGUMENT]["description"] =
            json!("Handle of this login. Pass it as the `sessionId` argument of later calls.");
    }
    if name == "tronsave_logout" {
        tool["description"] = json!(
            "End the TronSave login named by `sessionId`. Returns `{ loggedOut: true }`; idempotent. Credentials that the client sends itself are not affected."
        );
    }
    tool
}

/// Whether a message follows these versions. Everything else gets the behaviour of the older ones.
pub fn is_modern(message: &Value, version_header: Option<&str>) -> bool {
    version_header == Some(VERSION)
        || message["params"]["_meta"].get(META_VERSION).is_some()
        || matches!(message["method"].as_str(), Some("server/discover" | "subscriptions/listen"))
}

/// Longest request id. Streams keep a copy of theirs for as long as they are open.
const MAX_ID_BYTES: usize = 256;

/// The id of a request, for errors about it.
pub fn id_of(message: &Value) -> Value {
    let valid = |id: &&Value| id.as_str().map_or(id.is_i64() || id.is_u64(), |text| text.len() <= MAX_ID_BYTES);
    message.get("id").filter(valid).cloned().unwrap_or_default()
}

fn check_metadata(message: &Value) -> Result<(), Failure> {
    let meta = &message["params"]["_meta"];
    let malformed =
        |key: &str| Failure::new(400, mcp::INVALID_PARAMS, format!("Invalid params: _meta must have {key}"));
    if !meta[META_VERSION].is_string() {
        return Err(malformed(META_VERSION));
    }
    if !meta[META_CAPABILITIES].is_object() {
        return Err(malformed(META_CAPABILITIES));
    }
    if meta.get(META_CLIENT).is_some_and(|client| !client["name"].is_string() || !client["version"].is_string()) {
        return Err(malformed(&format!("name and version in {META_CLIENT}")));
    }
    Ok(())
}

fn check_version(message: &Value) -> Result<(), Failure> {
    let requested = &message["params"]["_meta"][META_VERSION];
    if VERSIONS.iter().any(|v| requested == v) {
        return Ok(());
    }
    let mut failure = Failure::new(400, UNSUPPORTED_VERSION, "Unsupported protocol version");
    failure.data = Some(json!({ "supported": VERSIONS, "requested": requested }));
    Err(failure)
}

/// A header value that may be Base64 because it is not plain ASCII.
fn decoded(value: &str) -> Option<String> {
    match value.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) {
        Some(encoded) => String::from_utf8(base64::engine::general_purpose::STANDARD.decode(encoded).ok()?).ok(),
        None => value.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~')).then(|| value.to_owned()),
    }
}

/// Proxies route on the headers and this server on the body, so both must say the same.
fn check_headers(message: &Value, headers: &HeaderMap) -> Result<(), Failure> {
    let method = message["method"].as_str().unwrap_or_default();
    let version = message["params"]["_meta"][META_VERSION].as_str();
    let name = match method {
        "tools/call" | "prompts/get" => message["params"]["name"].as_str(),
        "resources/read" => message["params"]["uri"].as_str(),
        _ => None,
    };
    let expected =
        [("MCP-Protocol-Version", version, false), ("Mcp-Method", Some(method), false), ("Mcp-Name", name, true)];
    for (header_name, body, encodable) in expected {
        let Some(body) = body else { continue };
        let given = header(headers, header_name);
        let given = if encodable { given.and_then(|v| decoded(&v)) } else { given };
        let problem = match given {
            Some(given) if given == body => continue,
            Some(_) => "does not match the body",
            None => "is missing or malformed",
        };
        let message = format!("Header mismatch: {header_name} header {problem}");
        return Err(Failure::new(400, HEADER_MISMATCH, message));
    }
    Ok(())
}

/// What a client sent, once it is known to be well-formed.
pub enum Accepted {
    /// Nothing to answer.
    Notification,
    Request,
    /// `subscriptions/listen`: the answer is a stream.
    Listen,
}

/// Checks a message. There are no headers on stdio.
pub fn accept(message: &Value, headers: Option<&HeaderMap>) -> Result<Accepted, Failure> {
    match classify(message) {
        Some(Message::Request) => {}
        Some(Message::Other) if message.get("method").is_some() => return Ok(Accepted::Notification),
        _ => return Err(Failure::new(400, mcp::INVALID_REQUEST, "Invalid Request: expected one request")),
    }
    if id_of(message).is_null() {
        return Err(Failure::new(
            400,
            mcp::INVALID_REQUEST,
            "Invalid Request: id must be a short string or an integer",
        ));
    }
    check_metadata(message)?;
    if let Some(headers) = headers {
        check_headers(message, headers)?;
    }
    check_version(message)?;
    // Ignoring it would run the call with other credentials than the caller meant.
    let handle = &message["params"]["arguments"][SESSION_ARGUMENT];
    if message["method"] == "tools/call" && !handle.is_null() && !handle.is_string() {
        return Err(Failure::params(format!("Invalid params: {SESSION_ARGUMENT} must be a string")));
    }
    Ok(if message["method"] == "subscriptions/listen" { Accepted::Listen } else { Accepted::Request })
}

/// The first message and the last one of a `subscriptions/listen` stream. No list or resource of
/// this server changes while it runs, so there is nothing in between: a new version is announced
/// by the end of the stream.
pub fn subscription(app: &App, request: &Value) -> Result<(String, String), Failure> {
    let Some(filter) = request["params"]["notifications"].as_object() else {
        return Err(Failure::params("Invalid params: notifications must be an object"));
    };
    let valid = |(name, wanted): (&String, &Value)| match name.as_str() {
        "toolsListChanged" | "promptsListChanged" | "resourcesListChanged" => wanted.is_boolean(),
        "resourceSubscriptions" => wanted.as_array().is_some_and(|uris| uris.iter().all(Value::is_string)),
        _ => true,
    };
    if let Some((name, _)) = filter.iter().find(|field| !valid(*field)) {
        return Err(Failure::params(format!("Invalid params: notifications.{name} has the wrong type")));
    }
    let id = &request["id"];
    let opened = json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": { "_meta": { META_SUBSCRIPTION: id }, "notifications": {} },
    });
    let id = js::stringify(id);
    let closed = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{{},\"{META_SUBSCRIPTION}\":{id}}}}}}}",
        app.server.modern.head
    );
    Ok((js::stringify(&opened), closed))
}

/// A W3C trace context, which is passed on to TronSave.
fn trace_parent(message: &Value) -> Option<String> {
    let value = message["params"]["_meta"]["traceparent"].as_str()?;
    let parts: Vec<_> = value.split('-').collect();
    let hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let lengths: Vec<_> = parts.iter().map(|p| p.len()).collect();
    (lengths == [2, 32, 16, 2] && parts.iter().all(|p| hex(p))).then(|| value.to_owned())
}

/// Client name and version, for logs.
pub fn client_label(message: &Value) -> Option<String> {
    let client = &message["params"]["_meta"][META_CLIENT];
    let label = format!("{}/{}", client["name"].as_str()?, client["version"].as_str().unwrap_or("?"));
    Some(js::head(&label, 80).to_owned())
}

/// Removes the login handle from the arguments of a tool call.
fn take_handle(message: &mut Value) -> Option<String> {
    if message["method"] != "tools/call" {
        return None;
    }
    let arguments = message.get_mut("params")?.get_mut("arguments")?.as_object_mut()?;
    // Models fill in optional arguments with empty values: those count as absent.
    let handle = arguments.shift_remove(SESSION_ARGUMENT)?;
    handle.as_str().map(|id| js::trim(id).to_owned()).filter(|id| !id.is_empty())
}

/// Who sends a request.
pub struct Identity {
    pub auth: Auth,
    /// The login that the call uses, or the one it is about to make.
    session_id: Option<String>,
    /// The call names a login that does not exist (any more).
    expired: bool,
}

/// Resolves the caller from the headers and from the login handle, which it takes out of the
/// arguments. OAuth tokens win over the handle, and the handle over other credentials.
pub async fn identify(
    app: &App,
    headers: AuthHeaders,
    network: Network,
    request: &mut Value,
) -> Result<Identity, Error> {
    let handle = take_handle(request);
    let mut auth = app.detect(&AuthHeaders { session_id: handle.clone(), ..headers }, network).await?;
    // TronSave gets it to trace calls. A digest does that too, and cannot be used to act as the user.
    auth.session_id = auth.session_id.map(|id| crypto::sha256_hex(&id)[..32].to_owned());
    let expired = handle.is_some() && !auth.oauth && auth.kind != Kind::Session;
    // Every login gets a handle of its own.
    let session_id = if request["params"]["name"] == "tronsave_login" { Some(crypto::uuid_v4()) } else { handle };
    Ok(Identity { auth, session_id, expired })
}

/// Answers an accepted request: HTTP status and JSON text.
pub async fn respond(
    app: &Arc<App>,
    identity: Identity,
    network: Network,
    challenge: Option<String>,
    mut request: Value,
) -> (u16, String) {
    let id = id_of(&request);
    let Identity { auth, session_id, expired } = identity;
    let trace_parent = trace_parent(&request);
    let ctx = Ctx { app: app.clone(), auth, network, session_id, challenge, trace_parent };
    match dispatch(&ctx, &mut request, expired).await {
        Ok(result) => (200, format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{result}}}", js::stringify(&id))),
        Err(failure) => (failure.status, failure.body(&id)),
    }
}

async fn dispatch(ctx: &Ctx, request: &mut Value, expired: bool) -> Result<String, Failure> {
    let modern = &ctx.app.server.modern;
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    let list = match method.as_str() {
        "server/discover" => Some(&modern.discover),
        "tools/list" => Some(&modern.tools),
        "resources/list" => Some(&modern.resources),
        "resources/templates/list" => Some(&modern.templates),
        "prompts/list" => Some(&modern.prompts),
        "skills/list" => Some(&modern.skills),
        _ => None,
    };
    let params = &request["params"];
    if let Some(list) = list {
        // Lists have one page, so no cursor was ever handed out.
        return if params["cursor"].is_null() { Ok(list.clone()) } else { Err(Failure::params("Invalid cursor")) };
    }
    let uri = || params["uri"].as_str().ok_or_else(|| Failure::params("Invalid params: uri must be a string"));
    match method.as_str() {
        "resources/read" => match uri()? {
            uri if uri == mcp::GUIDE_URI => Ok(modern.guide.clone()),
            uri if uri == SKILL.uri() => Ok(modern.skill.clone()),
            uri => {
                let data = Some(json!({ "uri": uri }));
                Err(Failure { data, ..Failure::params("Resource not found") })
            }
        },
        "skills/get" => match uri()? {
            uri if uri == SKILL.uri() => Ok(modern.skill_entry.clone()),
            uri => Err(Failure { data: Some(json!({ "uri": uri })), ..Failure::params("Skill not found") }),
        },
        "prompts/get" => {
            mcp::validate(&method, request)?;
            Ok(modern.complete(&mcp::get_prompt(&request["params"])?))
        }
        "completion/complete" => complete_argument(ctx, params).map(|c| modern.complete(&js::stringify(&c))),
        "tools/call" => {
            mcp::validate(&method, request)?;
            if let Some(params) = request["params"].as_object_mut() {
                params.entry("arguments").or_insert_with(|| json!({}));
            }
            let name = request["params"]["name"].as_str().unwrap_or_default();
            let Some(tool) = ctx.app.catalog.get(name) else {
                return Err(Failure::params(format!("Unknown tool: {name}")));
            };
            // These are what an agent calls to find out, to clean up, or to log in again.
            if expired && !matches!(name, "tronsave_login" | "tronsave_get_session_status" | "tronsave_logout") {
                let error = AppError::new("The login behind `sessionId` is unknown or has expired.", 401, "SESSION_REQUIRED")
                    .retryable(false)
                    .hint("Call `tronsave_login` again and pass the new `sessionId`, or leave `sessionId` out for public tools.");
                return Ok(modern.tool_result(failure(ctx, &ToolErrorPayload::new(&error.into(), tool.mutating))));
            }
            Ok(modern.tool_result(mcp::call_tool(ctx, request).await))
        }
        _ => Err(Failure::new(404, mcp::METHOD_NOT_FOUND, "Method not found")),
    }
}

/// Suggests values for prompt arguments.
fn complete_argument(ctx: &Ctx, params: &Value) -> Result<Value, Failure> {
    let (reference, argument) = (&params["ref"], &params["argument"]);
    let (Some(name), Some(typed)) = (argument["name"].as_str(), argument["value"].as_str()) else {
        return Err(Failure::params("Invalid params: argument must have name and value"));
    };
    let known = match reference["type"].as_str() {
        Some("ref/prompt") => ctx.app.server.prompt_list.iter().any(|p| p["name"] == reference["name"]),
        Some("ref/resource") => reference["uri"].is_string(),
        _ => false,
    };
    if !known {
        return Err(Failure::params("Invalid params: ref names no prompt or resource"));
    }
    let options: &[&str] = match (reference["name"].as_str(), name) {
        (Some("buy_resource"), "resourceType") => &["ENERGY", "BANDWIDTH"],
        (Some("buy_resource"), "duration") => &["1 hour", "1 day", "3 days", "7 days", "14 days", "30 days"],
        (Some("buy_resource"), "amount") => &["65000", "131000"],
        _ => &[],
    };
    let typed = typed.to_lowercase();
    let values: Vec<_> = options.iter().filter(|o| o.to_lowercase().starts_with(&typed)).collect();
    Ok(json!({ "completion": { "values": values, "total": values.len(), "hasMore": false } }))
}

/// Browsers send `Origin`. A web page can point its host name at the user's own machine and reach a
/// server there, so a server without a public address accepts pages of that machine only. The hosted
/// server keeps nothing that a browser would send along by itself, and accepts any page.
pub fn origin_allowed(origin: &str, public: bool) -> bool {
    let host = url::Url::parse(origin).ok().and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_default();
    public || matches!(&*host, "localhost" | "127.0.0.1" | "[::1]") || host.ends_with(".localhost")
}

pub fn forbidden_origin(id: &Value) -> Reply {
    Failure::new(403, mcp::INVALID_REQUEST, "Origin not allowed").reply(id)
}

/// The answer to a body that is not JSON, if the headers say that the client follows these versions.
pub fn unreadable(path: &str, headers: &HeaderMap) -> Option<Reply> {
    let ours = path.trim_end_matches('/').to_ascii_lowercase().ends_with("/mcp")
        && header(headers, "mcp-protocol-version").as_deref() == Some(VERSION);
    ours.then(|| Failure::new(400, mcp::PARSE_ERROR, "Parse error: Invalid JSON").reply(&Value::Null))
}
