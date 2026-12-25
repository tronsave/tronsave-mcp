# ADR 009: Rust implementation

## Status

Accepted (2026-12, v1.6.0). Supersedes ADR 003 (Vitest) and the implementation parts of ADR 002 and
ADR 006; the contracts of the other ADRs are unchanged.

## Context

The TypeScript server handled about 130 requests per second on one core, needed about 145 MB idle and
half a second to start. Almost all of that time went into building the MCP server object, its 53 tools
and their JSON schemas for every stateless request.

## Decision

- One Rust binary on tokio and hyper, without a web or MCP framework: the server speaks a small, fixed
  part of MCP, and owning it keeps the bytes on the wire identical to 1.5.2.
- The tool catalog (`resources/tools.json`) is data: names, descriptions, input and output schemas,
  annotations and auth mode. `tools/list` is rendered once at startup. `src/schema.rs` validates and
  normalizes arguments with the semantics and messages the previous validator (zod) had.
- Upstream GraphQL documents live in `resources/graphql/`.
- Redis keys and values keep their 1.5.2 format, so either version can take over the other's sessions,
  logins and OAuth tokens. Rolling back needs no data change.
- Subcommands: `http` (default), `stdio`, `healthcheck` (used by the container, which has no shell) and
  `docs` (writes the generated docs).

## How compatibility is kept

- `tests/fixtures/replay.json`: 512 requests with the answers and upstream calls recorded from 1.5.2.
- `tests/fixtures/schemas.jsonl`: 1,632 argument sets with the verdicts and messages of 1.5.2.
- `examples/nile_e2e.rs`: every tool family against TronSave testnet with a real wallet.

## Consequences

- Changing a contract on purpose means updating the recordings: `UPDATE_REPLAY=1 cargo test --test replay`
  re-records them, and the diff shows exactly what clients will see.
- The package can no longer be installed with npm; self-hosting uses Docker or `cargo install`.
