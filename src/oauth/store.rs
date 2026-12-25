//! OAuth records. Codes and tokens are stored only as SHA-256 hashes; codes, refresh tokens and
//! pending sign-ins are single-use.
use super::SCOPE;
use super::document;
use super::handlers::OAuthError;
use crate::app::App;
use crate::auth::ACCESS_TOKEN_PREFIX;
use crate::config::Network;
use crate::crypto::{opaque, sha256_hex, uuid_v4};
use crate::error::Result;
use crate::signature::SignatureToken;
use crate::{js, log};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

const REFRESH_TOKEN_PREFIX: &str = "tsv_rt_";
const CLIENT_TTL: u64 = 180 * 86_400;
const PENDING_TTL: u64 = 600;
const CODE_TTL: u64 = 300;
/// Clients with several workers may present one refresh token twice at the same moment. Later than
/// this, a used token means that somebody else has a copy.
const REUSE_GRACE: i64 = 10;

impl Serialize for Network {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Network {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        Network::parse(&name).ok_or_else(|| serde::de::Error::custom("unknown network"))
    }
}

/// Credentials a grant acts with.
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub network: Network,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub wallet_address: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub state: Option<String>,
    pub scopes: Vec<String>,
    pub code_challenge: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resource: Option<String>,
    pub network: Network,
}

#[derive(Serialize, Deserialize)]
pub struct Code {
    #[serde(flatten)]
    pub request: Pending,
    pub grant: Grant,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TokenRecord {
    pub client_id: String,
    pub scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resource: Option<String>,
    pub grant: Grant,
    pub expires_at: i64,
    /// Key of the other token of the pair, revoked together. Absent on records from old versions.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pair_key: Option<String>,
    /// Shared by all tokens that descend from one sign-in. Absent on records from old versions.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub family: Option<String>,
}

/// Left behind by a refresh token that was exchanged.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsedToken {
    client_id: String,
    family: String,
    used_at: i64,
}

fn client_key(id: &str) -> String {
    format!("oauth:client:{id}")
}
fn pending_key(id: &str) -> String {
    format!("oauth:req:{id}")
}
fn code_key(code: &str) -> String {
    format!("oauth:code:{}", sha256_hex(code))
}
fn access_key(token: &str) -> String {
    format!("oauth:at:{}", sha256_hex(token))
}
fn refresh_key(token: &str) -> String {
    format!("oauth:rt:{}", sha256_hex(token))
}
fn used_key(token: &str) -> String {
    format!("oauth:used:{}", sha256_hex(token))
}
/// Exists as long as the sign-in is valid. Its tokens are worthless without it, whatever else is
/// stored, so deleting this one key revokes them all, including any that are being issued.
fn family_key(id: &str) -> String {
    format!("oauth:family:{id}")
}

impl App {
    pub async fn oauth_client(&self, id: &str) -> Result<Option<Value>> {
        if document::is_address(id) {
            return self.client_from_document(id).await;
        }
        self.store.get(&client_key(id)).await
    }

    pub async fn register_client(&self, mut client: Map<String, Value>) -> Result<Value> {
        let id = uuid_v4();
        client.insert("client_id".into(), json!(id));
        client.insert("client_id_issued_at".into(), json!(js::now_unix()));
        let client = Value::Object(client);
        self.store.set(&client_key(&id), &client, CLIENT_TTL).await?;
        Ok(client)
    }

    pub async fn create_pending(&self, request: &Pending) -> Result<String> {
        let id = opaque("");
        self.store.set(&pending_key(&id), request, PENDING_TTL).await?;
        Ok(id)
    }

    pub async fn pending(&self, id: &str) -> Result<Option<Pending>> {
        self.store.get(&pending_key(id)).await
    }

    pub async fn take_pending(&self, id: &str) -> Result<Option<Pending>> {
        self.store.take(&pending_key(id)).await
    }

    pub async fn create_code(&self, record: &Code) -> Result<String> {
        let code = opaque("");
        self.store.set(&code_key(&code), record, CODE_TTL).await?;
        Ok(code)
    }

    pub async fn code(&self, code: &str) -> Result<Option<Code>> {
        self.store.get(&code_key(code)).await
    }

    pub async fn take_code(&self, code: &str) -> Result<Option<Code>> {
        self.store.take(&code_key(code)).await
    }

    pub async fn access_token(&self, token: &str) -> Result<Option<TokenRecord>> {
        let record: Option<TokenRecord> = self.store.get(&access_key(token)).await?;
        if let Some(family) = record.as_ref().and_then(|r| r.family.as_deref()) {
            let key = family_key(family);
            if !self.store.exists_any([&key, &key]).await? {
                return Ok(None);
            }
        }
        Ok(record)
    }

    /// The record of an unused refresh token, without consuming it. Presenting one that was exchanged
    /// a while ago means that somebody copied it: its whole sign-in is revoked, so neither the thief
    /// nor the victim stays connected unnoticed.
    pub async fn refresh_token(&self, token: &str, client_id: &str) -> Result<Option<TokenRecord>> {
        if let Some(record) = self.store.get::<TokenRecord>(&refresh_key(token)).await? {
            return Ok(Some(record).filter(|r| r.client_id == client_id));
        }
        let used: Option<UsedToken> = self.store.get(&used_key(token)).await?;
        if let Some(used) = used.filter(|u| u.client_id == client_id && js::now_unix() - u.used_at > REUSE_GRACE) {
            log::warn("Used refresh token presented again; sign-in revoked", || json!({ "clientId": client_id }));
            self.store.delete(&[&family_key(&used.family)]).await?;
        }
        Ok(None)
    }

    /// Consumes a refresh token that [`App::refresh_token`] returned; `None` when another request was
    /// faster.
    pub async fn take_refresh_token(&self, token: &str) -> Result<Option<TokenRecord>> {
        let record: Option<TokenRecord> = self.store.take(&refresh_key(token)).await?;
        if let Some(TokenRecord { client_id, family: Some(family), expires_at, .. }) = &record {
            let now = js::now_unix();
            let used = UsedToken { client_id: client_id.clone(), family: family.clone(), used_at: now };
            let kept = self.store.set(&used_key(token), &used, (expires_at - now).max(1) as u64).await;
            // The token is gone either way. Failing here would only cost the client its sign-in.
            if let Err(e) = kept {
                log::error("Used refresh token could not be recorded", || json!({ "error": e.to_string() }));
            }
        }
        Ok(record)
    }

    /// Deletes a pair that was issued but not handed out. The rest of the sign-in stays valid.
    pub async fn discard_tokens(&self, tokens: &Value) -> Result<()> {
        let token = |name: &str| tokens[name].as_str().unwrap_or_default();
        self.store.delete(&[&access_key(token("access_token")), &refresh_key(token("refresh_token"))]).await
    }

    /// Issues an access and refresh token pair. A wallet grant never outlives its signature:
    /// TronSave would reject every signed call made with it.
    pub async fn issue_tokens(
        &self,
        client_id: &str,
        scopes: Vec<String>,
        resource: Option<String>,
        grant: Grant,
        family: Option<String>,
    ) -> Result<Value, OAuthError> {
        let now = js::now_unix();
        let signature_left = grant.signature.as_deref().map(|signature| {
            SignatureToken::parse(signature).map_or(0, |t| t.seconds() + self.config.signature_max_age - now)
        });
        if signature_left.is_some_and(|left| left <= 0) {
            return Err(OAuthError::grant("The wallet signature behind this grant has expired; sign in again"));
        }
        let cap = signature_left.unwrap_or(i64::MAX);
        let access_ttl = self.config.oauth_access_ttl.min(cap);
        let refresh_ttl = self.config.oauth_refresh_ttl.min(cap);
        let (access, refresh) = (opaque(ACCESS_TOKEN_PREFIX), opaque(REFRESH_TOKEN_PREFIX));
        let (access_key, refresh_key) = (access_key(&access), refresh_key(&refresh));
        // No token of this sign-in outlives the new pair.
        let family_ttl = refresh_ttl.max(access_ttl) as u64;
        let family = match family {
            Some(family) => {
                let key = family_key(&family);
                if !self.store.touch_any([&key, &key], family_ttl).await? {
                    return Err(OAuthError::grant("This sign-in was revoked; sign in again"));
                }
                family
            }
            None => {
                let family = uuid_v4();
                self.store.set(&family_key(&family), &json!({ "clientId": client_id }), family_ttl).await?;
                family
            }
        };
        let record = |ttl: i64, pair: &str| TokenRecord {
            client_id: client_id.to_owned(),
            scopes: scopes.clone(),
            resource: resource.clone(),
            grant: grant.clone(),
            expires_at: now + ttl,
            pair_key: Some(pair.to_owned()),
            family: Some(family.clone()),
        };
        self.store.set(&access_key, &record(access_ttl, &refresh_key), access_ttl as u64).await?;
        self.store.set(&refresh_key, &record(refresh_ttl, &access_key), refresh_ttl as u64).await?;
        Ok(js::object([
            ("access_token", Some(json!(access))),
            ("token_type", Some(json!("Bearer"))),
            ("expires_in", Some(json!(access_ttl))),
            ("refresh_token", Some(json!(refresh))),
            ("scope", (!scopes.is_empty()).then(|| json!(scopes.join(" ")))),
        ]))
    }

    /// Revokes a token and all others of its sign-in, if it belongs to `client_id`.
    pub async fn revoke_token(&self, token: &str, client_id: &str) -> Result<()> {
        for key in [access_key(token), refresh_key(token)] {
            let record: Option<TokenRecord> = self.store.get(&key).await?;
            if let Some(record) = record.filter(|r| r.client_id == client_id) {
                let family = record.family.as_deref().map(family_key);
                let mut keys = vec![key.as_str()];
                keys.extend(record.pair_key.as_deref());
                keys.extend(family.as_deref());
                self.store.delete(&keys).await?;
            }
        }
        Ok(())
    }
}

pub fn default_scopes(requested: Vec<String>) -> Vec<String> {
    if requested.is_empty() { vec![SCOPE.to_owned()] } else { requested }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records written by earlier versions must stay readable, and the reverse on rollback.
    #[test]
    fn stored_records_keep_their_shape() {
        let raw = r#"{"clientId":"c","clientName":"n","redirectUri":"r","scopes":["tronsave"],"codeChallenge":"x","network":"testnet","grant":{"network":"testnet","apiKey":"k"}}"#;
        let code: Code = serde_json::from_str(raw).unwrap();
        assert_eq!(js::stringify(&code), raw);
        let raw = r#"{"clientId":"c","scopes":[],"resource":"u","grant":{"network":"mainnet","signature":"s_1","walletAddress":"T"},"expiresAt":5}"#;
        let token: TokenRecord = serde_json::from_str(raw).unwrap();
        assert_eq!(js::stringify(&token), raw);
    }

    #[tokio::test]
    async fn a_copied_refresh_token_ends_the_sign_in() {
        let vars = std::collections::HashMap::from([("REDIS_URL".to_owned(), "memory".to_owned())]);
        let app = App::new(crate::config::Config::parse(&vars, false).unwrap()).unwrap();
        let grant =
            Grant { network: Network::Mainnet, api_key: Some("k".into()), signature: None, wallet_address: None };
        let issue = async |family| app.issue_tokens("c", vec![], None, grant.clone(), family).await.unwrap();
        let text = |tokens: &Value, key: &str| tokens[key].as_str().unwrap().to_owned();
        let alive = async |tokens: &Value| app.access_token(&text(tokens, "access_token")).await.unwrap().is_some();
        let first = issue(None).await;
        let old = text(&first, "refresh_token");
        assert!(app.refresh_token(&old, "other").await.unwrap().is_none());
        let family = app.take_refresh_token(&old).await.unwrap().unwrap().family;
        let second = issue(family.clone()).await;

        // A second worker of the same client may be a moment late.
        assert!(app.refresh_token(&old, "c").await.unwrap().is_none());
        assert!(alive(&first).await && alive(&second).await);

        let mut used: UsedToken = app.store.get(&used_key(&old)).await.unwrap().unwrap();
        used.used_at -= REUSE_GRACE + 1;
        app.store.set(&used_key(&old), &used, 60).await.unwrap();
        assert!(app.refresh_token(&old, "c").await.unwrap().is_none());
        assert!(!alive(&first).await && !alive(&second).await);
        // The loser of two simultaneous exchanges gives back only what it was issued.
        let third = issue(None).await;
        let family = app.refresh_token(&text(&third, "refresh_token"), "c").await.unwrap().unwrap().family;
        let spare = issue(family).await;
        app.discard_tokens(&spare).await.unwrap();
        assert!(alive(&third).await && !alive(&spare).await);

        // An exchange that was under way when the sign-in was revoked yields nothing.
        let family = app.take_refresh_token(&text(&second, "refresh_token")).await.unwrap().unwrap().family;
        assert!(app.issue_tokens("c", vec![], None, grant.clone(), family).await.is_err());
    }
}
