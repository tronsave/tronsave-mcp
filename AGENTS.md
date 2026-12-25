# Working on this repository

TronSave MCP server in Rust: one binary, no framework. The README has the layout and the settings.

## Commands

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
cargo test
cargo run -- docs    # after changing resources/tools.json, resources/*.md or tool access
```

All three must pass, and `git diff` must show no change to `docs/` afterwards.

## Rules

- `tests/fixtures/replay.json` records what existing clients receive. A difference there is a change of the public
  contract: make it only on purpose, re-record with `UPDATE_REPLAY=1 cargo test --test replay` and explain the diff.
- Requests that change something at TronSave are never sent twice. When the outcome of a write is unknown, say so.
- Never log or return API keys, signatures or session ids. Never ask for private keys.
- `src/mcp.rs` serves MCP up to 2025-11-25, `src/modern.rs` serves 2026-07-28. New behavior goes to the new version only.
- Tests use the scripted TronSave in `tests/common`. `examples/nile_e2e.rs` uses the Nile testnet. Nothing here may write
  to mainnet.
- Comments say why, in plain English, and only where the code does not.
