//! Tool execution: access control, logging, metrics and the result envelope.
mod account;
mod insights;
mod internal;
mod market;
mod orders;

use crate::app::App;
use crate::auth::Auth;
use crate::catalog::{Access, Tool};
use crate::config::Network;
use crate::error::{AppError, Error, Result, ToolErrorPayload};
use crate::upstream::{Headers, RestCall};
use crate::{js, log};
use hyper::Method;
use serde_json::{Map, Value, json};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

/// Everything a tool knows about the request it runs in.
pub struct Ctx {
    pub app: Arc<App>,
    pub auth: Auth,
    pub network: Network,
    /// The MCP session the call belongs to; logins are bound to it.
    pub session_id: Option<String>,
    /// `WWW-Authenticate` value that lets OAuth clients start account linking.
    pub challenge: Option<String>,
    /// W3C `traceparent` of the caller.
    pub trace_parent: Option<String>,
}

pub type Handler = for<'a> fn(&'a Ctx, Value) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;

macro_rules! handlers {
    ($($name:literal => $handler:path,)*) => {
        pub fn handler(name: &str) -> Option<Handler> {
            match name {
                $($name => Some(|ctx, input| Box::pin($handler(ctx, input))),)*
                _ => None,
            }
        }
    };
}

handlers! {
    "tronsave_get_sign_message" => account::get_sign_message,
    "tronsave_login" => account::login,
    "tronsave_logout" => account::logout,
    "tronsave_get_session_status" => account::get_session_status,
    "tronsave_get_user_info" => account::get_user_info,
    "tronsave_get_user_permissions" => account::get_user_permissions,
    "tronsave_get_user_auto_setting" => account::get_user_auto_setting,
    "tronsave_register_auto_sell" => account::register_auto_sell,
    "tronsave_update_auto_sell_setting" => account::update_auto_sell_setting,
    "tronsave_generate_api_key" => account::generate_api_key,
    "tronsave_revoke_api_key" => account::revoke_api_key,
    "tronsave_delete_auto_buy_setting" => account::delete_auto_buy_setting,
    "tronsave_estimate_buy_resource" => market::estimate_buy_resource,
    "tronsave_list_order_books" => market::list_order_books,
    "tronsave_get_min_price" => market::get_min_price,
    "tronsave_list_extendable_delegates" => market::list_extendable_delegates,
    "tronsave_get_order" => orders::get,
    "tronsave_list_orders" => orders::list,
    "tronsave_create_order" => orders::create,
    "tronsave_sell_order_manual" => orders::sell_manual,
    "tronsave_cancel_order" => orders::cancel,
    "tronsave_update_order" => orders::update,
    "tronsave_get_market_overview" => insights::get_market_overview,
    "tronsave_get_price_table" => insights::get_price_table,
    "tronsave_get_system_info" => insights::get_system_info,
    "tronsave_get_account_resources" => insights::get_account_resources,
    "tronsave_suggest_create_order" => insights::suggest_create_order,
    "tronsave_list_extendable_receivers" => insights::list_extendable_receivers,
    "tronsave_get_seller_stats" => insights::get_seller_stats,
    "tronsave_list_delegations" => insights::list_delegations,
    "tronsave_list_auto_buy_settings" => insights::list_auto_buy_settings,
    "tronsave_create_auto_buy_setting" => insights::create_auto_buy_setting,
    "tronsave_update_auto_buy_setting" => insights::update_auto_buy_setting,
    "tronsave_list_notifications" => insights::list_notifications,
    "tronsave_mark_notifications_read" => insights::mark_notifications_read,
    "tronsave_get_referral" => insights::get_referral,
    "tronsave_get_telegram_notify_setting" => insights::get_telegram_notify_setting,
    "tronsave_update_telegram_notify_setting" => insights::update_telegram_notify_setting,
    "tronsave_get_agency_bot" => insights::get_agency_bot,
    "tronsave_list_internal_transactions" => insights::list_internal_transactions,
    "tronsave_get_flash_unstake_request" => insights::get_flash_unstake_request,
    "tronsave_list_flash_unstake_orders" => insights::list_flash_unstake_orders,
    "tronsave_estimate_flash_unstake" => insights::estimate_flash_unstake,
    "tronsave_bulk_create_internal_orders" => insights::bulk_create_internal_orders,
    "tronsave_get_internal_account" => internal::get_account,
    "tronsave_get_deposit_address" => internal::get_deposit_address,
    "tronsave_internal_order_history" => internal::order_history,
    "tronsave_internal_order_details" => internal::order_details,
    "tronsave_internal_order_book" => internal::order_book,
    "tronsave_internal_order_estimate" => internal::order_estimate,
    "tronsave_internal_order_create" => internal::order_create,
    "tronsave_internal_extend_delegates" => internal::extend_delegates,
    "tronsave_internal_create_extend_request" => internal::create_extend_request,
}

/// The GraphQL document stored under `resources/graphql/`.
macro_rules! query {
    ($name:literal) => {
        include_str!(concat!("../../resources/graphql/", $name, ".graphql"))
    };
}
pub(crate) use query;

const SIGN_HINT: &str = "Call `tronsave_get_sign_message`, sign `message` in the wallet, then `tronsave_login` with `signature: \"<signature>_<timestamp>\"`.";

/// Credentials a GraphQL call needs besides the trace headers.
#[derive(Clone, Copy, PartialEq)]
pub enum Need {
    Nothing,
    ApiKey,
    Signature,
    /// Paid from the internal balance on behalf of a wallet.
    SignatureAndApiKey,
}

impl Ctx {
    fn api_key(&self) -> Result<&str> {
        self.auth.api_key.as_deref().ok_or_else(|| {
            let message = if self.auth.authenticated() {
                "This wallet has no TronSave internal API key. Provision an internal account or log in with an API key."
            } else {
                "This operation needs a TronSave internal API key."
            };
            Error::App(AppError::new(message, 401, "API_KEY_SESSION_REQUIRED").retryable(false).hint(
                "Call `tronsave_login` (api-key mode with `apiKey`, or signature mode via `tronsave_get_sign_message`), or configure an `Authorization: ApiKey <key>` header on the MCP client.",
            ))
        })
    }

    fn signature(&self) -> Result<&str> {
        self.auth.wallet_signature().ok_or_else(|| {
            Error::App(
                AppError::new("This operation needs a wallet signature session.", 401, "SESSION_REQUIRED")
                    .retryable(false)
                    .hint(SIGN_HINT),
            )
        })
    }

    fn headers(&self, tool: &'static str) -> Headers {
        let mut headers: Headers = Vec::with_capacity(6);
        headers.push(("x-client-source", "mcp".into()));
        headers.push(("x-mcp-tool-name", tool.into()));
        headers.push(("x-mcp-client", "mcp-remote".into()));
        headers.extend(self.auth.session_id.clone().map(|id| ("x-mcp-session-id", id)));
        headers.extend(self.trace_parent.clone().map(|trace| ("traceparent", trace)));
        headers
    }

    /// Runs a GraphQL operation on the caller's network and returns its `data`.
    pub async fn graphql(&self, tool: &'static str, query: &str, variables: Value, need: Need) -> Result<Value> {
        let mut headers = self.headers(tool);
        if matches!(need, Need::Signature | Need::SignatureAndApiKey) {
            headers.push(("authorization", self.signature()?.to_owned()));
        }
        if matches!(need, Need::ApiKey | Need::SignatureAndApiKey) {
            headers.push(("apikey", self.api_key()?.to_owned()));
        }
        self.app.upstream.graphql(self.network, query, &variables, headers).await
    }

    /// Calls a REST endpoint; `None` means TronSave sent no `data`.
    async fn rest(
        &self,
        tool: &'static str,
        method: Method,
        path: String,
        body: Option<&Value>,
        idempotent: bool,
        with_key: bool,
    ) -> Result<Option<Value>> {
        let mut headers = self.headers(tool);
        if with_key {
            headers.push(("apikey", self.api_key()?.to_owned()));
        }
        let call = RestCall { method, path, headers, body: body.map(js::stringify), idempotent };
        self.app.upstream.rest(self.network, call).await
    }
}

/// Moves `path` out of a GraphQL result, or reports that TronSave left it out.
fn expect(data: &mut Value, path: &[&str], what: &str, code: &'static str) -> Result<Value> {
    js::take(data, path).ok_or_else(|| AppError::new(format!("GraphQL response missing {what}"), 502, code).into())
}

fn or_null(data: &mut Value, path: &[&str]) -> Value {
    js::take(data, path).unwrap_or(Value::Null)
}

fn or_empty_list(data: &mut Value, path: &[&str]) -> Value {
    js::take(data, path).unwrap_or_else(|| json!([]))
}

fn or_empty_object(data: &mut Value, path: &[&str]) -> Value {
    js::take(data, path).unwrap_or_else(|| json!({}))
}

/// Validated tool input as a map.
fn fields(input: Value) -> Map<String, Value> {
    match input {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `{ ...defaults, ...input }`
fn with_defaults(defaults: Value, input: Value) -> Value {
    let mut out = fields(defaults);
    out.extend(fields(input));
    Value::Object(out)
}

/// Splits `keys` (in that order) off a map.
fn pick(map: &mut Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter().filter_map(|k| Some(((*k).to_owned(), map.shift_remove(*k)?))).collect()
}

/// What a tool call returns to the client.
pub struct ToolResult {
    /// JSON text of `_meta`.
    pub meta: Option<String>,
    pub text: String,
    /// JSON text of `structuredContent`.
    pub structured: Option<String>,
    pub is_error: bool,
}

impl ToolResult {
    pub fn error(text: String) -> Self {
        ToolResult { meta: None, text, structured: None, is_error: true }
    }

    pub fn write(&self, out: &mut String) {
        out.push('{');
        if let Some(meta) = &self.meta {
            out.push_str("\"_meta\":");
            out.push_str(meta);
            out.push(',');
        }
        out.push_str("\"content\":[{\"type\":\"text\",\"text\":");
        out.push_str(&js::stringify(&self.text));
        out.push_str("}]");
        if let Some(structured) = &self.structured {
            out.push_str(",\"structuredContent\":");
            out.push_str(structured);
        }
        out.push_str(if self.is_error { ",\"isError\":true}" } else { ",\"isError\":false}" });
    }
}

/// Rewrites numeric `createdAt` / `updatedAt` as ISO dates.
fn iso_timestamps(value: &mut Value) -> Result<()> {
    match value {
        Value::Array(items) => items.iter_mut().try_for_each(iso_timestamps),
        Value::Object(map) => map.iter_mut().try_for_each(|(key, field)| {
            if let ("createdAt" | "updatedAt", Some(n)) = (key.as_str(), field.as_f64()) {
                // TronSave mixes seconds and milliseconds; 1e11 seconds is past the year 5000.
                let iso = js::iso_from_ms(if n > 1e11 { n } else { n * 1000.0 });
                *field = json!(iso.ok_or_else(|| Error::Internal("Invalid time value".into()))?);
                return Ok(());
            }
            iso_timestamps(field)
        }),
        _ => Ok(()),
    }
}

/// `structuredContent` must be an object, so anything else is wrapped.
fn structured(mut data: Value) -> Result<Value> {
    iso_timestamps(&mut data)?;
    Ok(if data.is_object() { data } else { json!({ "data": data }) })
}

/// Codes of a credential check that got no answer about the credentials.
fn unanswered(code: &str) -> bool {
    matches!(code, "REST_ERROR" | "UPSTREAM_TIMEOUT" | "UPSTREAM_UNREACHABLE" | "UPSTREAM_UNAVAILABLE")
}

fn assert_access(tool: &Tool, auth: &Auth) -> Result<()> {
    const LOGIN_HINT: &str = "Api-key: call `tronsave_login` with `apiKey` (or set header `Authorization: ApiKey <key>`). Wallet: call `tronsave_get_sign_message`, sign `message` in the wallet, then `tronsave_login` with `signature: \"<signature>_<timestamp>\"`. Or reconnect the app through OAuth sign-in. Use `tronsave_get_session_status` to check the current auth state.";
    if tool.access == Access::Public {
        return Ok(());
    }
    if !auth.authenticated() {
        let error = match &auth.rejected {
            // TronSave did not answer, so the credentials may well be good.
            Some((code, message)) if unanswered(code) => {
                return Err(AppError::new(
                    format!("Header credentials could not be checked: {message}"),
                    503,
                    code.clone(),
                )
                .retryable(true)
                .hint("Wait a few seconds and repeat the call. The tool did not run.")
                .into());
            }
            Some((code, message)) => {
                AppError::new(format!("Header credentials were rejected: {message}"), 401, code.clone())
            }
            None => AppError::new(format!("`{}` requires authentication.", tool.name), 401, "SESSION_REQUIRED"),
        };
        return Err(error.retryable(false).hint(LOGIN_HINT).into());
    }
    if tool.access == Access::Signature && auth.wallet_signature().is_none() {
        let message =
            format!("`{}` requires a wallet signature session; the current session is api-key only.", tool.name);
        return Err(AppError::new(message, 403, "INVALID_SESSION_TYPE").retryable(false).hint(SIGN_HINT).into());
    }
    Ok(())
}

/// Runs a tool with arguments that already passed its input schema.
pub async fn run(ctx: &Ctx, tool: &Tool, input: Value, request_id: &str) -> Result<Value, ToolResult> {
    let started = Instant::now();
    log::info(
        "MCP tool call received",
        || json!({ "tool": tool.name, "requestId": request_id, "caller": ctx.auth.log_identity() }),
    );
    let outcome = async {
        assert_access(tool, &ctx.auth)?;
        log::debug(
            "MCP tool input body",
            || json!({ "tool": tool.name, "requestId": request_id, "inputBody": log::redact(&input) }),
        );
        structured((tool.handler)(ctx, input).await?)
    }
    .await;
    let duration = started.elapsed().as_millis() as u64;
    let metrics = &ctx.app.metrics;
    // A write that TronSave rejects comes back as `success: false`.
    let succeeded = outcome.as_ref().is_ok_and(|data| data["success"] != false);
    metrics.tool_calls.add(&[if succeeded { "ok" } else { "error" }, &tool.name], 1);
    let error = match outcome {
        Ok(data) => {
            log::info(
                "MCP tool call succeeded",
                || json!({ "tool": tool.name, "requestId": request_id, "durationMs": duration }),
            );
            if !tool.sensitive_output {
                log::debug(
                    "MCP tool output body",
                    || json!({ "tool": tool.name, "requestId": request_id, "outputBody": log::redact(&data) }),
                );
            }
            metrics.tool_duration_ms.add(&[&tool.name], duration);
            return Ok(data);
        }
        Err(error) => error,
    };
    let payload = ToolErrorPayload::new(&error, tool.mutating);
    log::error("MCP tool call failed", || {
        json!({
            "tool": tool.name,
            "requestId": request_id,
            "caller": ctx.auth.log_identity(),
            "durationMs": duration,
            "code": payload.code,
            "error": error.to_string(),
        })
    });
    metrics.tool_errors.add(&[&payload.code, &tool.name], 1);
    metrics.tool_duration_ms.add(&[&tool.name], duration);
    Err(failure(ctx, &payload))
}

/// The result of a failed call.
pub fn failure(ctx: &Ctx, payload: &ToolErrorPayload) -> ToolResult {
    // Errors that signing in fixes tell OAuth clients to start account linking.
    let needs_login = matches!(
        &*payload.code,
        "SESSION_REQUIRED" | "INVALID_SESSION_TYPE" | "API_KEY_SESSION_REQUIRED" | "UPSTREAM_UNAUTHORIZED"
    );
    let meta = ctx.challenge.as_ref().filter(|_| needs_login).map(|challenge| {
        let description = payload.message.replace(['"', '`'], "'");
        let value = format!("{challenge}, error=\"insufficient_scope\", error_description=\"{description}\"");
        js::stringify(&json!({ "mcp/www_authenticate": [value] }))
    });
    ToolResult { meta, ..ToolResult::error(js::stringify(&payload.to_value())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_become_iso_dates() {
        let v = structured(json!([{"createdAt": 1_717_509_290, "x": {"updatedAt": 1_717_509_290_123u64, "at": 5}}]));
        assert_eq!(
            v.unwrap(),
            json!({"data": [{"createdAt": "2024-06-04T13:54:50.000Z", "x": {"updatedAt": "2024-06-04T13:54:50.123Z", "at": 5}}]})
        );
        assert!(structured(json!({"createdAt": 9e15})).is_err());
    }

    #[test]
    fn results_are_valid_json() {
        let mut out = String::new();
        let r = ToolResult {
            meta: Some("{}".into()),
            text: "a\"b".into(),
            structured: Some("{\"x\":1}".into()),
            is_error: false,
        };
        r.write(&mut out);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!((&v["structuredContent"]["x"], &v["content"][0]["text"]), (&json!(1), &json!("a\"b")));
    }

    #[test]
    fn merging_keeps_key_order() {
        let merged = with_defaults(json!({"limit": 10}), json!({"offset": 1, "limit": 5}));
        assert_eq!(js::stringify(&merged), r#"{"limit":5,"offset":1}"#);
        let mut rest = fields(json!({"a": 1, "b": 2, "c": 3}));
        assert_eq!(js::stringify(&pick(&mut rest, &["c", "x", "a"])), r#"{"c":3,"a":1}"#);
        assert_eq!(js::stringify(&rest), r#"{"b":2}"#);
    }
}
