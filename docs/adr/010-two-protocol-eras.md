# ADR 010: Two protocol eras on one endpoint

## Status

Accepted (2026-12, v1.7.0). Extends ADR 004 (stateless transport) and ADR 008 (OAuth).

## Context

MCP 2026-07-28 removed `initialize` and sessions: every request carries its protocol version and the
client's capabilities in `_meta`. Clients that speak both eras try the new one first and keep to it when the server
answers. Most clients in use today still speak the older versions.

A login made with `tronsave_login` was bound to `Mcp-Session-Id`, which the new version does not have.

## Decision

- Both eras share the endpoints. A request is modern when `_meta` names a protocol version, when the
  `MCP-Protocol-Version` header is `2026-07-28`, or when its method exists only there. Everything else gets exactly the
  answers of the older versions. `src/modern.rs` holds the new era, `src/mcp.rs` the old one and what they share.
- `tronsave_login` returns its `sessionId` in both eras. In the new one the tools list it as an optional argument, which
  is the pattern the specification recommends. It is a random bearer secret with the lifetime of a session.
- No list of this server changes while it runs, so it declares no `listChanged` for the new era. `subscriptions/listen`
  is acknowledged with an empty filter and ends when the server stops.
- `/.well-known/ai-catalog.json`, `/.well-known/api-catalog`, MCP Server Cards at `<endpoint>/server-card` and an Agent
  Skills index describe the server to agents before they connect. `SKILL.md` is also served over MCP
  (`io.modelcontextprotocol/skills`).
- OAuth clients may use the address of a metadata document as `client_id`. The server downloads it from public addresses
  only, on port 443, without redirects. Dynamic registration stays for clients that need it. Authorization answers carry
  `iss` (RFC 9207).

## Not adopted

| Standard | Why |
|---|---|
| A2A | The market agent runs at `https://tronsave.io/a2a`, and the AI Catalog points to it. A second one would only split it |
| MCP Apps, AG-UI, A2UI | They draw user interfaces. This server returns data, and the client decides how to show it |
| MCP Tasks | Every call answers within seconds |
| MCP Events | Order events would have to come from the TronSave backend, which does not publish them |
| Agent Client Protocol | Connects editors with coding agents |
| AP2, UCP, Agentic Commerce Protocol, x402 | They move money and need support in the TronSave backend |
| ANP | Needs decentralized identities for every caller; no client of this server uses it |

## Consequences

- The official conformance suite (`@modelcontextprotocol/conformance`) runs against both eras. The checks that remain
  open need demonstration tools that only a test server has.
- A new tool that works better with a login must be listed in `OPTIONAL_LOGIN` when its access is public.
