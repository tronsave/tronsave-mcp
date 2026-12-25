//! OAuth endpoints: metadata, `/authorize`, `/token`, `/register`, `/revoke`, `/oauth/signin`.
use super::page::{SignIn, headers as page_headers, render};
use super::store::{Code, Grant, Pending, default_scopes};
use super::{SCOPE, document};
use crate::app::App;
use crate::config::Network;
use crate::error::Error;
use crate::http::reply::Reply;
use crate::schema::{Extra, Issue, Refine, Schema, describe};
use crate::{crypto, js, log};
use serde_json::{Value, json};
use std::sync::LazyLock;
use url::Url;

/// MCP endpoints that accept OAuth tokens.
pub const RESOURCE_PATHS: [&str; 4] = ["/mcp", "/testnet/mcp", "/oauth/mcp", "/oauth/testnet/mcp"];

const CLIENT_SECRET_TTL: i64 = 30 * 86_400;
/// Metadata and `state` are stored; these leave ample room for real clients.
const MAX_METADATA_BYTES: usize = 8 * 1024;
const MAX_STATE_BYTES: usize = 8 * 1024;
const MAX_NAME_CHARS: usize = 80;
const EXPIRED: &str = "This sign-in request expired. Start the connection again from your app.";

#[derive(Debug)]
pub struct OAuthError {
    code: &'static str,
    message: String,
}

impl OAuthError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        OAuthError { code, message: message.into() }
    }
    fn client(message: &str) -> Self {
        Self::new("invalid_client", message)
    }
    pub fn grant(message: &str) -> Self {
        Self::new("invalid_grant", message)
    }
    fn request(issues: Vec<Issue>) -> Self {
        Self::new("invalid_request", describe(issues))
    }
    fn body(&self) -> Value {
        json!({ "error": self.code, "error_description": self.message })
    }
    fn reply(&self) -> Reply {
        Reply::json(if self.code == "server_error" { 500 } else { 400 }, &self.body())
    }
}

impl From<Error> for OAuthError {
    fn from(e: Error) -> Self {
        log::error("OAuth request failed", || json!({ "error": e.to_string() }));
        Self::new("server_error", "Internal Server Error")
    }
}

pub fn too_many_requests(what: &str) -> Value {
    OAuthError::new("too_many_requests", format!("You have exceeded the rate limit for {what} requests")).body()
}

pub fn method_not_allowed(method: &str, allowed: &'static str) -> Reply {
    let error = OAuthError::new("method_not_allowed", format!("The method {method} is not allowed for this endpoint"));
    Reply::json(405, &error.body()).with("allow", allowed)
}

/// A client name without characters that hide or reorder the text around them.
fn display_name(name: &str) -> String {
    let invisible = |c: char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let words: Vec<_> = name.split_whitespace().map(|w| w.replace(invisible, "")).filter(|w| !w.is_empty()).collect();
    js::head(&words.join(" "), MAX_NAME_CHARS).to_owned()
}

type Outcome = Result<Reply, OAuthError>;

static AUTHORIZE_CLIENT: LazyLock<Schema> = LazyLock::new(|| {
    Schema::object(
        Extra::Strip,
        [("client_id", Schema::string()), ("redirect_uri", Schema::string().optional().refine(Refine::ParseableUrl))],
    )
});
static AUTHORIZE_REQUEST: LazyLock<Schema> = LazyLock::new(|| {
    Schema::object(
        Extra::Strip,
        [
            ("response_type", Schema::literal("code")),
            ("code_challenge", Schema::string()),
            ("code_challenge_method", Schema::literal("S256")),
            ("scope", Schema::string().optional()),
            ("state", Schema::string().optional()),
            ("resource", Schema::url().optional()),
        ],
    )
});
static CLIENT_AUTH: LazyLock<Schema> = LazyLock::new(|| {
    Schema::object(Extra::Strip, [("client_id", Schema::string()), ("client_secret", Schema::string().optional())])
});
static TOKEN_REQUEST: LazyLock<Schema> =
    LazyLock::new(|| Schema::object(Extra::Strip, [("grant_type", Schema::string())]));
static CODE_GRANT: LazyLock<Schema> = LazyLock::new(|| {
    Schema::object(
        Extra::Strip,
        [
            ("code", Schema::string()),
            ("code_verifier", Schema::string()),
            ("redirect_uri", Schema::string().optional()),
            ("resource", Schema::url().optional()),
        ],
    )
});
static REFRESH_GRANT: LazyLock<Schema> = LazyLock::new(|| {
    Schema::object(
        Extra::Strip,
        [
            ("refresh_token", Schema::string()),
            ("scope", Schema::string().optional()),
            ("resource", Schema::url().optional()),
        ],
    )
});
static REVOCATION: LazyLock<Schema> = LazyLock::new(|| {
    Schema::object(Extra::Strip, [("token", Schema::string()), ("token_type_hint", Schema::string().optional())])
});
pub static CLIENT_METADATA: LazyLock<Schema> = LazyLock::new(|| {
    let strings = || Schema::array(Schema::string()).optional();
    let text = || Schema::string().optional();
    Schema::object(
        Extra::Strip,
        [
            ("redirect_uris", Schema::array(Schema::safe_url())),
            ("token_endpoint_auth_method", text()),
            ("grant_types", strings()),
            ("response_types", strings()),
            ("client_name", text()),
            ("client_uri", Schema::safe_url().optional()),
            ("logo_uri", Schema::optional_safe_url()),
            ("scope", text()),
            ("contacts", strings()),
            ("tos_uri", Schema::optional_safe_url()),
            ("policy_uri", text()),
            ("jwks_uri", Schema::safe_url().optional()),
            ("jwks", Schema::any()),
            ("software_id", text()),
            ("software_version", text()),
            ("software_statement", text()),
        ],
    )
});

fn parse(schema: &Schema, params: Option<&Value>) -> Result<Value, OAuthError> {
    schema.parse(params.cloned()).map_err(OAuthError::request)
}

fn text<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params[key].as_str()
}

/// `URL.host`: the port is only shown when it is not the scheme's default.
fn host(url: &str) -> String {
    let Ok(url) = Url::parse(url) else { return String::new() };
    match (url.host_str().unwrap_or_default(), url.port()) {
        (host, Some(port)) => format!("{host}:{port}"),
        (host, None) => host.to_owned(),
    }
}

/// Where the user is sent, as the consent page shows it. Only https proves that the named host
/// receives the code, so any other destination is shown with its scheme.
fn destination(uri: &str) -> String {
    let Ok(url) = Url::parse(uri) else { return String::new() };
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match (url.scheme(), host(uri)) {
        ("https", host) => host,
        ("http", host) if loopback => host,
        (scheme, host) if host.is_empty() => format!("{scheme}: (an app on this device)"),
        (scheme, host) => format!("{scheme}://{host}"),
    }
}

/// `redirect_uri` with query parameters set (replacing any of the same name).
fn with_params(redirect_uri: &str, params: &[(&str, Option<&str>)]) -> String {
    let Ok(mut url) = Url::parse(redirect_uri) else { return redirect_uri.to_owned() };
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    for (key, value) in params {
        let Some(value) = value else { continue };
        let first = pairs.iter().position(|(k, _)| k == key);
        let mut at = 0;
        pairs.retain(|(k, _)| {
            at += 1;
            k != key || Some(at - 1) == first
        });
        match first {
            Some(i) => pairs[i].1 = (*value).to_owned(),
            None => pairs.push(((*key).to_owned(), (*value).to_owned())),
        }
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    url.into()
}

/// RFC 8252 §7.3: native apps listen on any loopback port; everything else must match exactly.
fn redirect_uri_matches(requested: &str, registered: &str) -> bool {
    if requested == registered {
        return true;
    }
    let (Ok(a), Ok(b)) = (Url::parse(requested), Url::parse(registered)) else { return false };
    let loopback = |u: &Url| matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let query = |u: &Url| u.query().unwrap_or_default().to_owned();
    loopback(&a)
        && loopback(&b)
        && a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.path() == b.path()
        && query(&a) == query(&b)
}

/// The network a token is minted for: the RFC 8707 resource is an MCP endpoint URL.
fn network_of(resource: Option<&Url>) -> Network {
    match resource {
        Some(url) if url.path().contains("/testnet/") => Network::Testnet,
        _ => Network::Mainnet,
    }
}

fn resource_param(params: &Value) -> Option<Url> {
    Url::parse(text(params, "resource")?).ok()
}

/// No app receives codes at such an address.
pub fn redirects_to_file(client: &Value) -> bool {
    let scheme = |uri: &Value| Url::parse(uri.as_str()?).ok().map(|u| u.scheme().to_owned());
    let mut uris = client["redirect_uris"].as_array().into_iter().flatten();
    uris.any(|uri| matches!(scheme(uri).as_deref(), Some("file" | "blob" | "about")))
}

fn issuer(base: &str) -> String {
    Url::parse(base).map(String::from).unwrap_or_default()
}

pub fn server_metadata(base: &str) -> Value {
    let href = |path: &str| Url::parse(base).and_then(|u| u.join(path)).map(String::from).unwrap_or_default();
    json!({
        "issuer": issuer(base),
        "service_documentation": format!("{base}/quickstart"),
        "authorization_endpoint": href("/authorize"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint": href("/token"),
        "token_endpoint_auth_methods_supported": ["client_secret_post", "none"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "scopes_supported": [SCOPE],
        "revocation_endpoint": href("/revoke"),
        "revocation_endpoint_auth_methods_supported": ["client_secret_post"],
        "registration_endpoint": href("/register"),
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    })
}

pub fn resource_metadata(base: &str, path: &str) -> Value {
    json!({
        "resource": format!("{base}{path}"),
        "authorization_servers": [issuer(base)],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": if path.contains("/testnet/") { "TronSave (Nile testnet)" } else { "TronSave" },
        "resource_documentation": format!("{base}/quickstart"),
    })
}

impl App {
    /// Sends the user back to the client. `iss` tells it which server answers (RFC 9207), so that an
    /// answer of one server cannot be passed off as that of another.
    fn back_to_client(&self, redirect_uri: &str, params: &[(&str, Option<&str>)]) -> Reply {
        let issuer = issuer(self.config.public_base_url.as_deref().unwrap_or_default());
        let params: Vec<_> = params.iter().copied().chain([("iss", Some(&*issuer))]).collect();
        Reply::redirect(&with_params(redirect_uri, &params))
    }

    async fn sign_in_page(
        &self,
        status: u16,
        request_id: &str,
        pending: &Pending,
        error: Option<&str>,
    ) -> Result<Reply, Error> {
        let sign = self.create_sign_message().await?;
        let nonce = crypto::nonce();
        let html = render(&SignIn {
            request_id,
            client_name: &pending.client_name,
            publisher: document::publisher(&pending.client_id).as_deref(),
            redirect_host: &destination(&pending.redirect_uri),
            network: pending.network,
            sign: &sign,
            nonce: &nonce,
            error,
        });
        let reply = Reply::text(status, "text/html; charset=utf-8", html);
        Ok(page_headers(&nonce).into_iter().fold(reply, |reply, (name, value)| reply.with(name, &value)))
    }

    /// Checks the client and where to send the user back. Errors here cannot be redirected.
    async fn authorize_client(&self, params: Option<&Value>) -> Result<(Value, String), OAuthError> {
        let params = parse(&AUTHORIZE_CLIENT, params)?;
        let client = self.oauth_client(text(&params, "client_id").unwrap_or_default()).await?;
        let client = client.ok_or_else(|| OAuthError::client("Invalid client_id"))?;
        let registered: Vec<&str> =
            client["redirect_uris"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let redirect_uri = match (text(&params, "redirect_uri"), &registered[..]) {
            (Some(uri), all) if all.iter().any(|r| redirect_uri_matches(uri, r)) => uri.to_owned(),
            (Some(_), _) => return Err(OAuthError::new("invalid_request", "Unregistered redirect_uri")),
            (None, [only]) => (*only).to_owned(),
            (None, _) => {
                let message = "redirect_uri must be specified when client has multiple registered URIs";
                return Err(OAuthError::new("invalid_request", message));
            }
        };
        Ok((client, redirect_uri))
    }

    pub async fn oauth_authorize(&self, params: Option<&Value>) -> Reply {
        let (client, redirect_uri) = match self.authorize_client(params).await {
            Ok(found) => found,
            Err(e) => return e.reply().with("cache-control", "no-store"),
        };
        let mut state = None;
        let outcome: Outcome = async {
            let params = parse(&AUTHORIZE_REQUEST, params)?;
            if text(&params, "state").is_some_and(|s| s.len() > MAX_STATE_BYTES) {
                return Err(OAuthError::new("invalid_request", "state is too long"));
            }
            state = text(&params, "state").map(str::to_owned);
            let resource = resource_param(&params);
            let scopes = text(&params, "scope").map(|s| s.split(' ').map(str::to_owned).collect());
            let pending = Pending {
                client_id: text(&client, "client_id").unwrap_or_default().to_owned(),
                client_name: display_name(text(&client, "client_name").unwrap_or("An application")),
                redirect_uri: redirect_uri.clone(),
                state: state.clone(),
                scopes: default_scopes(scopes.unwrap_or_default()),
                code_challenge: text(&params, "code_challenge").unwrap_or_default().to_owned(),
                network: network_of(resource.as_ref()),
                resource: resource.map(String::from),
            };
            let request_id = self.create_pending(&pending).await?;
            Ok(self.sign_in_page(200, &request_id, &pending, None).await?)
        }
        .await;
        outcome.unwrap_or_else(|e| {
            let params = [
                ("error", Some(e.code)),
                ("error_description", Some(&*e.message)),
                ("state", state.as_deref().filter(|s| !s.is_empty())),
            ];
            self.back_to_client(&redirect_uri, &params).with("cache-control", "no-store")
        })
    }

    async fn authenticate_client(&self, body: Option<&Value>) -> Result<Value, OAuthError> {
        let params = parse(&CLIENT_AUTH, body)?;
        let client = self.oauth_client(text(&params, "client_id").unwrap_or_default()).await?;
        let client = client.ok_or_else(|| OAuthError::client("Invalid client_id"))?;
        if let Some(secret) = text(&client, "client_secret").filter(|s| !s.is_empty()) {
            let Some(given) = text(&params, "client_secret").filter(|s| !s.is_empty()) else {
                return Err(OAuthError::client("Client secret is required"));
            };
            if !crypto::safe_equal(secret, given) {
                return Err(OAuthError::client("Invalid client_secret"));
            }
            let expires = client["client_secret_expires_at"].as_i64().unwrap_or(0);
            if expires != 0 && expires < js::now_unix() {
                return Err(OAuthError::client("Client secret has expired"));
            }
        }
        Ok(client)
    }

    /// Runs a request that needs client authentication. `exact` is false for unknown sub-paths,
    /// which authenticate first and are not found afterwards (`None`).
    pub async fn oauth_client_request(&self, token: bool, exact: bool, body: Option<&Value>) -> Option<Reply> {
        let client = match self.authenticate_client(body).await {
            Ok(client) => client,
            Err(e) => return Some(e.reply()),
        };
        if !exact {
            return None;
        }
        let id = text(&client, "client_id").unwrap_or_default();
        let outcome = if token { self.token(id, body).await } else { self.revoke(id, body).await };
        Some(outcome.unwrap_or_else(|e| e.reply()).with("cache-control", "no-store"))
    }

    async fn revoke(&self, client_id: &str, body: Option<&Value>) -> Outcome {
        let params = parse(&REVOCATION, body)?;
        self.revoke_token(text(&params, "token").unwrap_or_default(), client_id).await?;
        Ok(Reply::json(200, &json!({})))
    }

    async fn token(&self, client_id: &str, body: Option<&Value>) -> Outcome {
        let grant_type = parse(&TOKEN_REQUEST, body)?;
        let tokens = match text(&grant_type, "grant_type") {
            Some("authorization_code") => self.exchange_code(client_id, &parse(&CODE_GRANT, body)?).await?,
            Some("refresh_token") => self.exchange_refresh_token(client_id, &parse(&REFRESH_GRANT, body)?).await?,
            _ => {
                let message = "The grant type is not supported by this authorization server.";
                return Err(OAuthError::new("unsupported_grant_type", message));
            }
        };
        Ok(Reply::json(200, &tokens))
    }

    async fn exchange_code(&self, client_id: &str, params: &Value) -> Result<Value, OAuthError> {
        let invalid = || OAuthError::grant("Invalid or expired authorization code");
        let code = text(params, "code").unwrap_or_default();
        let owned = |c: &Code| c.request.client_id == client_id;
        // Look before consuming, so a wrong verifier does not burn the code.
        let peeked = self.code(code).await?.filter(owned).ok_or_else(invalid)?;
        let challenge = crypto::code_challenge(text(params, "code_verifier").unwrap_or_default());
        if !crypto::safe_equal(&challenge, &peeked.request.code_challenge) {
            return Err(OAuthError::grant("code_verifier does not match the challenge"));
        }
        let Code { request, grant } = self.take_code(code).await?.filter(owned).ok_or_else(invalid)?;
        if text(params, "redirect_uri").is_some_and(|uri| !uri.is_empty() && uri != request.redirect_uri) {
            return Err(OAuthError::grant("redirect_uri does not match the authorization request"));
        }
        if !same_resource(params, request.resource.as_deref()) {
            return Err(OAuthError::grant("resource does not match the authorization request"));
        }
        self.issue_tokens(client_id, request.scopes, request.resource, grant, None).await
    }

    async fn exchange_refresh_token(&self, client_id: &str, params: &Value) -> Result<Value, OAuthError> {
        let invalid = || OAuthError::grant("Invalid or expired refresh token");
        let token = text(params, "refresh_token").unwrap_or_default();
        // Look before consuming, so a mistaken request does not cost the user a sign-in.
        let record = self.refresh_token(token, client_id).await?.ok_or_else(invalid)?;
        if !same_resource(params, record.resource.as_deref()) {
            return Err(OAuthError::grant("resource does not match the original grant"));
        }
        let mut scopes = record.scopes;
        if let Some(wanted) = text(params, "scope") {
            scopes = wanted.split(' ').filter(|w| scopes.iter().any(|s| s == w)).map(str::to_owned).collect();
        }
        // The old token is consumed last: when the store fails half-way, the client still has it.
        let tokens = self.issue_tokens(client_id, scopes, record.resource, record.grant, record.family).await?;
        if self.take_refresh_token(token).await?.is_none() {
            self.discard_tokens(&tokens).await?;
            return Err(invalid());
        }
        Ok(tokens)
    }

    pub async fn oauth_register(&self, body: Option<&Value>) -> Reply {
        let outcome: Outcome = async {
            let metadata = CLIENT_METADATA
                .parse(body.cloned())
                .map_err(|issues| OAuthError::new("invalid_client_metadata", describe(issues)))?;
            let refused = |message: &str| Err(OAuthError::new("invalid_client_metadata", message));
            if js::stringify(&metadata).len() > MAX_METADATA_BYTES {
                return refused("Client metadata is too large");
            }
            if redirects_to_file(&metadata) {
                return refused("redirect_uris cannot use file:, blob: or about: URLs");
            }
            let Value::Object(mut client) = metadata else { unreachable!("client metadata is an object") };
            // Public clients have no secret; PKCE protects their codes.
            if client.get("token_endpoint_auth_method") != Some(&json!("none")) {
                client.insert("client_secret".into(), json!(crypto::hex(&crypto::random::<32>())));
                client.insert("client_secret_expires_at".into(), json!(js::now_unix() + CLIENT_SECRET_TTL));
            }
            Ok(Reply::json(201, &self.register_client(client).await?))
        }
        .await;
        outcome.unwrap_or_else(|e| e.reply()).with("cache-control", "no-store")
    }

    /// Handles the sign-in form.
    pub async fn oauth_sign_in(&self, body: Option<&Value>) -> Result<Reply, Error> {
        let field = |name: &str| body.and_then(|b| b[name].as_str()).unwrap_or_default();
        let (request_id, method) = (field("request_id"), field("method"));
        match self.complete_sign_in(request_id, method, field("api_key"), field("signature")).await {
            Ok(reply) => Ok(reply),
            Err(error) => {
                // Hints name MCP tools; a person on this page only needs the reason.
                let message = match &error {
                    Error::App(e) if !e.code.starts_with("UPSTREAM_") => e.message.to_string(),
                    _ => "TronSave could not be reached to verify your sign-in. Please try again in a moment.".into(),
                };
                if !matches!(error, Error::App(_)) {
                    log::error("OAuth sign-in failed", || json!({ "error": error.to_string() }));
                }
                match self.pending(request_id).await? {
                    Some(pending) => self.sign_in_page(400, request_id, &pending, Some(&message)).await,
                    None => Ok(Reply::plain(400, EXPIRED)),
                }
            }
        }
    }

    async fn complete_sign_in(
        &self,
        request_id: &str,
        method: &str,
        api_key: &str,
        signature: &str,
    ) -> Result<Reply, Error> {
        let pending = if request_id.is_empty() { None } else { self.pending(request_id).await? };
        let Some(pending) = pending else { return Ok(Reply::plain(400, EXPIRED)) };
        if method == "deny" {
            self.take_pending(request_id).await?;
            let params = [("error", Some("access_denied")), ("state", pending.state.as_deref())];
            return Ok(self.back_to_client(&pending.redirect_uri, &params));
        }
        let credentials = if method == "apikey" {
            self.credentials_from_api_key(api_key, pending.network).await?
        } else {
            self.credentials_from_signature(signature, None, pending.network).await?
        };
        let Some(request) = self.take_pending(request_id).await? else {
            let message = "This sign-in request was already used. Start the connection again from your app.";
            return Ok(Reply::plain(400, message));
        };
        let has_api_key = credentials.api_key.is_some();
        let grant = Grant {
            network: request.network,
            api_key: credentials.api_key,
            signature: credentials.signature,
            wallet_address: credentials.wallet,
        };
        let record = Code { request, grant };
        let code = self.create_code(&record).await?;
        let request = record.request;
        log::info("OAuth sign-in completed", || {
            json!({
                "clientId": request.client_id,
                "method": method,
                "network": request.network.as_str(),
                "hasApiKey": has_api_key,
            })
        });
        let params = [("code", Some(&*code)), ("state", request.state.as_deref())];
        Ok(self.back_to_client(&request.redirect_uri, &params))
    }
}

fn same_resource(params: &Value, granted: Option<&str>) -> bool {
    match (resource_param(params), granted) {
        (Some(asked), Some(granted)) => asked.as_str() == granted,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_hide_what_follows() {
        assert_eq!(display_name("Claude Code"), "Claude Code");
        assert_eq!(display_name("A\u{a0}\u{a0}\u{202e}B\n\u{200b} C"), "A B C");
        assert_eq!(display_name(&"x".repeat(200)).len(), 80);
    }

    #[test]
    fn redirect_uris() {
        assert!(redirect_uri_matches("http://127.0.0.1:5123/cb", "http://127.0.0.1/cb"));
        assert!(!redirect_uri_matches("http://127.0.0.1:1/cb", "http://localhost:1/cb"));
        assert!(!redirect_uri_matches("http://127.0.0.1:1/other", "http://127.0.0.1/cb"));
        assert!(!redirect_uri_matches("https://a.test:1/cb", "https://a.test/cb"));
    }

    #[test]
    fn params_replace_existing_ones() {
        let url = with_params("cursor://x/cb?a=1&code=old&code=2", &[("code", Some("n w")), ("state", None)]);
        assert_eq!(url, "cursor://x/cb?a=1&code=n+w");
        assert_eq!(host("https://a.test:443/x"), "a.test");
        assert_eq!(host("http://127.0.0.1:81/x"), "127.0.0.1:81");
    }

    #[test]
    fn the_consent_page_names_the_real_destination() {
        for (uri, shown) in [
            ("https://claude.ai/cb", "claude.ai"),
            ("http://127.0.0.1:81/x", "127.0.0.1:81"),
            ("http://claude.ai/cb", "http://claude.ai"),
            ("evilapp://claude.ai/cb", "evilapp://claude.ai"),
            ("com.evil.app:/cb", "com.evil.app: (an app on this device)"),
        ] {
            assert_eq!(destination(uri), shown);
        }
    }
}
