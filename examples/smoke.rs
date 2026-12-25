//! Quick check of a running server with a throwaway wallet: no funds, nothing written to TronSave.
//!
//!     BASE=http://127.0.0.1:3000/mcp cargo run --example smoke
mod client;

use client::{Http, Result, Session};
use serde_json::json;
use tronsave_mcp::{crypto, js, signature};

fn ensure(ok: bool, what: &str) -> Result<()> {
    println!("{}  {what}", if ok { "PASS" } else { "FAIL" });
    if ok { Ok(()) } else { Err(what.into()) }
}

#[tokio::main]
async fn main() -> Result<()> {
    let base = std::env::var("BASE").unwrap_or_else(|_| "http://127.0.0.1:3000/mcp".into());
    let http = Http::new();
    let session = Session::open(&http, &base, None).await?;
    println!("{base}: {} {}", session.server["serverInfo"]["name"], session.server["serverInfo"]["version"]);
    ensure(session.server["instructions"].is_string(), "initialize returns instructions")?;
    let tools = session.rpc("tools/list", json!({})).await?;
    ensure(tools.body["result"]["tools"].as_array().is_some_and(|t| t.len() == 53), "tools/list has 53 tools")?;
    let status = session.tool("tronsave_get_session_status", json!({})).await?;
    ensure(status["authenticated"] == false, "a new session is anonymous")?;
    session.refused("tronsave_get_user_info", json!({}), "SESSION_REQUIRED").await?;
    ensure(true, "wallet tools need a login")?;
    let price = json!({ "resourceType": "ENERGY", "buyAmount": 65000, "durationSec": 3600 });
    let price = session.tool("tronsave_get_min_price", price).await?;
    ensure(price["minPrice"].as_f64().is_some_and(|p| p > 0.0), &format!("live price: {} SUN", price["minPrice"]))?;

    let key = crypto::random::<32>();
    let login = session.login(&key).await?;
    ensure(login["walletAddress"] == signature::wallet_address(&key).ok_or("key")?.as_str(), "wallet login")?;
    let old = js::now_unix() - 3 * 86_400;
    let token = format!("{}_{old}", signature::sign_message(&old.to_string(), &key).ok_or("key")?);
    session.refused("tronsave_login", json!({ "signature": token }), "SIGNATURE_EXPIRED").await?;
    ensure(true, "an old signature is refused")?;

    let closed = session.close().await?;
    let after = session.rpc("tools/list", json!({})).await?.status;
    ensure((closed, after) == (200, 404), "a closed session is gone")
}
