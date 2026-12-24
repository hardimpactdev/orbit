# Conn Server

Paths here start in `conn/apps/server/`. This workspace has its own lockfile and toolchain. `README.md` explains the crates and the wire. `docs/scope.md` says what the server serves and what it skips on purpose.

## Rules

- **Memory first.** One tokio thread, no worker pool. Anything that blocks (`std::fs`, processes, SQLite, `flock`, `fsync`) runs on `spawn_blocking`. No cache, buffer, map or queue grows without a bound.
- **A panic stops the server** (`panic = "abort"`). No `unwrap`, `expect`, indexing or slicing on anything a client, provider, `git`, file or stored row can influence. `unsafe` is forbidden.
- **Providers only through their official interface.** Never write a vendor SDK's private protocol, set its identity markers, read its credentials or call its API. A new SDK provider is one more driver in `helpers/sdk-host` (`PROTOCOL.md`).
- A method the server does not serve stays unregistered and answers "not supported". Advertise a capability only when it is served.
- Orbit reads `/api/orbit/*` from other crates: check `crates/proto/src/conn.rs`, `crates/agent/src/conn_relay/` and `crates/ext-tasks/src/teardown.rs` at the repository root when those answers change.
- Steer fallback commits use separate admission and execution locks; keep the commit callback independent of Tokio and provider state (SQLite interrupt alone is not a commit fence).
- A dependency costs binary size and memory. State both when you add one.
- Generated files: `crates/conn-gateway-api/src/{types,ops}.rs` regenerate from Orbit's `docs/openapi.json` via `dev/regenerate-gateway-api-pins.sh` at the repo root. Conn maintains [Frozen files](README.md#frozen-files) by hand (`crates/conn-contract/src/generated.rs` is hand-owned; update `methods.json` and `sampled.jsonl` with new methods).

## Providers

| Provider | Official interface | Here |
| --- | --- | --- |
| Claude | `@anthropic-ai/claude-agent-sdk` | `crates/conn-provider-claude` + `helpers/sdk-host` |
| Codex | `codex app-server`, JSON-RPC over stdio | `crates/conn-provider-codex` |
| Cursor, OpenCode, Muse | Vendor SDK | Not built; go in `helpers/sdk-host` |
| Grok, Antigravity, ACP | ACP over stdio | `crates/conn-provider-acp` |

## Safety

- The default base folder is `~/.t3`. Every test, script and manual run passes `--state-dir <temporary folder>`.
- Runs started by cargo are sealed (`.cargo/config.toml` -> `tools/cargo-runner`): throwaway `HOME`, allow-listed env (`tools/sealed-env.mjs`), no provider or host CLI on `PATH` (`conn_support::spawn_guard`). `CONN_UNSEALED=1` is only for live tests and manual runs. Never put it in a script.
- Never read or change provider, `gh` or `git` settings on the machine. Tests call no live model.
- Follow [Conn build safety](../../AGENTS.md#build-safety) and [rust-build-hygiene](../../../.agents/skills/rust-build-hygiene/SKILL.md). Stop only processes you started, by PID.

## Where things go

| To add | Put it in | Notes |
| --- | --- | --- |
| An RPC method in an existing area | that area's file in `crates/conn-server/src/methods/` | the method table checks the tag, the kind and the scope against the contract at start |
| A new area | a new file there, and one line in `methods/mod.rs` | |
| A feature service (state that methods, `/mcp` tools or the engine host share) | one field in `Deps` (`crates/conn-server/src/methods/mod.rs`) wired in `crates/conn-server/src/serve.rs`, with application models and tables in `<state-dir>/app.sqlite` owned by `laravel-rust` (`crates/conn-server/src/laravel_app.rs`) alongside `engine.sqlite` | `Deps`, the engine host and `/mcp` share the same handle |
| A part that must stop | one line in `stop_in_order` in `crates/conn-server/src/serve.rs` | say why it sits where it does |
| An engine command or event | `crates/conn-engine` (`commands/`, `runner.rs`, `store/`) | |
| An `/mcp` tool | `crates/conn-mcp/src/tools/` and its row in the hand-owned catalog | |
| A provider | a crate that implements `Provider` and `Session` from `crates/conn-provider`; shared parts go in `crates/conn-provider-support` | [Providers](#providers) |
| A settings rule | `crates/conn-server/src/settings.rs` | |
| A capability or `ServerConfig` flag | `capabilities` / `config_flags` in `crates/conn-server/src/environment.rs`; a capability also has its row in `crates/conn-server/tools/capabilities.json` | Give a reason for disabling a registered capability. Enable a capability only if it has registered methods. |
| A source control rule the engine needs too | `crates/conn-source-control-core`: text in, text out | the engine depends on no feature crate |
| A helper two crates need (time, hex, base64, HMAC, atomic file write, ids) | `crates/conn-support`: small shared helpers (`base64`, `sha2`, `uuid`, `getrandom`, etc.), no async, no state | |
| A dependency | the workspace `Cargo.toml` | state why and what it costs |
