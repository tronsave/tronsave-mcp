//! Order tools on the TronSave GraphQL API.
use super::{Ctx, Need, expect, or_empty_list, or_null, query};
use crate::error::{AppError, Result};
use crate::js;
use serde_json::{Value, json};

pub async fn get(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = json!({ "id": input["id"] });
    let mut data = ctx.graphql("tronsave_get_order", query!("order_detail_query"), variables, Need::Nothing).await?;
    Ok(json!({ "order": or_null(&mut data, &["order"]) }))
}

pub async fn list(ctx: &Ctx, input: Value) -> Result<Value> {
    let is_matching = match input["status"].as_str() {
        Some("ACTIVE") => Some(json!(true)),
        Some("COMPLETED") => Some(json!(false)),
        _ => None,
    };
    let only_mine = input["isOnlyMyOrder"] == true;
    let my_address = if only_mine {
        let wallet = ctx.auth.wallet.as_ref().ok_or_else(|| {
            AppError::new(
                "`onlyMyOrder` needs a signature session with a wallet address: call `tronsave_get_sign_message` → `tronsave_login`, then pass `mcp-session-id`. Pure api-key sessions have no `walletAddress` for this filter.",
                401,
                "LIST_ORDERS_MY_ADDRESS_REQUIRED",
            )
        })?;
        Some(json!(wallet))
    } else {
        None
    };
    let variables = js::object([
        ("offset", input.get("offset").cloned()),
        ("limit", input.get("limit").cloned()),
        ("resourceType", input.get("resourceType").cloned()),
        ("isMatching", is_matching),
        ("myAddress", my_address),
        ("isOwner", only_mine.then(|| json!(true))),
    ]);
    let mut data = ctx.graphql("tronsave_list_orders", query!("orders_list_query"), variables, Need::Nothing).await?;
    Ok(json!({ "orders": or_empty_list(&mut data, &["orders"]) }))
}

/// Clients may send the signed transaction as an object or as its JSON text.
fn signed_transaction(value: Value) -> Result<Value> {
    let Value::String(text) = &value else { return Ok(value) };
    if js::trim(text).is_empty() {
        return Ok(value);
    }
    let problem = match serde_json::from_str::<Value>(js::trim(text)) {
        Ok(parsed) if parsed.is_object() || parsed.is_array() => return Ok(parsed),
        Ok(_) => "Invalid payment.signedTx: JSON string must decode to an object",
        Err(_) => "Invalid payment.signedTx: failed to parse JSON string",
    };
    Err(AppError::new(problem, 400, "INVALID_SIGNED_TX").into())
}

pub async fn create(ctx: &Ctx, input: Value) -> Result<Value> {
    let field = |key: &str| input.get(key).cloned();
    let internal = input["paymentMethod"] == "internal";
    let signed_tx = field("paymentSignedTx").map(signed_transaction).transpose()?;
    let variables = json!({
        "orderInfo": js::object([
            ("resourceType", field("orderResourceType")),
            ("receiver", field("orderReceiver")),
            ("unitPrice", field("orderUnitPrice")),
            ("durationSec", field("orderDurationSec")),
            ("resourceAmount", field("orderResourceAmount")),
        ]),
        "paymentMethod": js::object([
            ("paymentType", Some(json!(if internal { "INTERNAL" } else { "ONCHAIN" }))),
            ("paymentAmount", field("paymentPaymentAmount")),
            ("signedTx", signed_tx),
        ]),
    });
    let need = if internal { Need::ApiKey } else { Need::Nothing };
    let mut data = ctx.graphql("tronsave_create_order", query!("order_create_mutation"), variables, need).await?;
    expect(&mut data, &["orders", "create"], "orders.create", "ORDER_CREATE_EMPTY")
}

pub async fn sell_manual(ctx: &Ctx, input: Value) -> Result<Value> {
    let (document, variables) = (query!("order_sell_manual_mutation"), json!({ "sellManualInput": input }));
    let mut data = ctx.graphql("tronsave_sell_order_manual", document, variables, Need::Signature).await?;
    expect(&mut data, &["orders", "sell"], "orders.sell", "ORDER_SELL_MANUAL_EMPTY")
}

pub async fn cancel(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = json!({ "orderId": input["orderId"] });
    let mut data =
        ctx.graphql("tronsave_cancel_order", query!("order_cancel_mutation"), variables, Need::Signature).await?;
    expect(&mut data, &["orders", "cancel"], "orders.cancel", "ORDER_CANCEL_EMPTY")
}

pub async fn update(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut data =
        ctx.graphql("tronsave_update_order", query!("order_update_mutation"), input, Need::Signature).await?;
    expect(&mut data, &["orders", "update"], "orders.update", "ORDER_UPDATE_EMPTY")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_transactions_may_be_json_text() {
        assert_eq!(signed_transaction(json!("{\"txID\":\"a\"}")).unwrap(), json!({"txID": "a"}));
        assert_eq!(signed_transaction(json!({"txID": "a"})).unwrap(), json!({"txID": "a"}));
        assert!(signed_transaction(json!("5")).is_err() && signed_transaction(json!("nope")).is_err());
    }
}
