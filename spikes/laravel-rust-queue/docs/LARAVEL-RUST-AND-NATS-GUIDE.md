# `laravel-rust 0.1.2` + `orbit-nats` Integration Guide

This guide captures the exact recent patterns from `hardimpactdev/orbit` `main` (`#4470`, `#4472`, `#4477`, `#4489`, `#4490`, ADR 0275) and `nckrtl/conn` `main` (`#595`–`#599`, `#603`) that MUST be incorporated into `spikes/laravel-rust-queue`.

## 1. Cargo Dependency Alignment (`spikes/laravel-rust-queue/Cargo.toml`)

Replace the stale Nov-30 dependencies (`laravel-rust = "=0.1.1"`, `async-nats = "=0.51.0"`, `sha2 0.10`, `hmac 0.12`, `base64 0.22`, `getrandom 0.3`, hand-built subjects) with:

```toml
[dependencies]
# Shared NATS machine contract, subjects, receipts, crypto, and event streams (ADR 0275, #4490)
orbit-nats = { path = "../../apps/agent/crates/orbit-nats", default-features = false, features = ["crypto", "nats"] }
# Executor core (only for executor-specific helper types not owned by orbit-nats)
orbit-executor-core = { path = "../../apps/agent/crates/executor-core" }
# Same async-nats git pin used by orbit-nats and nckrtl/conn so Cargo resolves one copy
async-nats = { git = "https://github.com/nats-io/nats.rs", rev = "5e7011dcf1afc1062b19fa4e0495506a00eb3eea", default-features = false, features = ["ring", "jetstream", "kv", "nuid", "server_2_14"] }
# Hardened laravel-rust 0.1.2 (same version as nckrtl/conn conn-server)
laravel-rust = { version = "0.1.2", default-features = false, features = ["redis", "database-sqlite"] }
# Crypto/encoding aligned with laravel-rust 0.1.2 (digest 0.11 / base64 0.23 / getrandom 0.4)
sha2 = { version = "0.11", default-features = false }
hmac = { version = "0.13", default-features = false }
base64 = { version = "0.23", default-features = false, features = ["alloc"] }
hex = { version = "0.4", default-features = false, features = ["alloc"] }
getrandom = "0.4"
ed25519-dalek = { version = "2", default-features = false, features = ["std", "zeroize"] }
futures-util = "0.3"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tempfile = "3"
tracing = "0.1"
tokio = { version = "1", features = ["net", "io-util", "signal", "macros", "process", "sync", "time"] }
pcre2 = "0.2"
uuid = { version = "1", features = ["v4"] }
```

Note: `orbit-nats` itself uses `sha2 0.10` / `base64 0.22` internally; Cargo handles distinct semver majors cleanly when our crate calls `orbit_nats`'s typed APIs rather than passing raw `sha2`/`base64` types across the boundary. Verify `cargo check` and check `libsqlite3-sys` compatibility with `laravel-rust 0.1.2` (`sqlx` bundled sqlite).

## 2. Shared NATS Contract (`orbit-nats`, ADR 0275)

Read `docs/decisions/0275-share-nats-types-and-events-in-orbit-nats.md` and `apps/agent/crates/orbit-nats/src/`:
- **`orbit_nats::machine`:** Owns `OrderPayload`, `PowerCheck`, `Outcome`, `Receipt`, `Nonce`, signing & verification helpers. Never duplicate DTOs or import legacy re-exports when `orbit_nats::machine` owns the type.
- **`orbit_nats::subjects`:** Owns canonical NATS subject builders (machine orders, receipts, heartbeats, target notices, client event streams). Never construct raw `"orbit.node.{id}..."` format strings manually in `src/engine.rs` or family handlers.
- **`orbit_nats::events` / `orbit_nats::client`:** Owns target notices (`TARGET_NOTICES`), revocations, and client event stream types used by `conn-server`'s `managed/notices.rs` (moving real-time notices from Reverb to NATS). When a migrated Gateway operation broadcasts real-time notices or authority revocations, align with `orbit_nats::events` where the PHP Gateway already publishes on NATS, while keeping PHP/Reverb parity where PHP still emits Reverb broadcasts.

## 3. Hardened `laravel-rust 0.1.2` Patterns (from `nckrtl/conn` `laravel_app.rs`)

Adopt the proven `conn-server` patterns when structuring the Gateway Rust runtime:
- Boot a clonable `AppHandle` wrapping `laravel::Application` backed by SQLite (`ConnectionConfig`, `SqliteJournalMode::Wal`, `SqliteSynchronous::Normal`) or the Gateway's configured SQLite path.
- Never silently generate a fresh encryption key if the database already contains encrypted records; load `APP_KEY` / previous keys explicitly from Gateway configuration.
- Use `AppHandle::scope(...)` when running models, database queries, encryption (`laravel::crypt::Encrypter`), and HTTP routes (`laravel::routing::Routing`) from async worker tasks.
- Keep migration locks serialized (`0600` advisory lock file) if running Laravel migrations.
- Keep `src/families/<family>/mod.rs` modular: each family implements a clean trait/registration function wired into `src/families/mod.rs` so all 5 parallel migration branches compose with zero merge conflicts.

## 4. Porting Beast 4225 Gateway Hooks Cleanly

The complete Beast 4225 snapshot is archived at `origin/archive/beast-4225`. Inspect its PHP Gateway changes if needed via:
```bash
git diff $(git merge-base origin/main origin/archive/beast-4225^2)..origin/archive/beast-4225^2 -- apps/gateway/
```
Port only the clean minimal family-routing and Rust-worker bridge hooks (`RouteRustFamily`, `RustEngineWorker`, config switches) onto current `origin/main` without regressing any `main` engine or NATS changes (`#4470`–`#4490`).
