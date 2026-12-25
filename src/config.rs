//! Typed configuration, parsed once at startup from the environment (and a local `.env`).
use std::collections::HashMap;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    pub const ALL: [Network; 2] = [Network::Mainnet, Network::Testnet];

    pub fn as_str(self) -> &'static str {
        match self {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|n| n.as_str() == s)
    }
    pub fn graphql_url(self) -> &'static str {
        match self {
            Network::Mainnet => "https://api-dashboard.tronsave.io/graphql",
            Network::Testnet => "https://api-dashboard-dev.tronsave.io/graphql",
        }
    }
    pub fn rest_base(self) -> &'static str {
        match self {
            Network::Mainnet => "https://api.tronsave.io",
            Network::Testnet => "https://api-dev.tronsave.io",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Http,
    Stdio,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum LogLevel {
    Trace = 10,
    Debug = 20,
    Info = 30,
    Warn = 40,
    Error = 50,
    Fatal = 60,
    Silent = 100,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    /// Port of the health listener for monitoring; unset = off. Never expose it publicly.
    pub health_port: Option<u16>,
    /// Address the health listener binds to.
    pub health_host: String,
    pub production: bool,
    pub redis_url: String,
    pub server_name: String,
    pub server_version: String,
    pub graphql_timeout_ms: u64,
    pub rest_timeout_ms: u64,
    pub rest_retries: u32,
    pub sign_message_ttl: u64,
    pub session_ttl: u64,
    /// Maximum age of a signed timestamp. Bounds replay of a leaked signature.
    pub signature_max_age: i64,
    pub log_level: LogLevel,
    pub pretty_logs: bool,
    /// How long a verified API key or signature header is remembered.
    pub auth_cache_ttl: i64,
    pub readiness_timeout_ms: u64,
    /// Public origin. Enables the OAuth 2.1 authorization server; unset = OAuth disabled.
    pub public_base_url: Option<String>,
    pub oauth_access_ttl: i64,
    pub oauth_refresh_ttl: i64,
    /// Reverse-proxy hops in front of the server (rate limits use the client IP).
    pub trust_proxy: usize,
    /// When set, `GET /metrics` requires `Authorization: Bearer <token>`.
    pub metrics_token: Option<String>,
    pub transport: Transport,
    /// stdio only.
    pub stdio_network: Network,
    /// stdio only.
    pub stdio_api_key: Option<String>,
    /// Tests only: sends upstream calls to `<loopback origin>/<original host>/<path>`.
    pub upstream_override: Option<String>,
}

type Vars = HashMap<String, String>;

fn integer<T: TryFrom<i64>>(vars: &Vars, key: &str, default: i64, min: i64) -> Result<T, String> {
    let value = match vars.get(key) {
        None => default,
        Some(raw) if raw.trim().is_empty() => 0,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(n) if n.fract() == 0.0 && n.abs() < 9e15 => n as i64,
            _ => return Err(format!("{key}: expected an integer, received {raw:?}")),
        },
    };
    if value < min {
        return Err(format!("{key}: must be at least {min}"));
    }
    T::try_from(value).map_err(|_| format!("{key}: out of range"))
}

fn choice<T: Copy>(vars: &Vars, key: &str, default: T, options: &[(&str, T)]) -> Result<T, String> {
    let Some(raw) = vars.get(key) else { return Ok(default) };
    options.iter().find(|(name, _)| name == raw).map(|(_, v)| *v).ok_or_else(|| {
        let names: Vec<_> = options.iter().map(|(n, _)| *n).collect();
        format!("{key}: expected one of {}", names.join("|"))
    })
}

impl Config {
    pub fn parse(vars: &Vars, stdio: bool) -> Result<Self, String> {
        let text = |key: &str, default: &str| vars.get(key).cloned().unwrap_or_else(|| default.to_owned());
        let filled = |key: &str| vars.get(key).filter(|v| !v.is_empty()).cloned();
        let public_base_url = match filled("PUBLIC_BASE_URL") {
            None => None,
            Some(raw) => {
                let url = url::Url::parse(raw.trim()).map_err(|_| "PUBLIC_BASE_URL: Invalid URL".to_owned())?;
                let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
                if url.scheme() != "https" && !local {
                    return Err("PUBLIC_BASE_URL: Issuer URL must be HTTPS".into());
                }
                if url.fragment().is_some() || url.query().is_some() {
                    return Err("PUBLIC_BASE_URL: must not have a query string or fragment".into());
                }
                Some(raw.trim().trim_end_matches('/').to_owned())
            }
        };
        let metrics_token = filled("METRICS_TOKEN");
        if metrics_token.as_ref().is_some_and(|t| t.encode_utf16().count() < 16) {
            return Err("METRICS_TOKEN: must have at least 16 characters".into());
        }
        let upstream_override = filled("TRONSAVE_UPSTREAM_OVERRIDE");
        if upstream_override.as_ref().is_some_and(|u| !u.starts_with("http://127.0.0.1:")) {
            return Err("TRONSAVE_UPSTREAM_OVERRIDE: only http://127.0.0.1:<port> is accepted".into());
        }
        let environment = choice(
            vars,
            "NODE_ENV",
            "development",
            &[("development", "development"), ("production", "production"), ("test", "test")],
        )?;
        Ok(Config {
            port: integer(vars, "MCP_PORT", 3000, 1)?,
            health_port: filled("MCP_HEALTH_PORT").map(|_| integer(vars, "MCP_HEALTH_PORT", 0, 1)).transpose()?,
            health_host: text("MCP_HEALTH_HOST", "127.0.0.1"),
            production: environment == "production",
            redis_url: text("REDIS_URL", if stdio { "memory" } else { "redis://localhost:6379" }),
            server_name: text("MCP_SERVER_NAME", "TronSave MCP Server"),
            server_version: text("MCP_SERVER_VERSION", VERSION),
            graphql_timeout_ms: integer(vars, "GRAPHQL_TIMEOUT_MS", 10_000, 1)?,
            rest_timeout_ms: integer(vars, "REST_TIMEOUT_MS", 10_000, 1)?,
            rest_retries: integer(vars, "REST_RETRIES", 2, 0)?,
            sign_message_ttl: integer(vars, "SIGN_MESSAGE_TTL_SECONDS", 300, 1)?,
            session_ttl: integer(vars, "SESSION_TTL_SECONDS", 86_400, 1)?,
            signature_max_age: integer(vars, "SIGNATURE_MAX_AGE_SECONDS", 86_400, 1)?,
            log_level: choice(
                vars,
                "LOG_LEVEL",
                LogLevel::Info,
                &[
                    ("fatal", LogLevel::Fatal),
                    ("error", LogLevel::Error),
                    ("warn", LogLevel::Warn),
                    ("info", LogLevel::Info),
                    ("debug", LogLevel::Debug),
                    ("trace", LogLevel::Trace),
                    ("silent", LogLevel::Silent),
                ],
            )?,
            pretty_logs: environment == "development",
            auth_cache_ttl: integer(vars, "AUTH_VERIFY_CACHE_TTL_SECONDS", 60, 1)?,
            readiness_timeout_ms: integer(vars, "READINESS_UPSTREAM_TIMEOUT_MS", 2_000, 1)?,
            public_base_url,
            oauth_access_ttl: integer(vars, "OAUTH_ACCESS_TOKEN_TTL_SECONDS", 3_600, 1)?,
            oauth_refresh_ttl: integer(vars, "OAUTH_REFRESH_TOKEN_TTL_SECONDS", 30 * 86_400, 1)?,
            trust_proxy: integer(vars, "TRUST_PROXY", 1, 0)?,
            metrics_token,
            transport: if stdio { Transport::Stdio } else { Transport::Http },
            stdio_network: choice(
                vars,
                "TRONSAVE_NETWORK",
                Network::Mainnet,
                &[("mainnet", Network::Mainnet), ("testnet", Network::Testnet)],
            )?,
            stdio_api_key: filled("TRONSAVE_API_KEY"),
            upstream_override,
        })
    }

    /// Process environment first, then `.env` in the working directory for keys that are not set.
    pub fn from_env(stdio: bool) -> Result<Self, String> {
        let mut vars: Vars = std::fs::read_to_string(".env").map(|s| parse_dotenv(&s)).unwrap_or_default();
        vars.extend(std::env::vars());
        Self::parse(&vars, stdio).map_err(|e| format!("Invalid environment variables: {e}"))
    }
}

/// `KEY=value` lines with optional `export`, quotes and trailing ` # comments`.
fn parse_dotenv(text: &str) -> Vars {
    let mut out = Vars::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, raw)) = line.split_once('=') else { continue };
        let (key, raw) = (key.trim(), raw.trim());
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        let quoted = ['"', '\'', '`'].into_iter().find_map(|q| {
            let rest = raw.strip_prefix(q)?;
            Some((q, &rest[..rest.find(q)?]))
        });
        let value = match quoted {
            Some(('"', v)) => v.replace("\\n", "\n").replace("\\r", "\r"),
            Some((_, v)) => v.to_owned(),
            None => raw.split('#').next().unwrap_or("").trim().to_owned(),
        };
        out.insert(key.to_owned(), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pairs: &[(&str, &str)]) -> Result<Config, String> {
        Config::parse(&pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), false)
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let c = parse(&[]).unwrap();
        assert_eq!((c.port, c.rest_retries, c.trust_proxy), (3000, 2, 1));
        assert_eq!((c.session_ttl, c.signature_max_age, c.auth_cache_ttl), (86_400, 86_400, 60));
        assert_eq!((c.oauth_access_ttl, c.oauth_refresh_ttl), (3_600, 2_592_000));
        assert_eq!(c.redis_url, "redis://localhost:6379");
        assert_eq!(Config::parse(&Vars::new(), true).unwrap().redis_url, "memory");
    }

    #[test]
    fn rejects_bad_values() {
        for (k, v) in [
            ("MCP_PORT", "0"),
            ("MCP_PORT", "abc"),
            ("LOG_LEVEL", "loud"),
            ("METRICS_TOKEN", "short"),
            ("PUBLIC_BASE_URL", "http://mcp.example.com"),
            ("PUBLIC_BASE_URL", "nope"),
            ("TRONSAVE_UPSTREAM_OVERRIDE", "https://evil.example"),
        ] {
            assert!(parse(&[(k, v)]).is_err(), "{k}={v}");
        }
    }

    #[test]
    fn empty_strings_mean_unset_and_trailing_slashes_go() {
        let c = parse(&[("PUBLIC_BASE_URL", ""), ("METRICS_TOKEN", ""), ("TRONSAVE_API_KEY", "")]).unwrap();
        assert!(c.public_base_url.is_none() && c.metrics_token.is_none() && c.stdio_api_key.is_none());
        let c = parse(&[("PUBLIC_BASE_URL", "https://mcp.example.com//")]).unwrap();
        assert_eq!(c.public_base_url.unwrap(), "https://mcp.example.com");
    }

    #[test]
    fn dotenv_syntax() {
        let v = parse_dotenv("# c\nA=1 # x\nexport B=\"two # 2\"\nC='x'\nbad\nD=");
        assert_eq!((&*v["A"], &*v["B"], &*v["C"], &*v["D"]), ("1", "two # 2", "x", ""));
    }
}
