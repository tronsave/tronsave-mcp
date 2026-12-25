//! Internal-account tools, backed by the TronSave REST API and paid from the internal balance.
use super::{Ctx, fields};
use crate::crypto::mask_secret;
use crate::error::{AppError, Result};
use crate::js;
use hyper::Method;
use serde_json::{Value, json};

/// A missing `data` field becomes an empty result.
fn present(data: Option<Value>) -> Value {
    data.unwrap_or_else(|| json!({}))
}

/// Replaces a raw API key, so it never enters the model's context.
pub fn mask_api_key(account: &mut Value) {
    if let Some(Value::String(key)) = account.get_mut("apiKey") {
        *key = mask_secret(key);
    }
}

fn with_query(path: &str, input: Value) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields(input) {
        match value {
            Value::String(text) => query.append_pair(&key, &text),
            other => query.append_pair(&key, &js::stringify(&other)),
        };
    }
    let query = query.finish();
    if query.is_empty() { path.to_owned() } else { format!("{path}?{query}") }
}

async fn read(ctx: &Ctx, tool: &'static str, path: String) -> Result<Option<Value>> {
    ctx.rest(tool, Method::GET, path, None, true, true).await
}

async fn quote(ctx: &Ctx, tool: &'static str, path: &str, input: Value) -> Result<Value> {
    ctx.rest(tool, Method::POST, path.into(), Some(&input), true, true).await.map(present)
}

/// Spends from the internal balance. Without an order id in the answer the outcome is unknown.
async fn order(ctx: &Ctx, tool: &'static str, path: &str, input: Value) -> Result<Value> {
    let data = ctx.rest(tool, Method::POST, path.into(), Some(&input), false, true).await?;
    data.filter(|data| data["orderId"].is_string()).ok_or_else(|| {
        AppError::new("TronSave accepted the request but sent no order id", 502, "WRITE_RESPONSE_UNEXPECTED").into()
    })
}

pub async fn get_account(ctx: &Ctx, _: Value) -> Result<Value> {
    let account = read(ctx, "tronsave_get_internal_account", "/v2/user-info".into()).await?;
    let mut account = account.filter(|a| !a.is_null()).unwrap_or_else(|| json!({}));
    mask_api_key(&mut account);
    Ok(account)
}

pub async fn get_deposit_address(ctx: &Ctx, input: Value) -> Result<Value> {
    let account = read(ctx, "tronsave_get_deposit_address", "/v2/user-info".into()).await?.unwrap_or_default();
    Ok(json!({
        "depositAddress": account["depositAddress"],
        "amountTrx": input["amountTrx"],
        "minimumDepositTrx": 10,
    }))
}

pub async fn order_history(ctx: &Ctx, input: Value) -> Result<Value> {
    read(ctx, "tronsave_internal_order_history", with_query("/v2/orders", input)).await.map(present)
}

pub async fn order_details(ctx: &Ctx, input: Value) -> Result<Value> {
    let id = js::encode_uri_component(input["orderId"].as_str().unwrap_or_default());
    if matches!(&*id, "." | "..") {
        // As a path segment these would name another endpoint.
        return Err(AppError::new("ORDER_NOT_FOUND", 404, "REST_ERROR").into());
    }
    read(ctx, "tronsave_internal_order_details", format!("/v2/order/{id}")).await.map(present)
}

pub async fn order_book(ctx: &Ctx, input: Value) -> Result<Value> {
    read(ctx, "tronsave_internal_order_book", with_query("/v2/order-book", input)).await.map(present)
}

/// POST, but only a quote: retried like a read.
pub async fn order_estimate(ctx: &Ctx, input: Value) -> Result<Value> {
    quote(ctx, "tronsave_internal_order_estimate", "/v2/estimate-buy-resource", input).await
}

pub async fn order_create(ctx: &Ctx, input: Value) -> Result<Value> {
    order(ctx, "tronsave_internal_order_create", "/v2/buy-resource", input).await
}

/// POST, but only a preview: retried like a read.
pub async fn extend_delegates(ctx: &Ctx, input: Value) -> Result<Value> {
    quote(ctx, "tronsave_internal_extend_delegates", "/v2/get-extendable-delegates", input).await
}

pub async fn create_extend_request(ctx: &Ctx, input: Value) -> Result<Value> {
    order(ctx, "tronsave_internal_create_extend_request", "/v2/extend-request", input).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_strings() {
        assert_eq!(with_query("/p", json!({"a b": "x&y", "n": 2.0, "t": true})), "/p?a+b=x%26y&n=2&t=true");
        assert_eq!(with_query("/p", json!({})), "/p");
    }
}
