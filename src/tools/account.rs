//! Login, session, profile, auto-sell and API key tools.
use super::internal::mask_api_key;
use super::{Ctx, Need, expect, fields, or_empty_list, or_empty_object, query};
use crate::auth::Kind;
use crate::error::{AppError, Result};
use crate::{js, log};
use serde_json::{Value, json};

const PUBLIC_TOOLS: &str = "market reads, quotes, `tronsave_list_orders`, `tronsave_create_order` (onchain)";
const SIGNATURE_TOOLS: &str =
    "user profile/settings, order detail/update/cancel/manual-sell, auto-sell, api-key management";
const API_KEY_TOOLS: &str = "internal account, deposit address, extend request, `tronsave_create_order` (internal)";

pub async fn get_sign_message(ctx: &Ctx, _: Value) -> Result<Value> {
    let (message, timestamp) = ctx.app.create_sign_message().await?;
    Ok(json!({ "message": message, "timestamp": timestamp }))
}

pub async fn login(ctx: &Ctx, input: Value) -> Result<Value> {
    let session_id = ctx.session_id.as_deref().ok_or_else(|| {
        AppError::new(
            "Missing mcp-session-id. Login must run inside an initialized MCP session.",
            400,
            "MCP_SESSION_REQUIRED",
        )
        .retryable(false)
        .hint("Send `initialize` first and reuse the returned `mcp-session-id` header, or authenticate with an `Authorization: ApiKey <key>` header instead of logging in.")
    })?;
    let text = |key: &str| js::trim(input[key].as_str().unwrap_or_default());
    let by_wallet = !text("signature").is_empty();
    let claimed = Some(text("walletAddress")).filter(|address| !address.is_empty());
    let mode = if by_wallet { "signature" } else { "api-key" };
    log::info("MCP login called", || json!({ "loginMode": mode, "network": ctx.network.as_str() }));

    // Verified before anything is stored, so a rejected credential leaves no session behind.
    let found = if by_wallet {
        ctx.app.credentials_from_signature(text("signature"), claimed, ctx.network).await?
    } else {
        ctx.app.credentials_from_api_key(text("apiKey"), ctx.network).await?
    };
    let has_key = found.api_key.is_some();
    let session =
        ctx.app.create_login(session_id, ctx.network, found.api_key, found.signature, found.wallet.clone()).await?;
    let mut unlocked = vec![PUBLIC_TOOLS];
    unlocked.extend(by_wallet.then_some(SIGNATURE_TOOLS));
    unlocked.extend(has_key.then_some(API_KEY_TOOLS));
    Ok(js::object([
        ("sessionId", Some(json!(session.session_id))),
        ("authMode", Some(json!(mode))),
        ("walletAddress", found.wallet.map(|w| json!(w))),
        ("hasInternalApiKey", Some(json!(has_key))),
        ("expiresAt", Some(json!(js::iso_from_unix(session.expires_at)))),
        ("unlocked", Some(json!(unlocked.join("; ")))),
        ("warnings", (!found.warnings.is_empty()).then(|| json!(found.warnings))),
    ]))
}

pub async fn logout(ctx: &Ctx, _: Value) -> Result<Value> {
    if let Some(id) = &ctx.session_id {
        ctx.app.delete_login(id).await?;
    }
    Ok(json!({ "loggedOut": true }))
}

pub async fn get_session_status(ctx: &Ctx, _: Value) -> Result<Value> {
    let auth = &ctx.auth;
    let by_wallet = auth.wallet_signature().is_some();
    let mode = match (auth.authenticated(), by_wallet) {
        (false, _) => "none",
        (true, true) => "signature",
        (true, false) => "api-key",
    };
    let source = match auth.kind {
        _ if auth.oauth => "oauth",
        Kind::Session => "login",
        Kind::Anonymous => "none",
        Kind::ApiKey | Kind::Signature => "header",
    };
    let mut available = vec![PUBLIC_TOOLS];
    available.extend(by_wallet.then_some(SIGNATURE_TOOLS));
    available.extend((mode == "api-key" || auth.api_key.is_some()).then_some(API_KEY_TOOLS));
    Ok(js::object([
        ("authenticated", Some(json!(auth.authenticated()))),
        ("authMode", Some(json!(mode))),
        ("source", Some(json!(source))),
        ("network", Some(json!(ctx.network.as_str()))),
        ("walletAddress", Some(json!(auth.wallet))),
        ("hasInternalApiKey", Some(json!(auth.api_key.is_some()))),
        ("expiresAt", Some(json!(auth.session_expires_at.map(js::iso_from_unix)))),
        ("headerAuthError", auth.rejected.as_ref().map(|(code, message)| json!({ "code": code, "message": message }))),
        ("availableNow", Some(json!(available))),
    ]))
}

pub async fn get_user_info(ctx: &Ctx, _: Value) -> Result<Value> {
    let mut data = ctx.graphql("tronsave_get_user_info", query!("user_info_query"), json!({}), Need::Signature).await?;
    let mut user = fields(or_empty_object(&mut data, &["user"]));
    // TronSave calls the field `internalAcc`; the tool exposes a readable name.
    let mut account = user.shift_remove("internalAcc").unwrap_or_default();
    mask_api_key(&mut account);
    user.shift_remove("internalAccount");
    user.insert("internalAccount".into(), account);
    Ok(Value::Object(user))
}

pub async fn get_user_auto_setting(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("user_auto_setting_query");
    let mut data = ctx.graphql("tronsave_get_user_auto_setting", document, json!({}), Need::Signature).await?;
    Ok(or_empty_object(&mut data, &["user", "autoSettings"]))
}

pub async fn get_user_permissions(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("user_permissions_query");
    let mut data = ctx.graphql("tronsave_get_user_permissions", document, json!({}), Need::Signature).await?;
    Ok(json!({ "permitOperations": or_empty_list(&mut data, &["user", "autoSettings", "permitOperations"]) }))
}

pub async fn register_auto_sell(ctx: &Ctx, input: Value) -> Result<Value> {
    let document = query!("register_auto_sell_mutation");
    let mut data = ctx.graphql("tronsave_register_auto_sell", document, input, Need::Signature).await?;
    expect(&mut data, &["users", "registerAutoSell"], "users.registerAutoSell", "REGISTER_AUTO_SELL_EMPTY")
}

pub async fn update_auto_sell_setting(ctx: &Ctx, input: Value) -> Result<Value> {
    let document = query!("update_auto_sell_setting_mutation");
    let mut data = ctx.graphql("tronsave_update_auto_sell_setting", document, input, Need::Signature).await?;
    let what = "users.updateAutoSellSetting";
    expect(&mut data, &["users", "updateAutoSellSetting"], what, "UPDATE_AUTO_SELL_SETTING_EMPTY")
}

pub async fn generate_api_key(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("generate_api_key_mutation");
    let mut data = ctx.graphql("tronsave_generate_api_key", document, json!({}), Need::Signature).await?;
    expect(&mut data, &["users", "generateApiKey"], "users.generateApiKey", "GENERATE_API_KEY_EMPTY")
}

pub async fn revoke_api_key(ctx: &Ctx, _: Value) -> Result<Value> {
    let document = query!("revoke_api_key_mutation");
    let mut data = ctx.graphql("tronsave_revoke_api_key", document, json!({}), Need::Signature).await?;
    let result = expect(&mut data, &["users", "revokeApiKey"], "users.revokeApiKey", "REVOKE_API_KEY_EMPTY")?;
    if let (Some(key), Value::Bool(true)) = (&ctx.auth.api_key, &result["success"]) {
        // The key is gone at TronSave, and that is the answer. The cached check expires by itself.
        if let Err(e) = ctx.app.forget_api_key(key, ctx.network).await {
            log::warn("Revoked API key stays cached until it expires", || json!({ "error": e.to_string() }));
        }
    }
    Ok(result)
}

pub async fn delete_auto_buy_setting(ctx: &Ctx, input: Value) -> Result<Value> {
    let (document, variables) = (query!("delete_auto_buy_setting_mutation"), json!({ "id": input["id"] }));
    let need = Need::SignatureAndApiKey;
    let mut data = ctx.graphql("tronsave_delete_auto_buy_setting", document, variables, need).await?;
    let what = "users.deleteAutoBuySetting";
    expect(&mut data, &["users", "deleteAutoBuySetting"], what, "DELETE_AUTO_BUY_SETTING_EMPTY")
}
