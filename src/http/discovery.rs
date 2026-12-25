//! Documents that let people, agents and crawlers find out what this server is before they connect.
use super::reply::Reply;
use crate::app::App;
use crate::skill::SKILL;
use crate::{js, mcp, modern};
use serde_json::{Value, json};

/// Where the hosted server lives. Matches the OAuth issuer when one is configured.
const HOSTED: &str = "https://mcp.tronsave.io";
const NAME: &str = "io.github.tronsave/mcp";
const DOCS: &str = "https://docs.tronsave.io/developers/api-reference/mcp";
const MARKDOWN: &str = "text/markdown; charset=utf-8";

const SERVER_CARD: &str = "application/mcp-server-card+json";
pub const SKILL_INDEX_PATH: &str = "/.well-known/agent-skills/index.json";
const SKILL_PATH: &str = "/.well-known/agent-skills/tronsave-mcp/SKILL.md";

fn public_origin(app: &App) -> &str {
    app.config.public_base_url.as_deref().unwrap_or(HOSTED)
}

fn metadata_url(base: &str) -> String {
    format!("{base}/.well-known/oauth-authorization-server")
}

/// Public metadata that browser apps may read and everyone may cache.
fn published(content_type: &str, document: &Value) -> Reply {
    Reply::text(200, content_type, js::stringify(document))
        .with("access-control-allow-origin", "*")
        .with("access-control-allow-methods", "GET")
        .with("access-control-allow-headers", "Content-Type, If-None-Match")
        .with("access-control-expose-headers", "ETag")
        .with("cache-control", "public, max-age=3600")
}

pub fn info(app: &App) -> Reply {
    let base = app.config.public_base_url.as_deref();
    Reply::json(
        200,
        &json!({
            "name": app.config.server_name,
            "version": app.config.server_version,
            "transport": "streamable-http",
            "endpoints": js::object([
                ("mainnet", Some(json!("/mcp"))),
                ("testnet", Some(json!("/testnet/mcp"))),
                ("oauthMainnet", base.map(|_| json!("/oauth/mcp"))),
                ("oauthTestnet", base.map(|_| json!("/oauth/testnet/mcp"))),
                ("legacySse", Some(json!("/sse"))),
            ]),
            "oauth": base.map(|b| json!({ "issuer": b, "metadata": metadata_url(b) })),
            "tools": app.catalog.tools.len(),
            "docs": "/quickstart",
            "connect": "/connect",
        }),
    )
}

/// Capability map for crawlers and agents (<https://llmstxt.org>).
pub fn llms_txt(app: &App) -> String {
    let origin = public_origin(app);
    let mut lines = vec![
        format!("# {}", app.config.server_name),
        String::new(),
        "> MCP server for the TronSave resource market: buy, sell, and extend TRON ENERGY/BANDWIDTH via typed tools over Streamable HTTP.".into(),
        String::new(),
        format!("Transport: Streamable HTTP. Endpoints: POST {origin}/mcp (mainnet), POST {origin}/testnet/mcp (testnet)."),
    ];
    if app.config.public_base_url.is_some() {
        lines.push(format!(
            "OAuth 2.1 sign-in (API key or TRON wallet): POST {origin}/oauth/mcp (mainnet), POST {origin}/oauth/testnet/mcp (testnet); authorization server metadata at {}.",
            metadata_url(origin)
        ));
    }
    lines.extend([
        String::new(),
        mcp::INSTRUCTIONS.to_owned(),
        String::new(),
        format!("## Tools ({})", app.catalog.tools.len()),
    ]);
    for tool in &app.catalog.tools {
        let sentence = tool.description.split_inclusive(". ").next().unwrap_or_default();
        lines.push(format!("- `{}` ({}) — {}", tool.name, tool.access.as_str(), js::trim(sentence)));
    }
    lines.extend([
        String::new(),
        "## Docs".into(),
        format!("- {DOCS}"),
        format!("- Quickstart: {origin}/quickstart.md"),
        format!("- Setup guide for Claude Code, Cursor and Claude: {origin}/connect.md"),
    ]);
    lines.join("\n")
}

/// Metadata for automated MCP discovery.
pub fn mcp_json(app: &App) -> Reply {
    let origin = public_origin(app);
    let oauth = app.config.public_base_url.is_some();
    let url = |path: &str| json!(format!("{origin}{path}"));
    let value = js::object([
        ("name", Some(json!(NAME))),
        ("title", Some(json!("TronSave MCP"))),
        ("version", Some(json!(app.config.server_version))),
        (
            "description",
            Some(json!(
                "MCP server for the TronSave resource market: buy, sell, and extend TRON ENERGY/BANDWIDTH via typed tools over Streamable HTTP."
            )),
        ),
        ("instructions", Some(json!(mcp::INSTRUCTIONS))),
        ("transport", Some(json!("streamable-http"))),
        (
            "endpoints",
            Some(js::object([
                ("mainnet", Some(url("/mcp"))),
                ("testnet", Some(url("/testnet/mcp"))),
                ("oauthMainnet", oauth.then(|| url("/oauth/mcp"))),
                ("oauthTestnet", oauth.then(|| url("/oauth/testnet/mcp"))),
            ])),
        ),
        ("authorization", oauth.then(|| json!({ "type": "oauth2", "metadata": metadata_url(origin) }))),
        ("documentation", Some(json!(DOCS))),
        ("tools", Some(app.catalog.tools.iter().map(|t| json!(t.name)).collect())),
    ]);
    Reply::json(200, &value)
}

/// MCP Server Card of one endpoint, at the reserved place `<endpoint>/server-card`.
pub fn server_card(app: &App, testnet: bool, oauth: bool) -> Reply {
    let origin = public_origin(app);
    let path = endpoint(testnet, oauth);
    let network = if testnet { "Nile testnet" } else { "mainnet" };
    let versions: Vec<_> = modern::VERSIONS.iter().chain(&mcp::PROTOCOL_VERSIONS).collect();
    let key = json!([{
        "name": "Authorization",
        "description": "`ApiKey <key>` with a TronSave API key. Without it, market data and on-chain purchases still work.",
        "isRequired": false,
        "isSecret": true,
        "placeholder": "ApiKey <key>",
    }]);
    let remote = js::object([
        ("type", Some(json!("streamable-http"))),
        ("url", Some(json!(format!("{origin}{path}")))),
        ("headers", (!oauth).then_some(key)),
        ("supportedProtocolVersions", Some(json!(versions))),
    ]);
    let card = json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/v1/server-card.schema.json",
        "name": if testnet { format!("{NAME}-testnet") } else { NAME.to_owned() },
        "version": app.config.server_version,
        "title": if testnet { "TronSave (Nile testnet)" } else { "TronSave" },
        "description": format!("Rent TRON energy and bandwidth: quotes, orders, auto-buy and account tools ({network})."),
        "websiteUrl": "https://tronsave.io",
        "repository": { "url": "https://github.com/tronsave/tronsave-mcp", "source": "github" },
        "icons": app.server.server_info["icons"],
        "remotes": [remote],
    });
    published(SERVER_CARD, &card)
}

fn endpoint(testnet: bool, oauth: bool) -> &'static str {
    match (testnet, oauth) {
        (false, false) => "/mcp",
        (true, false) => "/testnet/mcp",
        (false, true) => "/oauth/mcp",
        (true, true) => "/oauth/testnet/mcp",
    }
}

/// AI Catalog (<https://github.com/Agent-Card/ai-catalog>): everything an agent can use here.
pub fn ai_catalog(app: &App) -> Reply {
    let origin = public_origin(app);
    let version = &app.config.server_version;
    let host = origin.split_once("://").map_or(origin, |(_, host)| host).replace(':', ".");
    // The publisher of the hosted server is the company, not the host name.
    let publisher = if origin == HOSTED { "tronsave.io" } else { &host };
    let mut entries = vec![];
    for (name, title, path, version) in [
        ("mcp:tronsave", "TronSave MCP Server", "/mcp/server-card", Some(version)),
        ("mcp:tronsave-testnet", "TronSave MCP Server (Nile testnet)", "/testnet/mcp/server-card", Some(version)),
    ] {
        entries.push(js::object([
            ("identifier", Some(json!(format!("urn:air:{publisher}:{name}")))),
            ("displayName", Some(json!(title))),
            ("type", Some(json!(SERVER_CARD))),
            ("url", Some(json!(format!("{origin}{path}")))),
            ("version", version.map(|v| json!(v))),
            ("tags", Some(json!(["tron", "energy", "bandwidth", "trx", "mcp"]))),
        ]));
    }
    entries.push(json!({
        "identifier": format!("urn:air:{publisher}:skill:{}", SKILL.name()),
        "displayName": "TronSave MCP skill",
        "type": "application/agent-skills+md",
        "url": format!("{origin}{SKILL_PATH}"),
        "description": SKILL.description(),
        "digest": SKILL.digest(),
        "tags": ["tron", "energy", "skill", "mcp"],
    }));
    if origin == HOSTED {
        entries.push(json!({
            "identifier": "urn:air:tronsave.io:a2a:market",
            "displayName": "TronSave Market Agent",
            "type": "application/a2a-agent-card+json",
            "url": "https://tronsave.io/.well-known/agent-card.json",
            "description": "Read-only A2A agent for the TronSave market: quotes, prices, order book and market overview.",
            "tags": ["tron", "energy", "bandwidth", "market-data", "a2a"],
        }));
    }
    let catalog = json!({
        "specVersion": "1.0",
        "host": {
            "displayName": "TronSave",
            "identifier": "did:web:tronsave.io",
            "documentationUrl": DOCS,
            "logoUrl": app.server.server_info["icons"][0]["src"],
        },
        "entries": entries,
    });
    published("application/ai-catalog+json", &catalog)
}

/// API catalog (RFC 9727): a link set from each endpoint to its descriptions.
pub fn api_catalog(app: &App) -> Reply {
    let origin = public_origin(app);
    let link = |path: &str, media: &str| json!({ "href": format!("{origin}{path}"), "type": media });
    let mut linkset = vec![];
    for (testnet, oauth) in [(false, false), (true, false), (false, true), (true, true)] {
        if oauth && app.config.public_base_url.is_none() {
            continue;
        }
        let path = endpoint(testnet, oauth);
        linkset.push(json!({
            "anchor": format!("{origin}{path}"),
            "service-desc": [link(&format!("{path}/server-card"), SERVER_CARD)],
            "service-doc": [{ "href": DOCS, "type": "text/html" }, link("/quickstart", "text/markdown")],
            "service-meta": [link("/llms.txt", "text/plain")],
            "status": [link("/healthz", "application/json")],
        }));
    }
    let media = "application/linkset+json; profile=\"https://www.rfc-editor.org/info/rfc9727\"";
    published(media, &json!({ "linkset": linkset }))
}

/// Agent Skills index, version 0.2.0.
pub fn skill_index(app: &App) -> Reply {
    let index = json!({
        "$schema": "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
        "skills": [{
            "name": SKILL.name(),
            "type": "skill-md",
            "description": SKILL.description(),
            "url": format!("{}{SKILL_PATH}", public_origin(app)),
            "digest": SKILL.digest(),
        }],
    });
    published("application/json; charset=utf-8", &index)
}

pub fn skill() -> Reply {
    Reply::text(200, MARKDOWN, SKILL.text)
        .with("access-control-allow-origin", "*")
        .with("cache-control", "public, max-age=3600")
}

/// The contact for security reports is kept in one place.
pub fn security_txt() -> Reply {
    Reply::redirect("https://tronsave.io/.well-known/security.txt")
}
