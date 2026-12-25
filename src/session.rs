//! MCP sessions. Two records share one id (the `mcp-session-id`): a marker that the connection was
//! initialized, so any replica can serve it, and the credentials bound to it by `tronsave_login`.
use crate::app::App;
use crate::config::Network;
use crate::error::Result;
use crate::js;
use crate::signature::SignatureToken;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub api_key: Option<String>,
    /// `<signature>_<timestamp>`, without the `Signature ` prefix.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub wallet_address: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    /// Where the login was made. Logins stored before 1.7.0 have none and work on both networks.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub network: Option<String>,
}

/// Until its first request, a session is only a promise that anyone can ask for.
const UNUSED_TTL: u64 = 600;

fn login_key(id: &str) -> String {
    format!("auth:session:{id}")
}

fn marker_key(id: &str) -> String {
    format!("mcp:transport:{id}")
}

impl App {
    pub async fn create_login(
        &self,
        id: &str,
        network: Network,
        api_key: Option<String>,
        signature: Option<String>,
        wallet_address: Option<String>,
    ) -> Result<Session> {
        let created_at = js::now_unix();
        // TronSave refuses the signature once it is too old, so the login ends with it.
        let signature_left = signature.as_deref().and_then(SignatureToken::parse);
        let signature_left = signature_left.map(|t| t.seconds() + self.config.signature_max_age - created_at);
        let ttl =
            signature_left.map_or(self.config.session_ttl, |left| self.config.session_ttl.min(left.max(1) as u64));
        let session = Session {
            session_id: id.to_owned(),
            api_key,
            signature,
            wallet_address,
            created_at,
            expires_at: created_at + ttl as i64,
            network: Some(network.as_str().to_owned()),
        };
        self.store.set(&login_key(id), &session, ttl).await?;
        Ok(session)
    }

    pub async fn login(&self, id: &str) -> Result<Option<Session>> {
        self.store.get(&login_key(id)).await
    }

    /// Logout. The connection itself stays usable.
    pub async fn delete_login(&self, id: &str) -> Result<()> {
        self.store.delete(&[&login_key(id)]).await
    }

    pub async fn register_connection(&self, id: &str) -> Result<()> {
        let ttl = self.config.session_ttl.min(UNUSED_TTL);
        self.store.set(&marker_key(id), &json!({ "createdAt": js::now_unix() }), ttl).await
    }

    pub async fn connection_exists(&self, id: &str) -> Result<bool> {
        self.store.exists_any([&marker_key(id), &login_key(id)]).await
    }

    /// Like [`App::connection_exists`], and slides the expiry of a live connection.
    pub async fn use_connection(&self, id: &str) -> Result<bool> {
        self.store.touch_any([&marker_key(id), &login_key(id)], self.config.session_ttl).await
    }

    pub async fn end_connection(&self, id: &str) -> Result<()> {
        self.store.delete(&[&marker_key(id), &login_key(id)]).await
    }
}
