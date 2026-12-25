//! Replays a conversation of about 500 HTTP requests and compares every status, header, body and
//! upstream call with the recording. The recording was made with the TypeScript server (1.5.2), so
//! it pins the public contract: URLs, MCP messages, tool schemas, error texts, OAuth.
//!
//! After an intended change, run `UPDATE_REPLAY=1 cargo test --test replay` and review the diff of
//! `tests/fixtures/replay.json`.
mod common;

use common::{Answer, Call, Harness, WALLET_KEY};
use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use tronsave_mcp::signature::sign_message;
use tronsave_mcp::{crypto, js};

const FIXTURE: &str = "tests/fixtures/replay.json";
/// Longer bodies are recorded as a hash.
const INLINE_LIMIT: usize = 6000;

fn answer(rules: &Value, call: &Call) -> Answer {
    let has =
        |rule: &Value| rule["has"].as_array().into_iter().flatten().all(|s| call.body.contains(s.as_str().unwrap()));
    let rule = if call.host.contains("dashboard") {
        static OPERATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:query|mutation)\s+(\w+)").unwrap());
        let operation = OPERATION.captures(&call.body).map(|c| c[1].to_owned()).unwrap_or_default();
        rules["graphql"].as_array().unwrap().iter().find(|r| r["op"] == operation.as_str() && has(r))
    } else {
        let path = call.path.split('?').next().unwrap();
        rules["rest"].as_array().unwrap().iter().find(|r| {
            let wanted = r["path"].as_str().unwrap();
            let same_path = if r["prefix"] == true { path.starts_with(wanted) } else { path == wanted };
            let key = r["apikey"].as_str();
            let same_key = key.is_none() || key == call.headers.get("apikey").map(String::as_str);
            r["method"] == call.method.as_str() && same_path && same_key && has(r)
        })
    };
    let Some(rule) = rule else { return Answer::json(599, format!("no rule {}", js::head(&call.body, 80))) };
    let body = rule["raw"].as_str().map_or_else(|| js::stringify(&rule["body"]), str::to_owned);
    Answer::json(rule["status"].as_u64().unwrap() as u16, body)
}

fn sign(message: &str, timestamp: i64) -> String {
    format!("{}_{timestamp}", sign_message(message, &WALLET_KEY).unwrap())
}

/// Values for `${…}` in the scenario.
fn token(name: &str, saved: &mut HashMap<String, String>) -> String {
    let now = js::now_unix();
    match name {
        "sig:hex" => sign(&crypto::hex(now.to_string().as_bytes()), now),
        "sig:raw" => sign(&now.to_string(), now),
        "sig:old" => sign(&(now - 3 * 86_400).to_string(), now - 3 * 86_400),
        "sig:future" => sign(&(now + 4000).to_string(), now + 4000),
        "sig:broken" => format!("0x{}_{now}", "12".repeat(65)),
        "sig:ms" => sign(&js::now_ms().to_string(), js::now_ms() as i64),
        "sig:hexsplit" => {
            let token = token("sig:hex", saved);
            let (signature, timestamp) = token.split_once('_').unwrap();
            saved.insert("sigts".into(), timestamp.into());
            signature.to_owned()
        }
        _ => saved.get(name).cloned().unwrap_or_else(|| "<unset>".into()),
    }
}

fn substitute(text: &str, saved: &mut HashMap<String, String>) -> String {
    let mut out = text.to_owned();
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([\w:]+)\}").unwrap());
    for found in NAME.captures_iter(text) {
        out = out.replacen(&found[0], &token(&found[1], saved), 1);
    }
    out
}

/// Replaces values that differ between runs.
struct Normalizer {
    patterns: Vec<(Regex, &'static str)>,
    iso: Regex,
    timestamp: Regex,
    wallet: Regex,
}

impl Normalizer {
    fn new() -> Self {
        Normalizer {
            iso: Regex::new(r"(20\d\d-\d\d-\d\d)T[\d:.]+Z").unwrap(),
            timestamp: Regex::new(r"\b\d{13}\b|\b\d{10}\b").unwrap(),
            wallet: Regex::new(r#"(walletAddress|myAddress)(\\*)":(\\*)"T\w{33}"#).unwrap(),
            patterns: [
                (r"0x[0-9a-f]{130}(_\d+)?", "<sig>"),
                (r"\b[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\b", "<uuid>"),
                (r"tsv_(at|rt)_[\w-]{43}", "tsv_${1}_<tok>"),
                (r"\b(3[0-9]){10}\b", "<hexts>"),
                (r#"("client_secret":")[0-9a-f]{64}"#, "${1}<secret>"),
                (r#"(code=|name="request_id" value="|request_id=)[\w-]{43}"#, "${1}<opaque>"),
                (r#"nonce(-|=")[A-Za-z0-9+/]{22}=="#, "nonce${1}<nonce>"),
                (r"reset=\d+", "reset=N"),
            ]
            .map(|(pattern, with)| (Regex::new(pattern).unwrap(), with))
            .into(),
        }
    }

    fn apply(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for (at, (pattern, with)) in self.patterns.iter().enumerate() {
            out = pattern.replace_all(&out, *with).into_owned();
            // Dates and timestamps close to now, before digits-only patterns see them.
            if at == 2 {
                let now = js::now_unix();
                let near = |seconds: i64, limit: i64| (seconds - now).abs() < limit;
                let days: Vec<String> =
                    (-4..=4).map(|d| js::iso_from_unix(now + d * 86_400)[..10].to_owned()).collect();
                out = self
                    .iso
                    .replace_all(
                        &out,
                        |c: &Captures| if days.contains(&c[1].into()) { "<iso>".into() } else { c[0].to_owned() },
                    )
                    .into_owned();
                out = self
                    .timestamp
                    .replace_all(&out, |c: &Captures| {
                        let n: i64 = c[0].parse().unwrap();
                        match c[0].len() {
                            13 if near(n / 1000, 500_000) => "<ms>".into(),
                            10 if near(n, 3_000_000) => "<ts>".into(),
                            _ => c[0].to_owned(),
                        }
                    })
                    .into_owned();
            }
        }
        out
    }

    /// Wallet logins over a plain decimal timestamp recover an unrelated address (see
    /// `App::signing_wallet`), so it differs on every run.
    fn step(&self, step: &str, text: &str) -> String {
        let text = self.apply(text);
        if !["wallet login raw", "login ms timestamp"].contains(&step) && !step.starts_with("W2:") {
            return text;
        }
        self.wallet.replace_all(&text, "${1}${2}\":${3}\"<wallet>").into_owned()
    }
}

fn shorten(body: String) -> Value {
    if body.len() <= INLINE_LIMIT { json!(body) } else { json!({ "sha256": crypto::sha256_hex(&body) }) }
}

#[tokio::test(flavor = "multi_thread")]
async fn public_contract() {
    let mut fixture: Value = serde_json::from_str(&std::fs::read_to_string(FIXTURE).unwrap()).unwrap();
    let rules = fixture["upstream"].clone();
    let harness = Harness::start(
        Arc::new(move |call| answer(&rules, call)),
        &[
            ("PUBLIC_BASE_URL", "https://mcp.example.test/"),
            ("METRICS_TOKEN", "parity-metrics-token"),
            ("MCP_SERVER_VERSION", "1.5.2"),
        ],
    )
    .await;
    let normalizer = Normalizer::new();
    let mut saved = HashMap::new();
    let mut problems = vec![];
    let update = std::env::var_os("UPDATE_REPLAY").is_some();

    for step in fixture["steps"].as_array_mut().unwrap() {
        let name = step["name"].as_str().unwrap().to_owned();
        let mut headers = vec![];
        for (key, value) in step["headers"].as_object().into_iter().flatten() {
            headers.push((key.clone(), substitute(value.as_str().unwrap(), &mut saved)));
        }
        let headers: Vec<_> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let path = substitute(step["path"].as_str().unwrap(), &mut saved);
        let body = match (step["raw"].as_str(), step.get("body")) {
            (Some(raw), _) => Some(substitute(raw, &mut saved)),
            (None, Some(body)) => Some(substitute(&js::stringify(body), &mut saved)),
            (None, None) => None,
        };
        harness.take_calls();
        let reply = harness.send(step["method"].as_str().unwrap(), &path, &headers, body).await;
        for (key, source) in step["save"].as_object().into_iter().flatten() {
            let value = if let Some(header) = source["header"].as_str() {
                reply.headers.get(header).cloned()
            } else if let Some(field) = source["body"].as_str() {
                reply.json()[field].as_str().map(str::to_owned)
            } else {
                let text = if source["from"] == "location" { &reply.headers["location"] } else { &reply.body };
                Regex::new(source["re"].as_str().unwrap()).unwrap().captures(text).map(|c| c[1].to_owned())
            };
            saved.insert(key.clone(), value.unwrap_or_else(|| panic!("{name}: nothing to save as {key}")));
        }

        let normal = |text: &str| normalizer.step(&name, text);
        let mut shown = reply.headers.clone();
        ["date", "x-powered-by", "connection", "content-length", "transfer-encoding"]
            .iter()
            .for_each(|h| drop(shown.remove(*h)));
        for reset in ["ratelimit-reset", "retry-after"] {
            shown.entry(reset.into()).and_modify(|v| *v = "N".into());
        }
        // Pages rendered from files, and timings, are not part of the contract.
        let free_text = name.contains("quickstart") || name.contains("/connect") || name == "metrics ok";
        let body = normal(&reply.body);
        if body != reply.body || free_text {
            shown.entry("etag".into()).and_modify(|v| *v = "<dyn>".into());
        }
        let mut calls = harness.take_calls();
        calls.sort_by(|a, b| (&a.host, &a.path).cmp(&(&b.host, &b.path)));
        let calls: Vec<Value> = calls
            .iter()
            .map(|c| {
                let headers: Value = c.headers.iter().map(|(k, v)| (k.clone(), json!(normal(v)))).collect::<serde_json::Map<_, _>>().into();
                json!({ "host": c.host, "method": c.method, "path": normal(&c.path), "headers": headers, "body": normal(&c.body) })
            })
            .collect();
        let headers: Value =
            shown.iter().map(|(k, v)| (k.clone(), json!(normal(v)))).collect::<serde_json::Map<_, _>>().into();
        let got = json!({
            "status": reply.status,
            "headers": headers,
            "body": if free_text { json!("<not compared>") } else { shorten(body) },
            "upstream": calls,
        });
        if update {
            step["expect"] = got;
        } else if step["expect"] != got {
            problems.push(format!("{name}\n  want {}\n  got  {got}", step["expect"]));
        }
    }
    if update {
        std::fs::write(FIXTURE, serde_json::to_string_pretty(&fixture).unwrap() + "\n").unwrap();
    }
    assert!(problems.is_empty(), "{} steps differ\n{}", problems.len(), problems[..problems.len().min(5)].join("\n"));
}
