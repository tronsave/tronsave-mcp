//! The Model Context Protocol: message validation, request dispatch and results.
use crate::config::Config;
use crate::error::{AppError, ToolErrorPayload};
use crate::js;
use crate::modern::Modern;
use crate::schema::{Extra, Issue, Schema, describe};
use crate::tools::{Ctx, ToolResult, failure, run};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

pub const PROTOCOL_VERSIONS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

pub const INSTRUCTIONS: &str = include_str!("../resources/instructions.md");
pub const GUIDE_URI: &str = "tronsave://guide/agent";
const ICON_URL: &str = "https://raw.githubusercontent.com/tronsave/tronsave-mcp/main/assets/logo/tronsave-icon-512.png";

pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const PARSE_ERROR: i64 = -32700;

/// Results that never change while the process runs, as JSON text.
pub struct Server {
    capabilities: Value,
    pub server_info: Value,
    /// Entries of `resources/list`.
    pub resources: Vec<Value>,
    guide: String,
    /// Entries of `prompts/list`.
    pub prompt_list: Vec<Value>,
    /// The answers for clients of the stateless versions.
    pub modern: Modern,
}

pub fn agent_guide(instructions: &str) -> String {
    include_str!("../resources/agent_guide.md").replace("{{INSTRUCTIONS}}", instructions)
}

impl Server {
    /// `tools` are the entries of `tools/list`.
    pub fn new(config: &Config, tools: &[Value]) -> Self {
        let argument = |name: &str, description: &str, required: bool| json!({ "name": name, "description": description, "required": required });
        let mut server = Server {
            modern: Modern::default(),
            capabilities: json!({
                "tools": { "listChanged": true },
                "resources": { "listChanged": true },
                "prompts": { "listChanged": true },
            }),
            server_info: json!({
                "name": config.server_name,
                "title": "TronSave",
                "version": config.server_version,
                "description": "Rent TRON energy and bandwidth on the TronSave market: quotes, orders, auto-buy/auto-sell and account tools.",
                "websiteUrl": "https://tronsave.io",
                "icons": [{ "src": ICON_URL, "mimeType": "image/png", "sizes": ["512x512"] }],
            }),
            resources: vec![json!({
                "uri": GUIDE_URI,
                "name": "agent-guide",
                "title": "TronSave MCP agent guide",
                "description": "Auth model, units, workflows, tool map and error codes for agents using this server.",
                "mimeType": "text/markdown",
            })],
            guide: js::stringify(&json!({ "contents": [
                { "uri": GUIDE_URI, "mimeType": "text/markdown", "text": agent_guide(INSTRUCTIONS) }
            ] })),
            prompt_list: vec![
                json!({
                    "name": "buy_resource",
                    "title": "Buy ENERGY or BANDWIDTH",
                    "description": "Quote, confirm and place a TronSave order for a receiver address.",
                    "arguments": [
                        argument("receiver", "TRON address that receives the resource", true),
                        argument("amount", "Resource units, e.g. 65000", false),
                        argument("resourceType", "ENERGY (default) or BANDWIDTH", false),
                        argument("duration", "Duration, e.g. 1h, 1d, 3d", false),
                    ],
                }),
                json!({
                    "name": "account_overview",
                    "title": "TronSave account overview",
                    "description": "Summarize auth state, balances and recent orders for the logged-in account.",
                }),
            ],
        };
        server.modern = Modern::new(config, &server, tools);
        server
    }
}

/// What a client message is, by the strict JSON-RPC message schemas.
#[derive(Debug, PartialEq)]
pub enum Message {
    Request,
    /// A notification or a response: accepted and not answered.
    Other,
}

fn is_id(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(_)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n.fract() == 0.0 && n.abs() <= js::MAX_SAFE_INTEGER),
        _ => false,
    }
}

fn is_params(v: Option<&Value>) -> bool {
    let Some(v) = v else { return true };
    let Some(map) = v.as_object() else { return false };
    let Some(meta) = map.get("_meta") else { return true };
    let related = meta.get("io.modelcontextprotocol/related-task");
    meta.is_object()
        && (meta.get("progressToken").is_none() || is_id(meta.get("progressToken")))
        && related.is_none_or(|task| task["taskId"].is_string())
}

/// `None` when the value is not a JSON-RPC 2.0 message.
pub fn classify(message: &Value) -> Option<Message> {
    let map = message.as_object()?;
    if message["jsonrpc"] != "2.0" {
        return None;
    }
    let only = |allowed: &[&str]| map.keys().all(|k| allowed.contains(&k.as_str()));
    let has = |key: &str| map.contains_key(key);
    if has("method") {
        let valid = message["method"].is_string() && is_params(map.get("params"));
        return match has("id") {
            _ if !valid => None,
            true if is_id(map.get("id")) && only(&["jsonrpc", "id", "method", "params"]) => Some(Message::Request),
            false if only(&["jsonrpc", "method", "params"]) => Some(Message::Other),
            _ => None,
        };
    }
    let response = if has("result") {
        is_id(map.get("id"))
            && message["result"].is_object()
            && is_params(map.get("result"))
            && only(&["jsonrpc", "id", "result"])
    } else {
        let error = &message["error"];
        (!has("id") || is_id(map.get("id")))
            && error["message"].is_string()
            && is_id(error.get("code"))
            && !error["code"].is_string()
            && only(&["jsonrpc", "id", "error"])
    };
    response.then_some(Message::Other)
}

/// Schemas of whole requests. `_meta` was already checked by [`classify`].
struct Requests {
    initialize: Schema,
    paginated: Schema,
    ping: Schema,
    call: Schema,
    read: Schema,
    prompt: Schema,
    buy_prompt: Schema,
    task: Schema,
}

static REQUESTS: LazyLock<Requests> = LazyLock::new(|| {
    use Schema as S;
    let object = || S::any_object().optional();
    let text = || S::string().optional();
    let request = |params: S| S::object(Extra::Strip, [("params", params)]);
    // `{}` is accepted for elicitation, and so are unknown keys everywhere.
    let elicitation = S::object(
        Extra::Keep,
        [("form", S::object(Extra::Keep, [("applyDefaults", S::boolean().optional())]).optional()), ("url", object())],
    );
    let task_requests = S::object(
        Extra::Keep,
        [
            ("sampling", S::object(Extra::Keep, [("createMessage", object())]).optional()),
            ("elicitation", S::object(Extra::Keep, [("create", object())]).optional()),
        ],
    );
    let tasks =
        S::object(Extra::Keep, [("list", object()), ("cancel", object()), ("requests", task_requests.optional())]);
    let capabilities = S::object(
        Extra::Strip,
        [
            ("experimental", S::record(S::any_object()).optional()),
            ("sampling", S::object(Extra::Strip, [("context", object()), ("tools", object())]).optional()),
            ("elicitation", elicitation.optional()),
            ("roots", S::object(Extra::Strip, [("listChanged", S::boolean().optional())]).optional()),
            ("tasks", tasks.optional()),
            ("extensions", S::record(S::any_object()).optional()),
        ],
    );
    let theme = S::from_json(&json!({ "enum": ["light", "dark"] })).optional();
    let icon = S::object(
        Extra::Strip,
        [("src", S::string()), ("mimeType", text()), ("sizes", S::array(S::string()).optional()), ("theme", theme)],
    );
    let client_info = S::object(
        Extra::Strip,
        [
            ("name", S::string()),
            ("title", text()),
            ("icons", S::array(icon).optional()),
            ("version", S::string()),
            ("websiteUrl", text()),
            ("description", text()),
        ],
    );
    let task = || S::object(Extra::Strip, [("ttl", S::number().optional())]);
    Requests {
        initialize: request(S::object(
            Extra::Strip,
            [("protocolVersion", S::string()), ("capabilities", capabilities), ("clientInfo", client_info)],
        )),
        paginated: request(S::object(Extra::Strip, [("cursor", text())]).optional()),
        ping: request(S::object(Extra::Strip, []).optional()),
        call: request(S::object(
            Extra::Strip,
            [("task", task().optional()), ("name", S::string()), ("arguments", S::record(S::any()).optional())],
        )),
        read: request(S::object(Extra::Strip, [("uri", S::string())])),
        prompt: request(S::object(
            Extra::Strip,
            [("name", S::string()), ("arguments", S::record(S::string()).optional())],
        )),
        buy_prompt: S::object(
            Extra::Strip,
            [("receiver", S::string()), ("amount", text()), ("resourceType", text()), ("duration", text())],
        ),
        task: task(),
    }
});

/// A well-formed `initialize` request (its envelope may still be invalid JSON-RPC).
pub fn is_initialize(message: &Value) -> bool {
    message["method"] == "initialize" && is_params(message.get("params")) && REQUESTS.initialize.is_valid(Some(message))
}

pub struct RpcError {
    code: i64,
    pub message: Cow<'static, str>,
}

impl RpcError {
    fn params(message: String) -> Self {
        RpcError { code: INVALID_PARAMS, message: format!("MCP error {INVALID_PARAMS}: {message}").into() }
    }
}

impl From<Vec<Issue>> for RpcError {
    fn from(issues: Vec<Issue>) -> Self {
        RpcError { code: INTERNAL_ERROR, message: describe(issues).into() }
    }
}

/// JSON text of a successful result.
pub type Outcome = Result<Cow<'static, str>, RpcError>;

fn initialize(ctx: &Ctx, request: &Value) -> String {
    let asked = request["params"]["protocolVersion"].as_str().unwrap_or_default();
    let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
    js::stringify(&json!({
        "protocolVersion": version,
        "capabilities": ctx.app.server.capabilities,
        "serverInfo": ctx.app.server.server_info,
        "instructions": INSTRUCTIONS,
    }))
}

pub async fn call_tool(ctx: &Ctx, request: &mut Value) -> ToolResult {
    let name = request["params"]["name"].as_str().unwrap_or_default().to_owned();
    let invalid = |detail: String| ToolResult::error(format!("MCP error {INVALID_PARAMS}: {detail}"));
    let Some(tool) = ctx.app.catalog.get(&name) else { return invalid(format!("Tool {name} not found")) };
    let arguments = request["params"].get_mut("arguments").map(Value::take);
    let input = match tool.input.parse(arguments) {
        Ok(input) => input,
        Err(issues) => {
            let issues = describe(issues);
            return invalid(format!("Input validation error: Invalid arguments for tool {name}: {issues}"));
        }
    };
    let request_id = match &request["id"] {
        Value::String(id) => id.clone(),
        id => js::stringify(id),
    };
    let data = match run(ctx, tool, input, &request_id).await {
        Ok(data) => data,
        Err(result) => return result,
    };
    // TronSave answers 200 with `success: false` when it rejects a write. Agents branch on
    // `isError`, so it is set; the answer itself stays available.
    let is_error = data["success"] == false;
    if !is_error && let Err(issues) = tool.output.validate(Some(&data)) {
        let issues = describe(issues);
        if tool.mutating {
            // The write was sent and TronSave did not refuse it, so this must not read as a failure
            // that is safe to repeat.
            let error = AppError::new(
                format!("TronSave accepted the request but sent an unexpected answer: {issues}"),
                502,
                "WRITE_RESPONSE_UNEXPECTED",
            );
            return failure(ctx, &ToolErrorPayload::new(&error.into(), true));
        }
        return invalid(format!("Output validation error: Invalid structured content for tool {name}: {issues}"));
    }
    let text = js::stringify(&data);
    ToolResult { meta: None, structured: Some(text.clone()), text, is_error }
}

fn user_message(text: String) -> Cow<'static, str> {
    let message = json!({ "role": "user", "content": { "type": "text", "text": text } });
    js::stringify(&json!({ "messages": [message] })).into()
}

pub fn get_prompt(params: &Value) -> Outcome {
    match params["name"].as_str().unwrap_or_default() {
        "buy_resource" => {
            let arguments = params.get("arguments").cloned();
            let input = REQUESTS.buy_prompt.parse(arguments).map_err(|issues| {
                RpcError::params(format!("Invalid arguments for prompt buy_resource: {}", describe(issues)))
            })?;
            let text = |key: &str, default: &str| input[key].as_str().unwrap_or(default).to_owned();
            Ok(user_message(format!(
                "Buy {} {} for {} for {} on TronSave. First call tronsave_get_session_status and tronsave_estimate_buy_resource, show me the plan with the total in TRX, wait for my explicit confirmation, then call tronsave_create_order and verify the result.",
                text("amount", "65000"),
                text("resourceType", "ENERGY"),
                text("receiver", ""),
                text("duration", "1 hour"),
            )))
        }
        "account_overview" => Ok(user_message(
            "Give me an overview of my TronSave account: call tronsave_get_session_status, then the account tools that are unlocked (tronsave_get_internal_account and/or tronsave_get_user_info) and tronsave_list_orders with isOnlyMyOrder when available. Read-only: do not change anything."
                .into(),
        )),
        other => Err(RpcError::params(format!("Prompt {other} not found"))),
    }
}

fn read_resource(ctx: &Ctx, params: &Value) -> Outcome {
    let uri = url::Url::parse(params["uri"].as_str().unwrap_or_default())
        .map_err(|_| RpcError { code: INTERNAL_ERROR, message: "Invalid URL".into() })?;
    if uri.as_str() == GUIDE_URI {
        return Ok(ctx.app.server.guide.clone().into());
    }
    Err(RpcError::params(format!("Resource {uri} not found")))
}

/// Checks a whole request against the schema of its method.
pub fn validate(method: &str, request: &Value) -> Result<(), RpcError> {
    let schemas = &*REQUESTS;
    let schema = match method {
        "initialize" => &schemas.initialize,
        "ping" => &schemas.ping,
        "tools/list" | "resources/list" | "resources/templates/list" | "prompts/list" => &schemas.paginated,
        "tools/call" => &schemas.call,
        "resources/read" => &schemas.read,
        "prompts/get" => &schemas.prompt,
        _ => return Err(RpcError { code: METHOD_NOT_FOUND, message: "Method not found".into() }),
    };
    if let Some(task) = request["params"].get("task")
        && schemas.task.is_valid(Some(task))
    {
        let message = format!("Server does not support task creation (required for {method})");
        return Err(RpcError { code: INTERNAL_ERROR, message: message.into() });
    }
    Ok(schema.validate(Some(request))?)
}

async fn dispatch(ctx: &Ctx, request: &mut Value) -> Outcome {
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    validate(&method, request)?;
    let server = &ctx.app.server;
    Ok(match method.as_str() {
        "initialize" => initialize(ctx, request).into(),
        "ping" => "{}".into(),
        "tools/list" => ctx.app.catalog.listing.clone().into(),
        "resources/list" => js::stringify(&json!({ "resources": server.resources })).into(),
        "resources/templates/list" => "{\"resourceTemplates\":[]}".into(),
        "resources/read" => return read_resource(ctx, &request["params"]),
        "prompts/list" => js::stringify(&json!({ "prompts": server.prompt_list })).into(),
        "prompts/get" => return get_prompt(&request["params"]),
        _ => {
            let result = call_tool(ctx, request).await;
            let mut out = String::with_capacity(result.text.len() * 2 + 256);
            result.write(&mut out);
            out.into()
        }
    })
}

/// Answers one request with the JSON text of its response.
pub async fn respond(ctx: &Ctx, mut request: Value) -> String {
    let outcome = dispatch(ctx, &mut request).await;
    let id = js::stringify(&request["id"]);
    match outcome {
        Ok(result) => format!("{{\"result\":{result},\"jsonrpc\":\"2.0\",\"id\":{id}}}"),
        Err(RpcError { code, message }) => {
            let message = js::stringify(&message);
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":{code},\"message\":{message}}}}}")
        }
    }
}

/// Requests of one batch that run at the same time. Without a limit, one small anonymous POST would
/// open hundreds of connections to TronSave and trip the circuit breaker everyone shares.
const BATCH_CONCURRENCY: usize = 8;

/// Answers the requests of one POST. A batch runs concurrently and is answered in request order.
pub async fn respond_all(ctx: Arc<Ctx>, mut requests: Vec<Value>) -> String {
    // As text, because `1` and `1.0` are the same id.
    let mut seen = std::collections::HashSet::new();
    requests.retain(|r| seen.insert(js::stringify(&r["id"])));
    if requests.len() == 1 {
        return respond(&ctx, requests.remove(0)).await;
    }
    let slots = Arc::new(tokio::sync::Semaphore::new(BATCH_CONCURRENCY));
    let running: Vec<_> = requests
        .into_iter()
        .map(|request| {
            let (ctx, slots, id) = (ctx.clone(), slots.clone(), request["id"].clone());
            let task = async move {
                let _slot = slots.acquire_owned().await;
                respond(&ctx, request).await
            };
            (id, tokio::spawn(task))
        })
        .collect();
    let mut answers = Vec::with_capacity(running.len());
    for (id, task) in running {
        answers.push(task.await.unwrap_or_else(|_| error_body(INTERNAL_ERROR, "Internal server error", &id)));
    }
    format!("[{}]", answers.join(","))
}

/// A JSON-RPC error that does not belong to a dispatched request.
pub fn error_body(code: i64, message: &str, id: &Value) -> String {
    js::stringify(&json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message }, "id": id }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_kinds() {
        let kind = |v: Value| classify(&v);
        let ok = |v: Value, expected: Message| assert_eq!(kind(v.clone()), Some(expected), "{v}");
        ok(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}), Message::Request);
        ok(
            json!({"jsonrpc": "2.0", "id": "a", "method": "x", "params": {"_meta": {"progressToken": 1}}}),
            Message::Request,
        );
        ok(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), Message::Other);
        ok(json!({"jsonrpc": "2.0", "id": 1, "result": {}}), Message::Other);
        ok(json!({"jsonrpc": "2.0", "error": {"code": 1, "message": "m"}}), Message::Other);
        for bad in [
            json!([]),
            json!({"id": 1, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "extra": 1}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": []}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"_meta": {"progressToken": {}}}}),
            json!({"jsonrpc": "2.0", "id": 1}),
        ] {
            assert_eq!(kind(bad.clone()), None, "{bad}");
        }
    }
}
