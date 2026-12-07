# Moving the Omega Gateway onto laravel-rust

Research date 2026-12-07. Sources:

- laravel-rust 0.1.4 from crates.io (`laravel-rust` on crates.io, repository `github.com/laravel/rust-framework`). The crate ships its docs in `docs/`. Local copy: `~/.cargo/registry/src/index.crates.io-*/laravel-rust-0.1.4`. Versions 0.1.2 and 0.1.3 are also cached.
- The old Rust Gateway: `apps/gateway-rust` on `feat/gateway-rust-migration` (`e3644ad`) in `hardimpactdev/orbit`. Its `Cargo.toml` pins `laravel-rust = { version = "0.1.2", default-features = false, features = ["redis", "database-sqlite"] }`, from crates.io, not a git or path dependency.
- The Omega Gateway: `crates/gateway` at `ef00471` (9,765 lines with tests, 80 tests, 51 handlers, 90 `state.db.lock()` call sites).
- `dev/reuse-audit.md`.

## Answer

**laravel-rust fits.** It is built on axum and tokio, which Omega already uses. It supports SQLite with WAL mode, which the old Gateway proved. Its `Encrypted<T>` column type does what Nick asked for secrets. Its test harness gives each test its own SQLite copy. Moving costs about 4,500 changed lines in four PRs, about 3 to 5 agent-days. No blocker stops it. The main risks are the toolchain (Rust 1.99 or later), a longer cold build, and laravel-rust reading Laravel's environment variable names. Each has a known fix, listed below.

Moving does **not** make the old Gateway's handlers portable as they are. They copy PHP quirks, read the PHP schema and check the WireGuard peer. What the move does give: the old **support code** (crypt use, SQLite setup, console commands, test patterns) and several **modules** for slices 2 to 4 now port with small changes, where the audit said "adapt" or "replace `laravel::crypt`".

## 1. What laravel-rust gives

| Area | What it has | Use in Omega |
| --- | --- | --- |
| Routing | `with_routing`, `routing.api(...)` groups, route parameters, resource routes, `/health` route, CORS. Any axum extractor works in a handler. | Replace the axum `Router` in `api/mod.rs`. Handlers can keep axum's `Json`, `Path` and `Query` at first. |
| Middleware | Global, per-route and group middleware; any Tower layer; body size limits, timeouts, rate limits; trusted hosts. | Bearer check as a group middleware or a `RequestGuard`. Set `config.app.url` to the listen address, or `TrustHosts` answers 400 (old Gateway, `main.rs`). |
| Validation | `#[laravel::input]` with `Valid<T>`, rules, nested objects, lists, custom rules. A JSON client gets 422 with `{message, errors}`. | Later, and only behind Omega's error envelope. Its 422 shape is not Orbit's `{"error":{code,message}}`. |
| Models and casts | `#[model]`, `create!`, `update!`, typed columns, `Enum`, `db::Json`, timestamps, `PasswordHash`, `RememberToken`, **`Encrypted<T>`**. | `Encrypted<String>` for passwords and secrets; `Encrypted<serde_json::Value>` or `Encrypted<db::Json type>` for maps. |
| Encryption and keys | `laravel::crypt`: AES-256-CBC (default), AES-128-CBC, AES-128-GCM, AES-256-GCM, with a MAC. Key in `APP_KEY`; rotation through `APP_PREVIOUS_KEYS`; `uses_previous_key()` finds rows to re-encrypt. The test suite checks the format against PHP Laravel's ciphertext. | All secret columns. Keep the default AES-256-CBC: then Omega reads PHP Gateway ciphertext with the PHP `APP_KEY`, which helps a later data import. |
| Queries | `db::query!`, query builder, `FromRow`, `RETURNING`, transactions with after-commit hooks, several named connections, native sqlx access. | Replaces rusqlite. All calls become `async`. |
| Migrations | Rust files in `database/migrations`, embedded by `migrations!`; each runs in a transaction on SQLite; `migrations` table; `queue::tables!()`, `cache::tables!()`. | Replaces the `MIGRATIONS` array and `PRAGMA user_version`. |
| Queues and jobs | Drivers `database`, `redis`, `sqs`, `sync`, `discard`. Retries, timeouts, job middleware, chains, batches, failed jobs, `queue:work`. | Not needed for the move. The `database` driver on SQLite can later make Operations survive a restart, with no Redis. |
| Events and broadcasting | Events and queued listeners; broadcasting over the Pusher protocol; a `reverb` feature with its own WebSocket server. | Not needed now. Omega runs Reverb on nodes. |
| Tasks | `task::background` (graceful shutdown waits for it), `task::spawn`, ticks. | Operation jobs and the heartbeat listener. |
| Config and env | `Application::configure()`, `replace_env`, `with_config`, `with_services` (container singletons), `booted`, `with_commands`. | Keep `ORBIT_*` names; pass only `APP_KEY`, `APP_CIPHER`, `APP_PREVIOUS_KEYS` through. |
| Testing | `#[laravel::test]`, an `Application` per test, HTTP request helpers and JSON assertions, `refresh_database` (each test gets a numbered SQLite file copy and runs in a rolled-back transaction), fakes, time travel, console command tests. | The 80 Gateway tests. |

**Database drivers:** PostgreSQL, MySQL, MariaDB and SQLite, each a Cargo feature (`database-sqlite`). SQLite works with `ConnectionConfig::sqlite(SqliteConnectOptions)`. The old Gateway sets WAL, `synchronous = NORMAL` and a 5 s busy timeout this way:

```rust
DatabaseConnection::sqlite(
    SqliteConnectOptions::new()
        .filename(&gateway_db)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5)),
)
```

sqlx turns SQLite foreign keys on by default. The documentation does not mention WAL; the old Gateway's code is the proof.

**Limits that matter here:**

- An `Encrypted<T>` column cannot be filtered by value, because each encryption gives a new ciphertext. Look secrets up through a hash column.
- `Encrypted<T>` does not implement `Serialize`, and `#[model]` refuses it without `#[serde(skip)]`. This matches Omega's rule that responses never show secrets.
- `refresh_database` copies a SQLite file per test. Rows a test writes are not visible to another process.

## 2. The old Gateway and what becomes portable

### How the old Gateway uses laravel-rust

The old Gateway (`apps/gateway-rust/src`, 3,209 files on the branch, most of them proofs and reviews) uses only part of the framework:

- **Application and config:** `Application::configure().replace_env(...)` with only the encryption variables, explicit SQLite connections (`gateway`, the PHP file; `native`, its own file), the Redis queue, the database cache store and `config.app.url` (`main.rs` 618–735).
- **Routing:** `with_routing` with `routing.api` and `routing.routes`, about 20 process modes chosen by flags and sockets (`main.rs` 750–880). Handlers take axum extractors (`ConnectInfo`, `Path`, `RawQuery`, `HeaderMap`) and return `axum::Response`.
- **Database:** raw `laravel::db::connection("gateway")?.query(...)` in 149 files, on the PHP schema. **No `#[model]`, no migrations, no `Valid<T>`, no `Encrypted<T>`.**
- **Encryption:** `laravel::crypt::{encrypt_string, decrypt_string}` in 30 files, on values PHP encrypted (environment values, Vault passwords, metrics credentials, grants).
- **Queue:** one job on the Redis queue (the overdue alert spike).
- **NATS:** `async-nats` in console commands (`engine:consume`, `bus:tap`) beside the framework, with `laravel::task::spawn` for side loops.

So the reason the audit gave still holds for most handlers. They are not bound to laravel-rust as such. They are bound to PHP: PHP admits the request and holds the fence, the rows have PHP's columns, errors copy Laravel's MessageBag, and input copies PHP limits (`max_input_vars`, PCRE2). Being on the same framework removes only the runtime gap: `laravel::Result`, `laravel::db`, `laravel::crypt`, the axum types and the test harness become the same.

### What becomes portable after the move

Code that only needed the framework now comes over with small changes. Code bound to PHP admission, receipt plans or Swamp stays not usable.

| Old module | Slice item | Before (audit) | After the move | Work left |
| --- | --- | --- | --- | --- |
| `gw:families/instance/environment.rs` (240 lines: `put_many`, key rules, size budget, encrypted merge, its tests) | `env:update`, `instance.sync_environment` (4); `instance:database:add`, `instance:websocket:add` (2) | adapt; replace `laravel::crypt` | **nearly as is** | Point it at an Omega `instance_environment` table with the same per-key encrypted rows. Change the error shape from PHP's to `ApiError`. |
| `gw:github_app.rs` (175 lines: App JWT, `repository_token`) | `github:token` (4) | port minus the settings read | **as is** | `jwt_from_settings` reads an encrypted setting through `laravel::db` and `crypt`; give Omega a `settings` table with an `Encrypted` value. |
| `gw:mcp.rs` (446 lines) | `mcp:tools` (4) | adapt | **adapt, smaller** | Same handler and response types. Replace the fixed tool list with the route table. |
| `gw:operation_show.rs` (`summary`, `public_input`) | Operation view (all slices) | adapt (view only) | **as is for the pure functions** | Map the PHP columns to Omega's `operations` row. |
| `gw:public_http.rs` (`idempotency_key`, `operation_fingerprint`, `operation_replay`) | Idempotency-Key for Conn `instance:create` retries (4) | adapt | **adapt, smaller** | Same `laravel::db` calls. Needs an `idempotency_key` and `fingerprint` column on `operations`. Drop the PHP number quirks. |
| `gw:activity_list.rs`, `gw:activity_http.rs`, `gw:read_audit.rs` | `activity:list`, `activity:show` (3) | adapt | **adapt, smaller** | Create an `activities` table with PHP's column names, so the queries come over. Drop the WireGuard peer check (bearer auth for now), PHP input bounds and the PCRE2 sanitizer (use `crates:contract/src/redact.rs`, as the audit says). |
| `gw:families/core_ops/websocket_admission/rotation.rs` (169 lines) | `websocket-app-rotate` | take the rules | **nearly as is** | One `laravel::db` call; rewrite it for `websocket_apps` with `Encrypted` secrets. |
| `gw:families/database/user_create.rs` (`scram`) | `database-user-create` | keep one copy | unchanged | Pure function; framework does not matter. |
| `gw:families/database/validation.rs`, `public_*.rs` | database endpoints | keep new | unchanged | Copies Laravel MessageBag quirks; Omega's validation is already ported from PHP. |
| `gw:route_create.rs`, `gw:route_*`, `gw:families/*/receipt_plan`, `gw:engine.rs`, `gw:families/node_tool/*`, `gw:families/instance/{create,clone,...}` | routes, nodes, instances | not usable | **still not usable** | Receipt plans and fences that PHP admits and Swamp runs. |
| Support code: `main.rs` app setup (`replace_env`, SQLite options, `config.app.url`), console command pattern, crypt test setup (`config.app.key = Encrypter::generate_key(...)`) | the move itself | — | **copy** | Use as the template for steps 1 to 4. |

The slice 1 items Omega already built (node, Operation, gateway status, Project and Project processes, Instance and setup steps, Route, database, WebSocket) stay Omega code. The old Gateway has no laravel-rust handlers for them that beat Omega's; the audit found the same.

## 3. Move plan

Rules for every step: each PR keeps every endpoint's path, status codes and JSON body, and keeps all 80 tests passing (rewritten to the new harness where needed). Each PR gets an independent review before merge.

### Step 0. Check the base (half a day, no PR or a small one)

- Add `rust-toolchain.toml` with `1.100.1`, the toolchain of the dev instance. laravel-rust 0.1.4 needs Rust 1.99 or later; Nick's Mac has 1.95.
- Add `laravel-rust = { version = "0.1.4", default-features = false, features = ["database-sqlite"] }`. No `inertia`, no `minijinja`, no `redis`.
- Boot a laravel app with `replace_env` (only `APP_*` encryption variables), the WAL SQLite connection above, `config.app.url` and `config.server` from `ORBIT_LISTEN`, and one route. Check two things in code: an `ApiError` that implements `IntoResponse` works as a handler's error type, and a group middleware can answer 401 with Omega's envelope.

### Step 1. Framework, routes and auth (PR 1, about 800 changed lines)

- `main.rs`: `Application::configure()` replaces the hand-built `tokio::main`. `Config::from_env` stays and keeps the `ORBIT_*` names.
- `api/mod.rs`: `with_routing` → `routing.api` group under `/api/v1`, plus `/health`. Each family's `routes()` registers into that group.
- Bearer auth: keep the single `ORBIT_TOKEN` from the environment and the constant-time compare, as a group middleware. It is not stored in the database, so it needs no column. Any future stored API token is stored as a SHA-256 hash in an indexed column (laravel-rust's stateless authentication pattern), because a token is checked, never read back.
- `AppState` becomes container services: the NATS client and settings as singletons (`Inject<T>`). Keep the rusqlite connection as a singleton for this PR, so the data layer does not change yet.
- Tests: keep the existing `tower::ServiceExt::oneshot` tests running against the laravel router, or move them to laravel's request helpers.

### Step 2. Data layer and migrations (PR 2, about 3,000 changed lines)

- `database/migrations/`: one baseline migration with the exact SQL of the eight rusqlite migrations' end state. Delete the `MIGRATIONS` array. AGENTS.md allows no compatibility path, so the code gets no adopt branch. Instead, the dev instance's `/var/lib/orbit/gateway.db` gets a one-time manual step, written down in `dev/dev-instance.md`: create the `migrations` table and record the baseline as run (or rebuild the database, if its rows are not worth keeping).
- `db.rs` and `db/*.rs` (about 2,180 lines): rusqlite → `laravel::db` (`db::query!`, `FromRow`, transactions). Every function becomes `async`. The 90 `state.db.lock()` call sites become `.await` calls. Keep function names and return types, so handlers barely change.
- Use `#[model]` for the four tables that hold secrets (step 3 needs it): `database_connections`, `database_users`, `websocket_apps`, and the new `instance_environment`. The other tables can stay on `db::query!` with `FromRow`.
- Timestamps: Omega stores RFC 3339 text through chrono. Keep the stored text and the API format the same; a test pins the format. laravel-rust's own `Timestamp` (jiff) can come later.
- Tests: `#[laravel::test]` with `refresh_database` on a SQLite file.

### Step 3. Encrypted secrets (PR 3, about 500 changed lines)

Every column that holds a secret becomes an `Encrypted<T>` field marked `#[serde(skip)]`, in a `text` column:

| Table.column | Secret | Type |
| --- | --- | --- |
| `database_connections.password` | database login password | `Encrypted<String>` |
| `database_users.password` | database user password | `Encrypted<String>` |
| `websocket_apps.secret` | Pusher app secret | `Encrypted<String>` |
| `instances.environment` (JSON map with `APP_KEY` and other values) | Instance environment | Move to `instance_environment (instance_id, key, value)` with `value` as `Encrypted<String>`, the PHP shape, so `gw:families/instance/environment.rs` ports nearly as is |
| Later: GitHub App private key, node seeds or keys, Conn session or pairing grants, analytics and metrics credentials | any future key | `Encrypted<String>` or `Encrypted<db::Json type>` |

Not secrets, and not encrypted: `websocket_apps.key` and `app_id` (public Pusher identifiers, `UNIQUE` lookups), Operation `input` (it already leaves out passwords; `api/databases.rs` keeps them in the in-memory `params` only). Add a test that no Operation `input`, `result` or `error` holds a password or secret.

- Data migration: one migration that reads each plaintext row and writes it back encrypted, in the same transaction. Migrations run inside the app, so `crypt` and `APP_KEY` work there.
- Add tests: a raw `SELECT` shows no plaintext; a value written under an old key still reads with `APP_PREVIOUS_KEYS`; responses never show a secret (the existing `create_issues_credentials_and_never_shows_the_secret` and `create_derives_names_and_hides_the_password` stay).
- Deploy: generate `APP_KEY` (32 random bytes, `base64:` prefix) into `/etc/orbit/gateway.env` (root, 0600) before this PR runs. Store a copy where the Gateway's other keys are kept. Without it, every encrypted value is lost.

### Step 4. Operations, NATS and the heartbeat listener (PR 4, about 400 changed lines)

- The NATS client is a container singleton, connected in `booted`. `async-nats` stays; laravel-rust has no NATS driver and needs none.
- The heartbeat listener starts in `booted` with `laravel::task::spawn`, as the old Gateway starts its cron loop. It keeps the subject check and the Gateway clock. If it ends, the process exits, as today, and systemd restarts it.
- The action sender (`operations::send_action`, request and reply) stays on `async-nats`.
- `operations::start` uses `task::background` instead of `tokio::spawn`, so a graceful shutdown waits for running jobs. `operations::resume` runs in `booted`.
- Not in this move: putting Operations on laravel's `database` queue. It would let an interrupted Operation retry instead of failing, but that changes behavior. Decide it as its own item.

### Order and size

| PR | Content | Changed lines | Agent time |
| --- | --- | --- | --- |
| 0 | toolchain and base check | about 50 | half a day |
| 1 | framework, routes, auth | about 800 | 1 day |
| 2 | data layer and migrations | about 3,000 | 1.5 to 2 days |
| 3 | encrypted secrets and data migration | about 500 | half a day to 1 day |
| 4 | NATS, heartbeats, Operations | about 400 | half a day |
| **Total** | | **about 4,500** | **3 to 5 days** |

Do this move before more slice 2 work lands on the Gateway. Every new endpoint written on rusqlite adds to step 2.

## 4. Risks and blockers

| Risk | Effect | Recommendation |
| --- | --- | --- |
| **Toolchain.** laravel-rust 0.1.x needs Rust 1.99; Nick's Mac has 1.95. | Builds fail on an older toolchain. | Pin `1.100.1` in `rust-toolchain.toml`. Build on the dev instance or Beast, which already have it. |
| **Build cost.** The old Gateway measured 348 crates and a 331 s cold release build, against 64 s for plain Rust. | Slower CI and first builds. | Turn off default features (`inertia`, `minijinja`). Cache the target folder in CI. Accept it. |
| **Environment collision.** laravel-rust reads Laravel's names (`DB_*`, `LOG_CHANNEL`, `QUEUE_CONNECTION`) with its own allowed values. The old Gateway failed to boot from an inherited environment. | The Gateway may not start in some environments. | Start from `replace_env` with only `APP_KEY`, `APP_CIPHER` and `APP_PREVIOUS_KEYS`; configure everything else in code from `ORBIT_*`. |
| **SQLite and WAL.** Not in laravel-rust's docs. | None found. | The old Gateway runs WAL through `SqliteConnectOptions`. Check in step 0 that the dev database stays in WAL mode (header bytes 18–19 are 2). |
| **Async database.** sqlx is async with a connection pool; rusqlite was one connection behind a mutex. | Two writers can now meet; a pool can open several connections. | Keep the 5 s busy timeout. Use transactions where a read decides a write (name conflicts, setup step order). Set the pool's maximum connections to a small number. |
| **Async runtime.** laravel-rust owns the tokio runtime. | `tokio::main` and raw `tokio::spawn` lose the app context. | Use `laravel::task::{spawn, background}` and `booted`; they carry the context. |
| **NATS next to laravel's queue.** | Two job systems could overlap. | No overlap now. NATS stays the transport to agents; laravel's queue is not used. If Operations later need retry, use the `database` queue driver on the same SQLite file, not Redis. |
| **Key loss.** `APP_KEY` is now needed to read every secret. | A lost key loses all passwords and secrets. | Generate it on deploy, keep a protected copy, and rotate with `APP_PREVIOUS_KEYS` plus a re-encrypt command (`uses_previous_key()`). |
| **Encrypted columns cannot be searched.** | A lookup by secret value cannot work. | Nothing in Omega looks up by secret today. For future tokens, add a hash column. |
| **Error envelope.** laravel-rust's 422 is `{message, errors}`; Omega's is `{"error":{code,message}}`. | API clients and MCP would see a new shape. | Keep `ApiError`. Use `Valid<T>` only behind a mapping to Omega's envelope. The audit also asks to add `status` and `details` to the envelope; do that as its own item. |
| **Framework maturity.** laravel-rust is 0.1.x; a minor version may break the API. | Upgrades may need code changes. | Pin `0.1.4` and read `UPGRADE.md` before each upgrade. |
| **Existing data.** The dev instance's database has rows with plaintext secrets. | Secrets stay plaintext until the data migration runs. | The step 3 migration encrypts them in one transaction. Check afterwards with a raw `SELECT`. |
