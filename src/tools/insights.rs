//! Read models and small account actions on the TronSave GraphQL API: market overview, price table,
//! resources, suggestions, seller stats, auto-buy rules, notifications, flash unstake.
use super::{Ctx, Need, expect, fields, or_empty_list, or_empty_object, or_null, pick, query, with_defaults};
use crate::error::{AppError, Result};
use crate::js;
use serde_json::{Map, Value, json};

/// Limits of an auto-buy rule, as opposed to what it buys.
const RULE_OPTIONS: [&str; 5] =
    ["thresholdResourceAmount", "limitBudgetInSun", "limitInOrderCount", "startActiveAt", "endActiveAt"];

fn present(map: Map<String, Value>) -> Option<Value> {
    (!map.is_empty()).then_some(Value::Object(map))
}

pub async fn get_market_overview(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("market_overview_query");
    let mut data = ctx.graphql("tronsave_get_market_overview", document, json!({}), Need::Nothing).await?;
    Ok(json!({
        "resources": or_null(&mut data, &["market", "resources"]),
        "totalPool": or_null(&mut data, &["market", "totalPool"]),
        "apy": {
            "energy": or_null(&mut data, &["market", "energyApy"]),
            "bandwidth": or_null(&mut data, &["market", "bandwidthApy"]),
        },
    }))
}

pub async fn get_price_table(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut data = ctx.graphql("tronsave_get_price_table", query!("price_table_query"), input, Need::Nothing).await?;
    let mut table = js::take(&mut data, &["market", "resourcePriceTable"])
        .ok_or_else(|| AppError::new("No price table available for this resource.", 502, "PRICE_TABLE_EMPTY"))?;
    let mut field = |key: &str| table.get_mut(key).map(Value::take);
    let entries = [("durations", field("durations")), ("amounts", field("amounts")), ("prices", field("prices"))];
    Ok(js::object(entries))
}

pub async fn get_system_info(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("system_info_query");
    let mut data = ctx.graphql("tronsave_get_system_info", document, json!({}), Need::Nothing).await?;
    Ok(or_empty_object(&mut data, &["system"]))
}

pub async fn get_account_resources(ctx: &Ctx, input: Value) -> Result<Value> {
    let document = query!("account_resources_query");
    let mut data = ctx.graphql("tronsave_get_account_resources", document, input, Need::Nothing).await?;
    Ok(or_empty_object(&mut data, &["user"]))
}

pub async fn suggest_create_order(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut order_info = fields(input);
    let requester = order_info.shift_remove("requester");
    let options = order_info.shift_remove("options");
    let variables =
        js::object([("requester", requester), ("orderInfo", Some(Value::Object(order_info))), ("options", options)]);
    let document = query!("suggest_create_order_query");
    let mut data = ctx.graphql("tronsave_suggest_create_order", document, variables, Need::Nothing).await?;
    Ok(json!({ "suggestions": or_empty_list(&mut data, &["market", "suggestCreateOrder"]) }))
}

pub async fn list_extendable_receivers(ctx: &Ctx, input: Value) -> Result<Value> {
    let document = query!("extendable_receivers_query");
    let mut data = ctx.graphql("tronsave_list_extendable_receivers", document, input, Need::Nothing).await?;
    Ok(json!({ "receivers": or_empty_list(&mut data, &["market", "extendableReceivers"]) }))
}

pub async fn get_seller_stats(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = with_defaults(json!({ "timeFilterBy": "D30" }), input);
    let document = query!("seller_stats_query");
    let mut data = ctx.graphql("tronsave_get_seller_stats", document, variables, Need::Signature).await?;
    Ok(json!({
        "stats": or_null(&mut data, &["user", "stats"]),
        "chart": or_empty_list(&mut data, &["user", "chartSellers"]),
    }))
}

pub async fn list_delegations(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = with_defaults(json!({ "limit": 20 }), input);
    let document = query!("delegations_query");
    let mut data = ctx.graphql("tronsave_list_delegations", document, variables, Need::Signature).await?;
    Ok(json!({ "delegations": or_empty_list(&mut data, &["user", "delegates"]) }))
}

pub async fn list_auto_buy_settings(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut input = fields(input);
    let filter = input.shift_remove("filterBy");
    let mut variables = fields(with_defaults(json!({ "limit": 10 }), Value::Object(input)));
    if let Some(filter) = filter {
        variables.insert("filterBy".into(), json!([filter]));
    }
    let (document, variables) = (query!("auto_buy_settings_query"), Value::Object(variables));
    let mut data = ctx.graphql("tronsave_list_auto_buy_settings", document, variables, Need::Signature).await?;
    Ok(json!({ "settings": or_empty_list(&mut data, &["user", "autoBuySettings"]) }))
}

pub async fn create_auto_buy_setting(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut buy_info = fields(input);
    let options = pick(&mut buy_info, &RULE_OPTIONS);
    let variables = json!({ "buyInfo": buy_info, "options": options });
    let (document, need) = (query!("create_auto_buy_setting_mutation"), Need::SignatureAndApiKey);
    let mut data = ctx.graphql("tronsave_create_auto_buy_setting", document, variables, need).await?;
    let what = "users.createAutoBuySetting";
    expect(&mut data, &["users", "createAutoBuySetting"], what, "CREATE_AUTO_BUY_EMPTY")
}

pub async fn update_auto_buy_setting(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut buy_info = fields(input);
    let options = pick(&mut buy_info, &RULE_OPTIONS);
    let (id, is_active) = (buy_info.shift_remove("id"), buy_info.shift_remove("isActive"));
    let variables = js::object([
        ("id", id),
        ("isActive", is_active),
        ("buyInfo", present(buy_info)),
        ("options", present(options)),
    ]);
    let (document, need) = (query!("update_auto_buy_setting_mutation"), Need::SignatureAndApiKey);
    let mut data = ctx.graphql("tronsave_update_auto_buy_setting", document, variables, need).await?;
    let what = "users.updateAutoBuySetting";
    expect(&mut data, &["users", "updateAutoBuySetting"], what, "UPDATE_AUTO_BUY_EMPTY")
}

pub async fn list_notifications(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = with_defaults(json!({ "limit": 20 }), input);
    let document = query!("notifications_query");
    let mut data = ctx.graphql("tronsave_list_notifications", document, variables, Need::Signature).await?;
    let mut count = |path: &[&str]| js::take(&mut data, path).unwrap_or_else(|| json!(0));
    let total = count(&["user", "notifications", "total"]);
    let unread = count(&["user", "unreadNotificationCount", "count"]);
    let notifications = or_empty_list(&mut data, &["user", "notifications", "data"]);
    Ok(json!({ "total": total, "unreadCount": unread, "notifications": notifications }))
}

pub async fn mark_notifications_read(ctx: &Ctx, input: Value) -> Result<Value> {
    // Without an id, every notification is marked.
    let (document, variables, field) = match input["id"].as_str().filter(|id| !id.is_empty()) {
        Some(id) => (query!("mark_notification_read_mutation"), json!({ "id": id }), "markNotificationRead"),
        None => (query!("mark_all_notifications_read_mutation"), json!({}), "markAllNotificationsRead"),
    };
    let mut data = ctx.graphql("tronsave_mark_notifications_read", document, variables, Need::Signature).await?;
    expect(&mut data, &["users", field], "mark-read result", "MARK_READ_EMPTY")
}

pub async fn get_referral(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = with_defaults(json!({ "limit": 10 }), input);
    let mut data = ctx.graphql("tronsave_get_referral", query!("referral_query"), variables, Need::Signature).await?;
    Ok(or_empty_object(&mut data, &["user", "info"]))
}

pub async fn get_telegram_notify_setting(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("telegram_notify_query");
    let mut data = ctx.graphql("tronsave_get_telegram_notify_setting", document, json!({}), Need::Signature).await?;
    Ok(json!({ "setting": or_null(&mut data, &["user", "telegramNotifySetting"]) }))
}

pub async fn update_telegram_notify_setting(ctx: &Ctx, input: Value) -> Result<Value> {
    let (document, variables) = (query!("update_telegram_notify_mutation"), json!({ "data": input }));
    let mut data = ctx.graphql("tronsave_update_telegram_notify_setting", document, variables, Need::Signature).await?;
    let what = "users.updateTelegramNotifySetting";
    expect(&mut data, &["users", "updateTelegramNotifySetting"], what, "TELEGRAM_NOTIFY_EMPTY")
}

pub async fn get_agency_bot(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut data = ctx.graphql("tronsave_get_agency_bot", query!("agency_bot_query"), input, Need::Signature).await?;
    Ok(json!({ "bot": or_null(&mut data, &["user", "botAgency"]) }))
}

pub async fn list_internal_transactions(ctx: &Ctx, input: Value) -> Result<Value> {
    let variables = with_defaults(json!({ "limit": 20 }), input);
    let document = query!("internal_txs_query");
    let mut data = ctx.graphql("tronsave_list_internal_transactions", document, variables, Need::Signature).await?;
    Ok(json!({
        "balance": or_null(&mut data, &["user", "internalAcc", "balance"]),
        "depositAddress": or_null(&mut data, &["user", "internalAcc", "depositAddress"]),
        "transactions": or_empty_list(&mut data, &["user", "internalAcc", "internalTxs"]),
    }))
}

pub async fn get_flash_unstake_request(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("flash_unstake_request_query");
    let mut data = ctx.graphql("tronsave_get_flash_unstake_request", document, json!({}), Need::Signature).await?;
    Ok(json!({ "request": or_null(&mut data, &["user", "flashUnstakeRequest"]) }))
}

pub async fn list_flash_unstake_orders(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut page = fields(input);
    let kind = page.shift_remove("kind").unwrap_or_else(|| json!("available"));
    let document = match kind.as_str() {
        Some("completed") => query!("flash_unstake_orders_complete_query"),
        Some("ongoing") => query!("flash_unstake_orders_ongoing_query"),
        _ => query!("flash_unstake_orders_public_query"),
    };
    let variables = with_defaults(json!({ "limit": 10 }), Value::Object(page));
    let mut data = ctx.graphql("tronsave_list_flash_unstake_orders", document, variables, Need::Nothing).await?;
    let orders = ["completeOrders", "ongoingOrders", "publicOrders"]
        .iter()
        .find_map(|field| js::take(&mut data, &["flashUnstake", field]))
        .unwrap_or_else(|| json!([]));
    Ok(json!({ "kind": kind, "orders": orders }))
}

pub async fn estimate_flash_unstake(ctx: &Ctx, input: Value) -> Result<Value> {
    let document = query!("estimate_flash_unstake_query");
    let mut data = ctx.graphql("tronsave_estimate_flash_unstake", document, input, Need::Nothing).await?;
    js::take(&mut data, &["market", "estimateFlashUnstakePayout"]).ok_or_else(|| {
        let message = "No flash-unstake estimate for this address (nothing staked?).";
        AppError::new(message, 404, "FLASH_UNSTAKE_ESTIMATE_EMPTY").into()
    })
}

pub async fn bulk_create_internal_orders(ctx: &Ctx, input: Value) -> Result<Value> {
    let mut order_info = fields(input);
    let amount = order_info.shift_remove("paymentAmount");
    let variables = json!({ "orderInfo": order_info, "paymentMethod": { "paymentAmount": amount } });
    let (document, need) = (query!("bulk_create_internal_mutation"), Need::SignatureAndApiKey);
    let mut data = ctx.graphql("tronsave_bulk_create_internal_orders", document, variables, need).await?;
    expect(&mut data, &["orders", "bulkCreateInternal"], "orders.bulkCreateInternal", "BULK_CREATE_EMPTY")
}
