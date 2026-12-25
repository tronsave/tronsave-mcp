//! Public market tools: quotes, prices, order book, extendable delegations.
use super::{Ctx, Need, or_empty_list, or_null, query};
use crate::error::{AppError, Result};
use crate::js;
use hyper::Method;
use serde_json::{Value, json};

const ESTIMATE: &str = "tronsave_estimate_buy_resource";

fn default_amount(resource_type: &Value) -> Value {
    json!(if resource_type == "ENERGY" { 100_000 } else { 1000 })
}

fn or<'a>(input: &'a Value, key: &str, default: &'a Value) -> &'a Value {
    js::get(input, &[key]).unwrap_or(default)
}

/// Numeric value of a price TronSave may send as a number or as text.
fn numeric(value: Value) -> Option<Value> {
    match value {
        Value::Number(_) => Some(value),
        Value::String(text) => match js::trim(&text) {
            "" => Some(json!(0)),
            digits => digits.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| json!(n)),
        },
        _ => None,
    }
}

async fn min_price(ctx: &Ctx, tool: &'static str, variables: Value, empty_code: &'static str) -> Result<Value> {
    let mut data = ctx.graphql(tool, query!("get_min_price_query"), variables, Need::Nothing).await?;
    js::take(&mut data, &["market", "estimateMinPrice"]).and_then(numeric).ok_or_else(|| {
        AppError::new("estimateMinPrice returned no numeric value. Check inputs or try again.", 502, empty_code).into()
    })
}

pub async fn estimate_buy_resource(ctx: &Ctx, input: Value) -> Result<Value> {
    let requester = ctx.auth.wallet.as_ref().map(|w| json!(w));
    let resource_type = &input["resourceType"];
    let duration = or(&input, "durationSec", &json!(900)).clone();
    let amount = or(&input, "buyResourceAmount", &default_amount(resource_type)).clone();
    let mut unit_price = or(&input, "unitPrice", &json!("MEDIUM")).clone();
    if let Some(wanted) = unit_price.as_f64() {
        let variables = js::object([
            ("address", requester.clone()),
            ("resourceType", Some(resource_type.clone())),
            ("buyAmount", Some(amount.clone())),
            ("durationSec", Some(duration.clone())),
        ]);
        let min = min_price(ctx, ESTIMATE, variables, "ESTIMATE_BUY_RESOURCE_MIN_PRICE_EMPTY").await?;
        if min.as_f64().is_some_and(|min| wanted < min) {
            unit_price = min;
        }
    }
    let body = js::object([
        ("resourceAmount", Some(amount)),
        ("resourceType", Some(resource_type.clone())),
        ("durationSec", Some(duration)),
        ("unitPrice", Some(unit_price)),
        ("requester", requester),
        ("receiver", input.get("receiver").cloned()),
        (
            "options",
            Some(js::object([
                ("allowPartialFill", input.get("allowPartialFill").cloned()),
                ("minResourceDelegateRequiredAmount", input.get("minResourceDelegateRequiredAmount").cloned()),
            ])),
        ),
    ]);
    let (system, estimate) = tokio::join!(
        ctx.graphql(ESTIMATE, query!("get_system_deposit_address_query"), json!({}), Need::Nothing),
        ctx.rest(ESTIMATE, Method::POST, "/v2/estimate-buy-resource".into(), Some(&body), true, false),
    );
    let (mut system, estimate) = (system?, estimate?);
    let mut out = super::fields(estimate.unwrap_or_default());
    out.insert("systemDepositAddress".into(), or_null(&mut system, &["system", "systemDepositAddress"]));
    Ok(Value::Object(out))
}

pub async fn list_order_books(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut data = ctx.graphql("tronsave_list_order_books", query!("order_book_query"), input, Need::Nothing).await?;
    Ok(json!({ "orderBook": or_empty_list(&mut data, &["market", "orderBook"]) }))
}

pub async fn get_min_price(ctx: &Ctx, input: Value) -> Result<Value> {
    let resource_type = &input["resourceType"];
    let variables = js::object([
        ("address", input.get("address").cloned()),
        ("resourceType", Some(resource_type.clone())),
        ("buyAmount", Some(or(&input, "buyAmount", &default_amount(resource_type)).clone())),
        ("durationSec", Some(or(&input, "durationSec", &json!(900)).clone())),
    ]);
    let min = min_price(ctx, "tronsave_get_min_price", variables, "GET_MIN_PRICE_EMPTY").await?;
    Ok(json!({ "minPrice": min }))
}

pub async fn list_extendable_delegates(ctx: &Ctx, input: Value) -> Result<Value> {
    let document = query!("extendable_delegates_query");
    let mut data = ctx.graphql("tronsave_list_extendable_delegates", document, input, Need::Nothing).await?;
    Ok(json!({ "extendableDelegates": or_null(&mut data, &["market", "extendableDelegates"]) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_may_be_text() {
        assert_eq!(js::stringify(&numeric(json!("62")).unwrap()), "62");
        assert_eq!(numeric(json!(62)), Some(json!(62)));
        assert!(numeric(json!("n/a")).is_none() && numeric(json!({})).is_none());
    }
}
