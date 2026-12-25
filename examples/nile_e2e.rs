//! Full end-to-end check against TronSave TESTNET (Nile) with a real test wallet.
//!
//!     TRONSAVE_TESTNET_PRIVATE_KEY=<nile-only key> BASE=http://127.0.0.1:3000/testnet/mcp \
//!       cargo run --release --example nile_e2e
//!
//! Add `WRITE=1` to run the steps that change state (deposit, orders, auto-buy rule). They spend
//! about 100 Nile TRX; `DEPOSIT_TRX` (default 60) must cover the orders and the 20 TRX auto-buy
//! budget. Refuses to run against anything but a testnet endpoint. Prints one line per step and
//! writes `testnet-e2e-report.json` without secrets. `STATELESS=1` speaks MCP 2026-07-28 instead of an
//! older version. Never use a wallet that holds mainnet funds.
mod client;

use client::{Http, Result, Session};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tronsave_mcp::{
    app::App,
    config::{Config, Network},
    crypto, js, signature,
};

const ENERGY: &str = "ENERGY";
const UNKNOWN_ID: &str = "000000000000000000000000";

struct Report {
    write: bool,
    results: Vec<Value>,
}

impl Report {
    async fn step(&mut self, name: &str, check: impl Future<Output = Result<Value>>) -> Option<Value> {
        let started = Instant::now();
        let outcome = check.await;
        let ms = started.elapsed().as_millis() as u64;
        match outcome {
            Ok(value) => {
                println!("PASS  {name}  {}", js::head(&js::stringify(&value), 200));
                self.results.push(json!({ "step": name, "status": "PASS", "ms": ms, "value": value }));
                Some(value)
            }
            Err(e) => {
                println!("FAIL  {name}  {}", js::head(&e.to_string(), 400));
                self.results.push(json!({ "step": name, "status": "FAIL", "ms": ms, "error": e.to_string() }));
                None
            }
        }
    }

    /// A step that changes state on testnet.
    async fn write(&mut self, name: &str, check: impl Future<Output = Result<Value>>) -> Option<Value> {
        if self.write {
            return self.step(name, check).await;
        }
        println!("SKIP  {name} (set WRITE=1)");
        self.results.push(json!({ "step": name, "status": "SKIP" }));
        None
    }
}

fn ensure(ok: bool, problem: impl std::fmt::Display) -> Result<()> {
    if ok { Ok(()) } else { Err(problem.to_string().into()) }
}

fn length(value: &Value) -> usize {
    value.as_array().map_or(0, Vec::len)
}

fn sun(value: &Value) -> f64 {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).unwrap_or(0.0)
}

/// The Nile full node, for payments the wallet signs itself.
struct Chain<'a> {
    http: &'a Http,
    key: &'a [u8],
}

impl Chain<'_> {
    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        Ok(self.http.send("POST", &format!("https://nile.trongrid.io/wallet/{method}"), &[], Some(&body)).await?.body)
    }

    /// Builds and signs a TRX transfer without broadcasting it.
    async fn signed_transfer(&self, to: &str, amount: u64) -> Result<Value> {
        let hex = |address: &str| bs58::decode(address).with_check(Some(0x41)).into_vec().map(|b| crypto::hex(&b));
        let owner = hex(&signature::wallet_address(self.key).ok_or("bad key")?)?;
        let request = json!({ "owner_address": owner, "to_address": hex(to)?, "amount": amount });
        let mut transaction = self.call("createtransaction", request).await?;
        let raw = transaction["raw_data_hex"].as_str().and_then(crypto::unhex).ok_or(transaction.to_string())?;
        let id = crypto::sha256(&raw);
        ensure(transaction["txID"] == crypto::hex(&id), "the node returned a different transaction")?;
        let signature = signature::sign_digest(&id, self.key).ok_or("bad key")?;
        transaction["signature"] = json!([signature]);
        Ok(transaction)
    }

    async fn pay(&self, to: &str, amount: u64) -> Result<Value> {
        let transaction = self.signed_transfer(to, amount).await?;
        let id = transaction["txID"].clone();
        let sent = self.call("broadcasttransaction", transaction).await?;
        ensure(sent["result"] == true, &sent)?;
        Ok(id)
    }
}

/// The wallet's internal API key, read from TronSave directly: the server under test only ever
/// shows it masked.
async fn internal_api_key(key: &[u8]) -> Option<String> {
    let settings = HashMap::from([("REDIS_URL".to_owned(), "memory".to_owned())]);
    let app = App::new(Config::parse(&settings, true).ok()?).ok()?;
    let (message, timestamp) = app.create_sign_message().await.ok()?;
    let token = format!("{}_{timestamp}", signature::sign_message(&message, key)?);
    app.credentials_from_signature(&token, None, Network::Testnet).await.ok()?.api_key
}

#[tokio::main]
async fn main() -> Result<()> {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let base = env("BASE").unwrap_or_else(|| "http://127.0.0.1:3000/testnet/mcp".into());
    ensure(base.contains("/testnet/"), format!("refusing to run: BASE must be a testnet endpoint (got {base})"))?;
    let key =
        env("TRONSAVE_TESTNET_PRIVATE_KEY").ok_or("TRONSAVE_TESTNET_PRIVATE_KEY is required (a Nile-only wallet)")?;
    let key = crypto::unhex(key.trim_start_matches("0x")).ok_or("the private key is not hex")?;
    let wallet = signature::wallet_address(&key).ok_or("the private key is not valid")?;
    let deposit_trx: u64 = env("DEPOSIT_TRX").and_then(|v| v.parse().ok()).unwrap_or(60);
    let mut r = Report { write: env("WRITE").as_deref() == Some("1"), results: vec![] };
    println!("Testnet e2e against {base}, wallet {wallet}, WRITE={}\n", r.write);

    let http = Http::new();
    let chain = Chain { http: &http, key: &key };
    let w = wallet.as_str();
    let none = || json!({});

    // A. Protocol and public tools
    let anon = Session::open(&http, &base, None).await?;
    r.step("A1 initialize returns instructions", async {
        let text = anon.server["instructions"].as_str().unwrap_or_default();
        ensure(text.contains("tronsave_get_session_status"), "no instructions")?;
        Ok(json!({ "name": anon.server["serverInfo"]["name"], "version": anon.server["serverInfo"]["version"] }))
    })
    .await;
    r.step("A2 tools/list has 53 tools with output schemas", async {
        let body = anon.rpc("tools/list", none()).await?.body;
        let tools = body["result"]["tools"].as_array().ok_or("no tools")?;
        ensure(tools.len() == 53 && tools.iter().all(|t| t["outputSchema"].is_object()), tools.len())?;
        Ok(json!(tools.len()))
    })
    .await;
    r.step("A3 session status (anonymous)", anon.tool("tronsave_get_session_status", none())).await;
    let price = json!({ "resourceType": ENERGY, "buyAmount": 65000, "durationSec": 3600 });
    let min_price = r.step("A4 get_min_price", anon.tool("tronsave_get_min_price", price)).await.unwrap_or_default();
    r.step("A5 list_order_books", async {
        let d = anon.tool("tronsave_list_order_books", json!({ "resourceType": ENERGY })).await?;
        Ok(json!({ "levels": length(&d["orderBook"]), "first": d["orderBook"][0] }))
    })
    .await;
    let quote = json!({ "receiver": w, "buyResourceAmount": 65000, "durationSec": 3600 });
    let estimate = r
        .step("A6 estimate_buy_resource 65k ENERGY 1h", anon.tool("tronsave_estimate_buy_resource", quote.clone()))
        .await
        .unwrap_or_default();
    r.step("A7 list_orders (public)", async {
        Ok(json!({ "count": length(&anon.tool("tronsave_list_orders", json!({ "limit": 5 })).await?["orders"]) }))
    })
    .await;
    let args = json!({ "receiver": w, "resourceType": ENERGY });
    r.step("A8 list_extendable_delegates", anon.tool("tronsave_list_extendable_delegates", args)).await;
    let gated = anon.refused("tronsave_get_internal_account", none(), "SESSION_REQUIRED");
    r.step("A9 gated tool without login", gated).await;
    r.step("A10 invalid receiver is rejected by the schema", async {
        match anon.try_tool("tronsave_estimate_buy_resource", json!({ "receiver": "not-an-address" })).await? {
            Err(f) if f.message().contains("Input validation") => Ok(json!("rejected")),
            other => Err(format!("{other:?}").into()),
        }
    })
    .await;

    // B. Wallet signature login
    let signed = Session::open(&http, &base, None).await?;
    r.step("B1 signature login", async {
        let d = signed.login(&key).await?;
        ensure(d["walletAddress"] == w, &d["walletAddress"])?;
        Ok(json!({ "authMode": d["authMode"], "hasInternalApiKey": d["hasInternalApiKey"], "warnings": d["warnings"] }))
    })
    .await;
    r.step("B2 expired signature is refused", async {
        let old = js::now_unix() - 3 * 86_400;
        let token = format!("{}_{old}", signature::sign_message(&old.to_string(), &key).ok_or("bad key")?);
        let session = Session::open(&http, &base, None).await?;
        session.refused("tronsave_login", json!({ "signature": token }), "SIGNATURE_EXPIRED").await
    })
    .await;
    let api_key = internal_api_key(&key).await.ok_or("the wallet has no internal API key")?;
    r.step("B3 get_user_info masks the API key", async {
        let d = signed.tool("tronsave_get_user_info", none()).await?;
        ensure(!d.to_string().contains(&api_key), "raw API key in the output")?;
        Ok(json!({ "address": d["address"], "balance": d["balance"], "internal": d["internalAccount"]["balance"] }))
    })
    .await;
    r.step("B4 get_user_permissions", signed.tool("tronsave_get_user_permissions", none())).await;
    r.step("B5 get_user_auto_setting", signed.tool("tronsave_get_user_auto_setting", none())).await;
    r.step("B6 list_orders isOnlyMyOrder", async {
        let d = signed.tool("tronsave_list_orders", json!({ "isOnlyMyOrder": true, "limit": 5 })).await?;
        Ok(json!({ "count": length(&d["orders"]) }))
    })
    .await;

    // C. API key and internal balance
    let keyed = Session::open(&http, &base, Some(format!("ApiKey {api_key}"))).await?;
    let balance = async || keyed.tool("tronsave_get_internal_account", none()).await.map(|d| sun(&d["balance"]));
    r.step("C1 get_internal_account with an API key header", async { Ok(json!({ "balanceSun": balance().await? })) })
        .await;
    let args = json!({ "amountTrx": deposit_trx });
    let deposit =
        r.step("C2 get_deposit_address", keyed.tool("tronsave_get_deposit_address", args)).await.unwrap_or_default();
    r.write(&format!("C3 deposit {deposit_trx} TRX and wait for the internal balance"), async {
        let before = balance().await?;
        let id = chain.pay(deposit["depositAddress"].as_str().ok_or("no address")?, deposit_trx * 1_000_000).await?;
        for _ in 0..24 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let now = balance().await?;
            if now > before {
                return Ok(json!({ "txid": id, "before": before, "now": now }));
            }
        }
        Err("the balance did not increase within 2 minutes".into())
    })
    .await;

    // D. Orders
    let order = |method: &str, quote: &Value| {
        json!({
            "orderResourceType": ENERGY, "orderReceiver": w, "orderUnitPrice": quote["unitPrice"],
            "orderDurationSec": quote["durationSec"], "orderResourceAmount": 65000, "paymentMethod": method,
            "paymentPaymentAmount": sun(&quote["estimateTrx"]).ceil(),
        })
    };
    let created = r
        .write("D1 create_order from the internal balance", async {
            Ok(keyed.tool("tronsave_create_order", order("internal", &estimate)).await?["data"].take())
        })
        .await;
    if let Some(id) = created.as_ref().and_then(|d| d["orderId"].as_str()) {
        r.step("D2 get_order", signed.tool("tronsave_get_order", json!({ "id": id }))).await;
        // Testnet sellers usually fill an order within seconds; a filled one can neither be
        // re-priced nor cancelled, and TronSave says so.
        let or_filled = async |name: &str, arguments: Value, code: &str| match signed.try_tool(name, arguments).await? {
            Ok(done) => Ok(done),
            Err(f) if f.message().contains(code) => Ok(json!({ "rejected": code })),
            Err(f) => Err(f.0.to_string().into()),
        };
        let update = json!({ "orderId": id, "newPrice": sun(&estimate["unitPrice"]) + 5.0 });
        r.write("D3 update_order", or_filled("tronsave_update_order", update, "ORDER_CAN_NOT_UPDATE")).await;
        for name in ["D4 cancel_order", "D5 cancel_order again"] {
            let cancel = json!({ "orderId": id });
            r.write(name, or_filled("tronsave_cancel_order", cancel, "ORDER_CAN_NOT_CANCEL")).await;
        }
    }
    r.write("D6 create_order paid on-chain by the wallet", async {
        let fresh = anon.tool("tronsave_estimate_buy_resource", quote.clone()).await?;
        let mut order = order("onchain", &fresh);
        let to = fresh["systemDepositAddress"].as_str().ok_or("no system address")?;
        order["paymentSignedTx"] = chain.signed_transfer(to, sun(&fresh["estimateTrx"]).ceil() as u64).await?;
        Ok(anon.tool("tronsave_create_order", order).await?["data"].take())
    })
    .await;
    let cancel = keyed.refused("tronsave_cancel_order", json!({ "orderId": UNKNOWN_ID }), "INVALID_SESSION_TYPE");
    r.step("D7 an API key alone cannot cancel orders", cancel).await;

    // F. Market insight
    r.step("F1 get_market_overview", async {
        let d = anon.tool("tronsave_get_market_overview", none()).await?;
        ensure(d["resources"]["totalAvailableEnergy"].is_number(), "no energy total")?;
        Ok(json!({ "energy": d["resources"]["totalAvailableEnergy"], "apy": d["apy"] }))
    })
    .await;
    r.step("F2 get_price_table", async {
        let d = anon.tool("tronsave_get_price_table", json!({ "resourceType": ENERGY })).await?;
        let shape = (length(&d["amounts"]), length(&d["durations"]));
        ensure((length(&d["prices"]), length(&d["prices"][0])) == shape, "grid shape")?;
        Ok(json!({ "amounts": shape.0, "durations": shape.1 }))
    })
    .await;
    r.step("F3 get_system_info", async {
        let d = anon.tool("tronsave_get_system_info", none()).await?;
        ensure(d["systemDepositAddress"].is_string(), "no deposit address")?;
        Ok(json!({ "minBuyEnergy": d["minBuyEnergyAmount"] }))
    })
    .await;
    r.step("F4 get_account_resources", async {
        let d = anon.tool("tronsave_get_account_resources", json!({ "address": w })).await?;
        ensure(d["address"] == w, &d["address"])?;
        Ok(json!({ "balance": d["balance"] }))
    })
    .await;
    r.step("F5 suggest_create_order", async {
        let args = json!({ "resourceType": ENERGY, "receiver": w, "resourceAmount": 65000, "durationSec": 3600, "unitPrice": 80 });
        let d = anon.tool("tronsave_suggest_create_order", args).await?;
        ensure(length(&d["suggestions"]) > 0, "no suggestion")?;
        Ok(json!({ "type": d["suggestions"][0]["suggestCreateType"], "payout": d["suggestions"][0]["payout"] }))
    })
    .await;
    r.step("F6 list_extendable_receivers", async {
        let d = anon.tool("tronsave_list_extendable_receivers", json!({ "requester": w })).await?;
        Ok(json!({ "count": length(&d["receivers"]) }))
    })
    .await;

    // G. Wallet insight
    r.step("G1 get_seller_stats", async {
        let args = json!({ "resourceType": ENERGY, "timeFilterBy": "D7" });
        let d = signed.tool("tronsave_get_seller_stats", args).await?;
        Ok(json!({ "hasStats": !d["stats"].is_null(), "days": length(&d["chart"]) }))
    })
    .await;
    for (name, tool, field) in [
        ("G2 list_delegations", "tronsave_list_delegations", "delegations"),
        ("G3 list_auto_buy_settings", "tronsave_list_auto_buy_settings", "settings"),
        ("G4 list_notifications", "tronsave_list_notifications", "notifications"),
        ("I5 list_internal_transactions", "tronsave_list_internal_transactions", "transactions"),
    ] {
        r.step(name, async { Ok(json!({ "count": length(&signed.tool(tool, json!({ "limit": 5 })).await?[field]) })) })
            .await;
    }
    r.write("G5 mark_notifications_read", signed.tool("tronsave_mark_notifications_read", none())).await;
    let denied = anon.refused("tronsave_get_seller_stats", json!({ "resourceType": ENERGY }), "SESSION_REQUIRED");
    r.step("G6 wallet tools need a login", denied).await;
    let denied = keyed.refused("tronsave_list_delegations", none(), "INVALID_SESSION_TYPE");
    r.step("G7 wallet tools refuse an API key", denied).await;
    r.write("G8 auto-buy rule: create, list, pause, delete", async {
        let own_rules = async || -> Result<Vec<Value>> {
            let mut d = signed.tool("tronsave_list_auto_buy_settings", json!({ "limit": 10 })).await?;
            let Value::Array(mut rules) = d["settings"].take() else { return Ok(vec![]) };
            rules.retain(|rule| rule["receiver"] == w);
            Ok(rules)
        };
        let delete = async |rule: &Value| signed.tool("tronsave_delete_auto_buy_setting", json!({ "id": rule["id"] })).await;
        // A receiver may hold one active rule: clear leftovers of earlier runs.
        for rule in own_rules().await? {
            delete(&rule).await?;
        }
        let price = sun(&min_price["minPrice"]).max(1.0).ceil();
        let rule = json!({
            "resourceType": ENERGY, "receiver": w, "unitPrice": js::f64_text(price), "durationSec": 3600,
            "resourceAmount": 65000, "thresholdResourceAmount": 100_000, "limitBudgetInSun": "20000000", "limitInOrderCount": 1,
        });
        signed.tool("tronsave_create_auto_buy_setting", rule).await?;
        let rule = own_rules().await?.pop().ok_or("the new rule is not listed")?;
        let paused = signed.tool("tronsave_update_auto_buy_setting", json!({ "id": rule["id"], "isActive": false })).await;
        delete(&rule).await?;
        Ok(json!({ "active": paused?["data"]["isActive"] }))
    })
    .await;

    // I. Referral, alerts, flash unstake, bulk orders
    r.step("I1 get_referral", async {
        Ok(json!({ "total": signed.tool("tronsave_get_referral", json!({ "limit": 5 })).await?["totalRef"] }))
    })
    .await;
    r.step("I2 get_telegram_notify_setting", signed.tool("tronsave_get_telegram_notify_setting", none())).await;
    let or_rejected =
        async |session: &Session<'_>, name: &str, arguments: Value| match session.try_tool(name, arguments).await? {
            Ok(d) => Ok(json!({ "message": d["message"], "orderId": d["orderId"] })),
            Err(f) if f.0["retryable"] != true => Ok(json!({ "rejected": js::head(f.message(), 160) })),
            Err(f) => Err(f.0.to_string().into()),
        };
    let off = |value: u32| json!({ "isEnabled": false, "value": value });
    let alerts = json!({ "buyerFilter": {
        "isEnabled": false, "reclaimAlertTime": off(3600), "lowResourceAlertEnergy": off(10000), "lowResourceAlertBandwidth": off(500),
    } });
    r.write(
        "I3 update_telegram_notify_setting",
        or_rejected(&signed, "tronsave_update_telegram_notify_setting", alerts),
    )
    .await;
    r.step("I4 get_agency_bot", signed.tool("tronsave_get_agency_bot", none())).await;
    r.step("I6 get_flash_unstake_request", signed.tool("tronsave_get_flash_unstake_request", none())).await;
    for kind in ["available", "ongoing", "completed"] {
        r.step(&format!("I7 list_flash_unstake_orders {kind}"), async {
            let d = anon.tool("tronsave_list_flash_unstake_orders", json!({ "kind": kind, "limit": 3 })).await?;
            Ok(json!({ "count": length(&d["orders"]) }))
        })
        .await;
    }
    r.step(
        "I8 estimate_flash_unstake",
        or_rejected(&anon, "tronsave_estimate_flash_unstake", json!({ "requester": w })),
    )
    .await;
    let bulk = json!({
        "resourceType": ENERGY, "receivers": [w, "TATT1UzHRikft98bRFqApFTsaSw73ycfoS"], "unitPrice": 99,
        "durationSec": 3600, "resourceAmount": 64000, "paymentAmount": 12_672_000,
    });
    r.write("I9 bulk_create_internal_orders", or_rejected(&signed, "tronsave_bulk_create_internal_orders", bulk)).await;

    // H. Internal REST tools
    r.step("H1 internal_order_book", async {
        let d = keyed.tool("tronsave_internal_order_book", json!({ "resourceType": ENERGY })).await?;
        Ok(json!({ "levels": length(&d["data"]) }))
    })
    .await;
    r.step("H2 internal_order_estimate", async {
        let args = json!({ "resourceType": ENERGY, "resourceAmount": 65000, "durationSec": 3600, "receiver": w });
        let d = keyed.tool("tronsave_internal_order_estimate", args).await?;
        ensure(sun(&d["estimateTrx"]) > 0.0, "no estimate")?;
        Ok(d)
    })
    .await;
    r.step("H3 internal_order_history", async {
        let d = keyed.tool("tronsave_internal_order_history", json!({ "page": 0, "pageSize": 5 })).await?;
        Ok(json!({ "count": length(&d["data"]), "total": d["total"] }))
    })
    .await;
    r.step("H4 internal_order_details of an unknown order", async {
        match keyed.try_tool("tronsave_internal_order_details", json!({ "orderId": UNKNOWN_ID })).await? {
            Err(f) if f.0.to_string().contains("ORDER_NOT_FOUND") => Ok(json!("ORDER_NOT_FOUND")),
            other => Err(format!("{other:?}").into()),
        }
    })
    .await;
    r.step("H5 internal_extend_delegates", async {
        let args = json!({ "receiver": w, "extendTo": js::now_unix() + 86_400, "resourceType": ENERGY });
        let d = keyed.tool("tronsave_internal_extend_delegates", args).await?;
        Ok(json!({ "delegates": length(&d["extendData"]), "able": d["isAbleToExtend"] }))
    })
    .await;
    let buy = json!({ "resourceType": ENERGY, "resourceAmount": 65000, "durationSec": 3600, "receiver": w, "unitPrice": "SLOW" });
    r.write("H6 internal_order_create", or_rejected(&keyed, "tronsave_internal_order_create", buy)).await;

    // E. Session lifecycle
    r.step("E1 logout clears the login", async {
        signed.tool("tronsave_logout", none()).await?;
        let status = signed.tool("tronsave_get_session_status", none()).await?;
        ensure(status["authenticated"] == false, "still authenticated")?;
        Ok(json!("none"))
    })
    .await;
    r.step("E2 a closed session is gone", async {
        if anon.is_stateless() {
            return Ok(json!("no session to close"));
        }
        let closed = anon.close().await?;
        let after = anon.rpc("tools/list", none()).await?.status;
        ensure((closed, after) == (200, 404), format!("{closed}/{after}"))?;
        Ok(json!("ok"))
    })
    .await;

    let count = |status: &str| r.results.iter().filter(|s| s["status"] == status).count();
    let (pass, fail, skip) = (count("PASS"), count("FAIL"), count("SKIP"));
    let report = json!({ "base": base, "wallet": wallet, "write": r.write, "pass": pass, "fail": fail, "skip": skip, "results": r.results });
    std::fs::write("testnet-e2e-report.json", serde_json::to_string_pretty(&report)?)?;
    println!("\n{pass} passed, {fail} failed, {skip} skipped (testnet-e2e-report.json)");
    ensure(fail == 0, "some steps failed")
}
