//! Clients that identify themselves with the HTTPS address of a metadata document instead of
//! registering (draft-ietf-oauth-client-id-metadata-document).
//!
//! The address comes from whoever opens the sign-in page, so fetching it must not reach anything
//! inside our network: only public addresses on port 443, no redirects, small and quick answers.
use super::handlers::{CLIENT_METADATA, redirects_to_file};
use crate::app::App;
use crate::error::Result;
use crate::{crypto, js, log};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::Request;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

const MAX_ADDRESS: usize = 512;
const MAX_BYTES: usize = 8 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRESH: u64 = 86_400;
/// How long the last good document stands in while its host does not answer.
const KEEP: u64 = 7 * 86_400;
/// How long a failure is remembered.
const RETRY_AFTER: u64 = 60;
const MAX_FETCHES: usize = 16;

/// Downloads under way: one for each address, and only so many at once.
pub struct Fetches {
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    slots: Semaphore,
}

impl Default for Fetches {
    fn default() -> Self {
        Fetches { gates: Mutex::default(), slots: Semaphore::new(MAX_FETCHES) }
    }
}

impl Fetches {
    fn gates(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
        self.gates.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What is known about an address.
#[derive(Serialize, Deserialize, Clone)]
struct Known {
    /// `None` when there is no usable document.
    client: Option<Value>,
    fresh_until: i64,
    keep_until: i64,
}

enum Problem {
    /// The host did not answer properly; the document may still be valid.
    Temporary(String),
    Final(String),
}

impl From<String> for Problem {
    fn from(reason: String) -> Self {
        Problem::Temporary(reason)
    }
}

fn check_status(status: u16) -> std::result::Result<(), Problem> {
    let reason = || format!("HTTP {status}");
    match status {
        200 => Ok(()),
        408 | 429 | 500.. => Err(Problem::Temporary(reason())),
        _ => Err(Problem::Final(reason())),
    }
}
const DEFAULT_FRESH: u64 = 3_600;

static TLS: LazyLock<TlsConnector> = LazyLock::new(|| {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the provider supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
});

/// The address in the only form that identifies a client: what the document repeats, byte by byte.
fn address(client_id: &str) -> Option<Url> {
    let url = Url::parse(client_id).ok().filter(|_| client_id.len() <= MAX_ADDRESS)?;
    let plain = url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
        && url.path() != "/"
        && matches!(url.host(), Some(Host::Domain(name)) if name.contains('.'));
    // Parsing normalizes, so another spelling of the same address (dot segments, case) differs.
    (plain && url.as_str() == client_id).then_some(url)
}

/// The host that vouches for a client which identifies itself with a document.
pub fn publisher(client_id: &str) -> Option<String> {
    address(client_id)?.host_str().map(str::to_owned)
}

pub fn is_address(client_id: &str) -> bool {
    client_id.starts_with("https://")
}

/// Whether an address is reachable from the public internet only.
fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (18..20).contains(&b)))
        }
        // Global unicast is 2000::/3. Of that, leave out ranges that embed IPv4 or are for documents.
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            let teredo_or_special = a == 0x2001 && b < 0x200;
            (a & 0xe000) == 0x2000
                && !teredo_or_special
                && a != 0x2002
                && !(a == 0x2001 && b == 0xdb8)
                && a != 0x3fff
                && ip != Ipv6Addr::UNSPECIFIED
        }
    }
}

/// Seconds a response may be reused; 0 when it must not be stored.
fn freshness(cache_control: &str) -> u64 {
    let directives = || cache_control.split(',').map(|d| d.trim().to_ascii_lowercase());
    if directives().any(|d| d == "no-store" || d == "no-cache") {
        return 0;
    }
    let max_age = directives().find_map(|d| d.strip_prefix("max-age=")?.parse::<u64>().ok());
    max_age.unwrap_or(DEFAULT_FRESH).min(MAX_FRESH)
}

/// Downloads a document: its text and how long it may be reused.
async fn fetch(url: &Url) -> std::result::Result<(Bytes, u64), Problem> {
    let host = url.host_str().unwrap_or_default();
    let found = tokio::net::lookup_host((host, 443)).await.map_err(|e| format!("DNS: {e}"))?;
    let found: Vec<SocketAddr> = found.collect();
    // The connection goes to the very address that was checked, so DNS cannot answer differently later.
    if found.is_empty() || !found.iter().all(|a| is_public(a.ip())) {
        return Err(Problem::Final("the host has no public address".into()));
    }
    let socket = TcpStream::connect(&found[..]).await.map_err(|e| format!("connect: {e}"))?;
    let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
    let stream = TLS.connect(name, socket).await.map_err(|e| format!("TLS: {e}"))?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(|e| e.to_string())?;
    let connection = tokio::spawn(connection);
    let answer = async {
        let target = &url[url::Position::BeforePath..];
        let request = Request::get(target)
            .header("host", host)
            .header("accept", "application/json")
            .header("user-agent", "tronsave-mcp")
            .body(Empty::<Bytes>::new())
            .map_err(|e| e.to_string())?;
        let response = sender.send_request(request).await.map_err(|e| e.to_string())?;
        check_status(response.status().as_u16())?;
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let media = header("content-type").split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        if media != "application/json" && !(media.starts_with("application/") && media.ends_with("+json")) {
            return Err(Problem::Final(format!("content type {media:?}")));
        }
        let fresh = freshness(header("cache-control"));
        let body = Limited::new(response.into_body(), MAX_BYTES).collect().await.map_err(|e| e.to_string())?;
        Ok((body.to_bytes(), fresh))
    };
    let answer = answer.await;
    connection.abort();
    answer
}

/// The client that a document describes, in the form of a registered one.
fn client(client_id: &str, document: &[u8]) -> std::result::Result<Value, String> {
    let document: Value = serde_json::from_slice(document).map_err(|e| format!("not JSON: {e}"))?;
    if document["client_id"] != client_id {
        return Err("client_id in the document is not its address".into());
    }
    let mut client = CLIENT_METADATA.parse(Some(document)).map_err(crate::schema::describe)?;
    let uris = client["redirect_uris"].as_array().map(Vec::len).unwrap_or_default();
    if uris == 0 || client["client_name"].as_str().is_none_or(str::is_empty) {
        return Err("client_name and redirect_uris are required".into());
    }
    if redirects_to_file(&client) {
        return Err("redirect_uris name a local file".into());
    }
    // A public document cannot hold a secret. PKCE protects the codes, as for other public clients.
    client["client_id"] = json!(client_id);
    Ok(client)
}

impl App {
    /// Loads the client behind an address; `None` when there is no usable document.
    pub async fn client_from_document(&self, client_id: &str) -> Result<Option<Value>> {
        let Some(url) = address(client_id) else { return Ok(None) };
        let key = format!("oauth:document:{}", crypto::sha256_hex(client_id));
        let fresh = |known: &Known| known.fresh_until > js::now_unix();
        if let Some(known) = self.store.get::<Known>(&key).await?.filter(fresh) {
            return Ok(known.client);
        }
        let gate = self.fetches.gates().entry(key.clone()).or_default().clone();
        let outcome = async {
            let _turn = gate.lock().await;
            // Whoever had the turn before may have fetched it.
            let known = self.store.get::<Known>(&key).await?;
            match known {
                Some(known) if fresh(&known) => Ok(known.client),
                known => self.refresh_document(&url, &key, known).await,
            }
        }
        .await;
        let mut gates = self.fetches.gates();
        // Nobody else waits: only the map and this call still hold it.
        if Arc::strong_count(&gate) == 2 {
            gates.remove(&key);
        }
        outcome
    }

    async fn refresh_document(&self, url: &Url, key: &str, known: Option<Known>) -> Result<Option<Value>> {
        let client_id = url.as_str();
        let slot = self.fetches.slots.acquire().await;
        let fetched = match &self.config.upstream_override {
            None => {
                let late = |_| Err(Problem::Temporary("timed out".into()));
                tokio::time::timeout(TIMEOUT, fetch(url)).await.unwrap_or_else(late)
            }
            Some(_) => match self.upstream.stand_in(client_id).await {
                Ok((status, body)) => check_status(status).map(|()| (body, DEFAULT_FRESH)),
                Err(reason) => Err(reason.into()),
            },
        };
        drop(slot);
        let now = js::now_unix();
        let parsed = fetched.and_then(|(body, fresh)| Ok((client(client_id, &body).map_err(Problem::Final)?, fresh)));
        let known = match (parsed, known) {
            // Not to be stored.
            (Ok((client, 0)), _) => return Ok(Some(client)),
            (Ok((client, fresh)), _) => {
                Known { client: Some(client), fresh_until: now + fresh as i64, keep_until: now + KEEP as i64 }
            }
            // A short outage of the host must not sign its users out.
            (Err(Problem::Temporary(reason)), Some(old)) if old.client.is_some() && old.keep_until > now => {
                log::warn("OAuth client document not reachable", || json!({ "clientId": client_id, "reason": reason }));
                Known { fresh_until: now + RETRY_AFTER as i64, ..old }
            }
            (Err(Problem::Temporary(reason) | Problem::Final(reason)), _) => {
                log::warn("OAuth client document refused", || json!({ "clientId": client_id, "reason": reason }));
                let until = now + RETRY_AFTER as i64;
                Known { client: None, fresh_until: until, keep_until: until }
            }
        };
        self.store.set(key, &known, (known.keep_until - now).max(1) as u64).await?;
        Ok(known.client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert!(address("https://app.example.com/oauth/client.json").is_some());
        for bad in [
            "http://app.example.com/c.json",
            "https://app.example.com",
            "https://app.example.com/",
            "https://app.example.com:8443/c.json",
            "https://user@app.example.com/c.json",
            "https://app.example.com/c.json#x",
            "https://app.example.com/c.json?x",
            "https://app.example.com/a/../c.json",
            "https://APP.example.com/c.json",
            "https://127.0.0.1/c.json",
            "https://[::1]/c.json",
            "https://2130706433/c.json",
            "https://localhost/c.json",
        ] {
            assert!(address(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn only_public_hosts() {
        for ip in ["8.8.8.8", "104.18.0.1", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "198.18.0.1",
            "192.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "2001::1",
            "2001:db8::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn cache_lifetimes_stay_in_bounds() {
        assert_eq!(freshness(""), 3_600);
        assert_eq!(freshness("public, max-age=7200"), 7_200);
        assert_eq!((freshness("max-age=1"), freshness("max-age=99999999")), (1, 86_400));
        assert_eq!((freshness("no-store"), freshness("max-age=0")), (0, 0));
    }

    #[tokio::test]
    async fn an_outage_of_the_host_does_not_lose_the_client() {
        // Nothing listens there.
        let vars =
            [("REDIS_URL", "memory"), ("NODE_ENV", "test"), ("TRONSAVE_UPSTREAM_OVERRIDE", "http://127.0.0.1:9")];
        let vars = vars.map(|(k, v)| (k.to_owned(), v.to_owned())).into();
        let app = App::new(crate::config::Config::parse(&vars, false).unwrap()).unwrap();
        let id = "https://app.example.com/c.json";
        let key = format!("oauth:document:{}", crypto::sha256_hex(id));
        assert!(app.client_from_document(id).await.unwrap().is_none());

        let now = js::now_unix();
        let known = Known { client: Some(json!({ "client_id": id })), fresh_until: now - 1, keep_until: now + 100 };
        app.store.set(&key, &known, 100).await.unwrap();
        assert!(app.client_from_document(id).await.unwrap().is_some());
        let known: Known = app.store.get(&key).await.unwrap().unwrap();
        assert!(known.fresh_until > now && known.keep_until == now + 100);
        assert!(app.fetches.gates().is_empty());
    }

    #[test]
    fn names_of_hosts() {
        assert_eq!(publisher("https://app.example.com/c.json").as_deref(), Some("app.example.com"));
        assert_eq!(publisher("3f2c"), None);
    }

    #[test]
    fn documents() {
        let id = "https://app.example.com/c.json";
        let parse = |document: Value| client(id, js::stringify(&document).as_bytes());
        let good = json!({ "client_id": id, "client_name": "App", "redirect_uris": ["https://app.example.com/cb"], "client_secret": "x" });
        let client = parse(good.clone()).unwrap();
        assert_eq!(client["client_name"], "App");
        assert!(client.get("client_secret").is_none());
        for (key, value) in [
            ("client_id", json!("https://other.example.com/c.json")),
            ("client_name", json!("")),
            ("redirect_uris", json!([])),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(parse(bad).is_err(), "{key}");
        }
    }
}
