//! Who is calling: header credentials, stored logins and OAuth tokens, plus the checks that turn
//! raw credentials into verified ones.
use crate::app::App;
use crate::config::Network;
use crate::crypto::{mask_id, sha256_hex};
use crate::error::{AppError, Error, Result};
use crate::signature::SignatureToken;
use crate::upstream::RestCall;
use crate::{js, log};
use hyper::{HeaderMap, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Access tokens carry a prefix so `Authorization: Bearer` can tell them from raw API keys.
pub const ACCESS_TOKEN_PREFIX: &str = "tsv_at_";

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Kind {
    #[default]
    Anonymous,
    /// Verified `ApiKey` header or OAuth API-key grant.
    ApiKey,
    /// Verified `Signature` header or OAuth wallet grant.
    Signature,
    /// Credentials bound to the MCP session by `tronsave_login`.
    Session,
}

#[derive(Debug, Clone, Default)]
pub struct Auth {
    pub kind: Kind,
    /// Internal TronSave API key, forwarded to REST as `apikey`.
    pub api_key: Option<String>,
    /// `<signature>_<timestamp>`, forwarded to GraphQL as `authorization`.
    pub signature: Option<String>,
    pub wallet: Option<String>,
    pub session_id: Option<String>,
    pub session_expires_at: Option<i64>,
    pub oauth: bool,
    /// Header credentials were present but rejected: `(code, message)`. Tools that need a login
    /// report it, so `initialize` and `tools/list` keep working.
    pub rejected: Option<(String, String)>,
}

impl Auth {
    fn rejected(code: &str, message: impl Into<String>) -> Self {
        Auth { rejected: Some((code.to_owned(), message.into())), ..Auth::default() }
    }

    /// The caller sent an OAuth access token that is not valid here.
    pub fn is_invalid_token(&self) -> bool {
        self.rejected.as_ref().is_some_and(|(code, _)| code == "OAUTH_INVALID_TOKEN")
    }

    pub fn authenticated(&self) -> bool {
        self.kind != Kind::Anonymous
    }

    /// The signature proving wallet ownership, when the caller has one.
    pub fn wallet_signature(&self) -> Option<&str> {
        let proven = matches!(self.kind, Kind::Signature | Kind::Session) && self.wallet.is_some();
        self.signature.as_deref().filter(|_| proven)
    }

    /// Identity for logs, without full credentials.
    pub fn log_identity(&self) -> Value {
        let wallet = self.wallet.as_ref().map(|w| json!(mask_id(w, 7, 5)));
        let key = self.api_key.as_ref().map(|k| json!(mask_id(k, 4, 3)));
        match self.kind {
            Kind::Anonymous => json!({ "authType": "none" }),
            Kind::Signature => js::object([("authType", Some(json!("signature"))), ("walletAddress", wallet)]),
            Kind::ApiKey => js::object([("authType", Some(json!("apiKey"))), ("apiKeyHint", key)]),
            Kind::Session => {
                let by_wallet = self.wallet.is_some();
                js::object([
                    ("authType", Some(json!("session"))),
                    ("sessionAuthType", Some(json!(if by_wallet { "signature" } else { "api-key" }))),
                    ("sessionId", self.session_id.as_ref().map(|s| json!(mask_id(s, 8, 6)))),
                    ("walletAddress", wallet),
                    ("apiKeyHint", key.filter(|_| !by_wallet)),
                ])
            }
        }
    }
}

/// The request headers that carry identity, trimmed; empty ones count as absent.
#[derive(Debug, Clone, Default)]
pub struct AuthHeaders {
    pub authorization: Option<String>,
    pub session_id: Option<String>,
    pub api_key: Option<String>,
    pub timestamp: Option<String>,
    pub address: Option<String>,
}

/// Header text, one char per byte (latin-1).
pub fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let text: String = headers.get(name)?.as_bytes().iter().map(|b| *b as char).collect();
    let text = js::trim(&text);
    (!text.is_empty()).then(|| text.to_owned())
}

impl AuthHeaders {
    pub fn from_http(headers: &HeaderMap) -> Self {
        AuthHeaders {
            authorization: header(headers, "authorization"),
            session_id: header(headers, "mcp-session-id"),
            api_key: header(headers, "x-api-key"),
            timestamp: header(headers, "x-timestamp"),
            address: header(headers, "x-address"),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifiedWallet {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    wallet_address: Option<String>,
    verified_at: i64,
}

fn api_key_cache_key(network: Network, api_key: &str) -> String {
    format!("auth:apikey-verified:{}:{}", network.as_str(), sha256_hex(api_key))
}

/// Verified credentials, as bound to a login session or an OAuth grant.
#[derive(Default)]
pub struct Credentials {
    pub api_key: Option<String>,
    pub signature: Option<String>,
    pub wallet: Option<String>,
    pub warnings: Vec<&'static str>,
}

/// Headers of the calls this module makes on its own behalf.
fn client_headers(name: &'static str, value: &str) -> crate::upstream::Headers {
    vec![(name, value.to_owned()), ("x-client-source", "mcp".into()), ("x-mcp-client", "mcp-remote".into())]
}

impl App {
    /// Resolves the caller. Precedence: OAuth access token, stored login, `ApiKey` / `Bearer` /
    /// `x-api-key` header, `Signature` header, anonymous.
    pub async fn detect(&self, headers: &AuthHeaders, network: Network) -> Result<Auth> {
        let bearer = headers.authorization.as_deref().and_then(|a| js::strip_scheme(a, "Bearer"));
        if let Some(token) = bearer.filter(|t| t.starts_with(ACCESS_TOKEN_PREFIX)) {
            return self.detect_oauth(token, network).await;
        }
        if let Some(id) = &headers.session_id
            && let Some(session) = self.login(id).await?
            // Mainnet credentials never go to the testnet hosts, nor the other way round.
            && session.network.as_deref().is_none_or(|n| n == network.as_str())
        {
            return Ok(Auth {
                kind: Kind::Session,
                api_key: session.api_key,
                signature: session.signature,
                wallet: session.wallet_address,
                session_id: Some(session.session_id),
                session_expires_at: Some(session.expires_at),
                ..Auth::default()
            });
        }
        let from_key = || headers.api_key.as_ref().map(|k| format!("ApiKey {k}"));
        let Some(authorization) = headers.authorization.clone().or_else(from_key) else {
            return Ok(Auth::default());
        };
        match self.detect_header(&authorization, headers, network).await {
            Err(Error::App(e)) => Ok(Auth::rejected(&e.code, e.message)),
            other => other,
        }
    }

    /// An unusable token yields `OAUTH_INVALID_TOKEN`, so the client is told to refresh it.
    async fn detect_oauth(&self, token: &str, network: Network) -> Result<Auth> {
        let Some(record) = self.access_token(token).await? else {
            return Ok(Auth::rejected("OAUTH_INVALID_TOKEN", "Invalid or expired access token."));
        };
        let grant = record.grant;
        if grant.network != network {
            let message = format!("Access token was issued for {}, not {}.", grant.network.as_str(), network.as_str());
            return Ok(Auth::rejected("OAUTH_INVALID_TOKEN", message));
        }
        let by_wallet = grant.wallet_address.is_some() && grant.signature.is_some();
        Ok(Auth {
            kind: if by_wallet { Kind::Signature } else { Kind::ApiKey },
            api_key: grant.api_key,
            signature: grant.signature,
            wallet: grant.wallet_address,
            oauth: true,
            ..Auth::default()
        })
    }

    async fn detect_header(&self, authorization: &str, headers: &AuthHeaders, network: Network) -> Result<Auth> {
        let (scheme, credential) = authorization.split_once(' ').unwrap_or_default();
        let credential = js::trim(credential);
        if scheme.is_empty() || credential.is_empty() {
            return Err(AppError::new("Invalid authorization format", 401, "INVALID_AUTHORIZATION").into());
        }
        // `Bearer` also carries API keys, for clients that can only send bearer tokens.
        if scheme.eq_ignore_ascii_case("ApiKey") || scheme.eq_ignore_ascii_case("Bearer") {
            self.verify_api_key(credential, network).await?;
            return Ok(Auth { kind: Kind::ApiKey, api_key: Some(credential.to_owned()), ..Auth::default() });
        }
        if !scheme.eq_ignore_ascii_case("Signature") {
            return Err(AppError::new("Unsupported authorization scheme", 401, "UNSUPPORTED_AUTH_SCHEME").into());
        }
        let has_timestamp = credential
            .rsplit_once('_')
            .is_some_and(|(_, digits)| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
        let token = match &headers.timestamp {
            Some(timestamp) if !has_timestamp => format!("{credential}_{timestamp}"),
            _ => credential.to_owned(),
        };
        let token = SignatureToken::parse(&token).ok_or_else(|| {
            AppError::new("Signature header must be `Signature <signature>_<timestamp>`", 401, "INVALID_AUTHORIZATION")
        })?;
        let wallet = self.verify_signature(&token).await?;
        if headers.address.as_ref().is_some_and(|claimed| *claimed != wallet) {
            return Err(AppError::new(
                "x-address does not match the signing wallet",
                401,
                "SIGNATURE_ADDRESS_MISMATCH",
            )
            .into());
        }
        Ok(Auth { kind: Kind::Signature, signature: Some(token.token), wallet: Some(wallet), ..Auth::default() })
    }

    async fn verify_signature(&self, token: &SignatureToken) -> Result<String> {
        let key = format!("auth:signature-verified:{}", sha256_hex(&token.token));
        if let Some(VerifiedWallet { wallet_address: Some(wallet), .. }) = self.store.get(&key).await? {
            // The cache lifetime is only an upper bound; the signature itself must still be valid.
            self.assert_fresh(token)?;
            return Ok(wallet);
        }
        let wallet = self.signing_wallet(token)?;
        let now = js::now_unix();
        let ttl = self.config.auth_cache_ttl.min(token.seconds() + self.config.signature_max_age - now);
        if ttl > 0 {
            let record = VerifiedWallet { wallet_address: Some(wallet.clone()), verified_at: now };
            self.store.set(&key, &record, ttl as u64).await?;
        }
        Ok(wallet)
    }

    /// Checks an internal API key with TronSave. Success is cached for a short time.
    pub async fn verify_api_key(&self, api_key: &str, network: Network) -> Result<()> {
        let key = api_key_cache_key(network, api_key);
        if self.store.get::<VerifiedWallet>(&key).await?.is_some() {
            return Ok(());
        }
        let call = RestCall {
            method: Method::GET,
            path: "/v2/user-info".into(),
            headers: client_headers("apikey", api_key),
            body: None,
            idempotent: true,
        };
        let account = match self.upstream.rest(network, call).await {
            // 408 and 429 say nothing about the key.
            Err(Error::App(e)) if (400..500).contains(&e.status) && !matches!(e.status, 408 | 429) => None,
            other => other?,
        };
        let Some(account) = account.filter(|a| !a.is_null()) else {
            return Err(AppError::new("Invalid API key", 401, "INVALID_API_KEY")
                .retryable(false)
                .hint("Check the key (raw value, no `ApiKey` prefix) or mint a new one with `tronsave_generate_api_key` from a signature session.")
                .into());
        };
        let wallet = account["walletAddress"].as_str().or(account["representAddress"].as_str());
        let record = VerifiedWallet { wallet_address: wallet.map(str::to_owned), verified_at: js::now_unix() };
        self.store.set(&key, &record, self.config.auth_cache_ttl as u64).await
    }

    /// After a key is revoked, stop trusting the cached check.
    pub async fn forget_api_key(&self, api_key: &str, network: Network) -> Result<()> {
        self.store.delete(&[&api_key_cache_key(network, api_key)]).await
    }

    pub async fn credentials_from_api_key(&self, raw: &str, network: Network) -> Result<Credentials> {
        let api_key = js::trim(js::strip_scheme(raw, "ApiKey").unwrap_or(raw));
        if api_key.is_empty() {
            return Err(AppError::new("`apiKey` cannot be empty", 400, "INVALID_API_KEY").retryable(false).into());
        }
        self.verify_api_key(api_key, network).await?;
        Ok(Credentials { api_key: Some(api_key.to_owned()), ..Credentials::default() })
    }

    /// `claimed` is the address that the caller expects to have signed.
    pub async fn credentials_from_signature(
        &self,
        raw: &str,
        claimed: Option<&str>,
        network: Network,
    ) -> Result<Credentials> {
        let token = SignatureToken::parse(js::trim(raw)).ok_or_else(|| {
            AppError::new("Signature must follow format `<signature>_<timestamp>`", 400, "INVALID_LOGIN_PARAMS")
                .retryable(false)
                .hint("Example: `0x1b2c...9f_1761200000` where the timestamp is exactly the value that was signed.")
        })?;
        let wallet = self.signing_wallet(&token)?;
        if let Some(claimed) = claimed.filter(|c| *c != wallet) {
            let message = format!("The signature belongs to {wallet}, not to {claimed}");
            return Err(AppError::new(message, 401, "SIGNATURE_ADDRESS_MISMATCH")
                .retryable(false)
                .hint("The wallet must sign exactly the `message` returned by `tronsave_get_sign_message`. Any other text, such as the decimal timestamp, gives another address.")
                .into());
        }
        // The wallet is already proven. The internal API key is a bonus, so a TronSave hiccup only
        // leaves the internal tools locked instead of failing the login.
        let query = include_str!("../resources/graphql/auth_user_info_query.graphql");
        let headers = client_headers("authorization", &token.token);
        let mut warnings = vec![];
        let api_key = match self.upstream.graphql(network, query, &json!({}), headers).await {
            Ok(data) => js::get(&data, &["user", "internalAcc", "apiKey"])
                .and_then(Value::as_str)
                .map(|k| js::trim(k).to_owned())
                .filter(|k| !k.is_empty()),
            Err(Error::App(e)) if e.code == "UPSTREAM_UNAUTHORIZED" => {
                return Err(e.hint("TronSave does not accept this signature. Call `tronsave_get_sign_message`, sign the new `message` and send its `timestamp` (seconds) unchanged.").into());
            }
            Err(e) => {
                log::warn("Signature login could not load internal API key", || json!({ "error": e.to_string() }));
                warnings.push("Could not load the wallet's internal API key; internal-account tools are unavailable until you log in again.");
                None
            }
        };
        Ok(Credentials { api_key, signature: Some(token.token), wallet: Some(wallet), warnings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallet_signature_needs_a_wallet_identity() {
        let auth = |kind, wallet: Option<&str>| Auth {
            kind,
            signature: Some("s".into()),
            wallet: wallet.map(str::to_owned),
            ..Auth::default()
        };
        assert!(auth(Kind::Signature, Some("T")).wallet_signature().is_some());
        assert!(auth(Kind::Session, Some("T")).wallet_signature().is_some());
        assert!(auth(Kind::Session, None).wallet_signature().is_none());
        assert!(auth(Kind::ApiKey, Some("T")).wallet_signature().is_none());
    }

    #[test]
    fn logs_never_carry_credentials() {
        let auth = Auth {
            kind: Kind::Session,
            api_key: Some("secret-api-key-value".into()),
            session_id: Some("11111111-2222-4333-8444-555555555555".into()),
            ..Auth::default()
        };
        assert_eq!(
            auth.log_identity(),
            json!({"authType": "session", "sessionAuthType": "api-key", "sessionId": "11111111...555555", "apiKeyHint": "secr...lue"})
        );
    }
}
