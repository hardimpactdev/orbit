# Parallel Gateway Rust Migration Orchestration (Orbit + Executor + Swamp Proofs)

- **Base branch:** `feat/gateway-rust-migration` (branched from `origin/main` `f9f06d2cb1` — includes `orbit-nats` #4490 / ADR 0275, Conn Server 0.7.0 #4489, and latest executor primitives #4432–#4478).
- **Full Beast 4225 archive:** `archive/beast-4225` (`ef9b18a331`) preserves every commit, chart, brief, Swamp proof, dirty file, and evidence artifact from Beast 4225.
- **Guides & Schemas:**
  - [LARAVEL-RUST-AND-NATS-GUIDE.md](docs/LARAVEL-RUST-AND-NATS-GUIDE.md)
  - [ledger/SCHEMA.md](ledger/SCHEMA.md)
  - [migrate-gateway-operation skill](../../.agents/skills/migrate-gateway-operation/SKILL.md)
  - [route-gateway-family skill](../../.agents/skills/route-gateway-family/SKILL.md)

## Architectural Requirements (Must Hold)
1. **Shared NATS contract (`orbit-nats`):** Use `apps/agent/crates/orbit-nats` (ADR 0275) for all machine orders, receipts, subjects, and event streams—never hand-built NATS subjects or legacy `executor-core` re-exports.
2. **Hardened `laravel-rust` (`0.1.2`):** Align with `nckrtl/conn`'s `conn-server` (`laravel-rust = "0.1.2"`, `database-sqlite`, `sha2 0.11`, `hmac 0.13`, `base64 0.23`, `getrandom 0.4`, `laravel_app.rs` patterns).
3. **Every operation MUST have >= 1 persistent Swamp proof workflow:**
   - Old Swamp workflows under `swamp/` stay intact as reference/fallback.
   - Every migrated operation gets persistent Swamp proof workflow(s) under `spikes/laravel-rust-queue/swamp/<family>/<operation>/` acting as the real end-to-end test runner (comparing stock PHP vs Rust candidate, asserting effects, receipts, notices, and clean teardown).
   - Future production bugs follow test-first Swamp proofs: write a failing Swamp proof first, then fix until the Swamp proof passes.
4. **Self-review & delegated chart approvals:**
   - Charts already exist for all 129 durable operations. Each family instance self-reviews its family's charts against current `origin/main` PHP source + landed executor primitives, repairs any chart defects directly, records approval in its family ledger JSON, and proceeds straight to implementation + Swamp proofs. Only genuine product/UX trade-offs escalate to Nick.
5. **Strict file ownership (zero merge conflicts across the 5 instances):**
   - Rust code: `spikes/laravel-rust-queue/src/families/<family>/...`
   - Charts & briefs: existing family dir under `spikes/laravel-rust-queue/`
   - Swamp proofs: `spikes/laravel-rust-queue/swamp/<family>/<op>/...`
   - Ledger: `spikes/laravel-rust-queue/ledger/families/<family>.json`
   - Only `mig-core-ops` edits shared runtime wiring (`Cargo.toml`, `src/main.rs`, `src/engine.rs`, `src/families/mod.rs`) during bootstrap; afterwards each family adds its own module cleanly on its family branch before merging to `feat/gateway-rust-migration`.

## Complete 129-Operation Partition Across the 5 Parallel Beast Instances

| # | Beast Instance | Branch | Owned Families (23 prefixes = 129 durable ops) | Proven -> Remaining |
|---|---|---|---|---|
| 1 | `mig-core-ops` | `migration/core-ops` | Shared `orbit-nats` + `laravel-rust 0.1.2` runtime bootstrap + `firewall` (3), `route` (5), `websocket` (4), `process` (8), `schedule` (6), `analytics` (3), `metrics` (5), `vault` (3), `ai_router` (2) | 21 proven, 18 remaining (39 total) |
| 2 | `mig-database` | `migration/database` | `database` (6), `database_server` (3), `database_user` (1) | 0 proven, 10 remaining (10 total) |
| 3 | `mig-node-tool` | `migration/node-tool` | `cluster` (2), `tool` (7), `node` (12) | 1 proven, 20 remaining (21 total) |
| 4 | `mig-conn-tasks` | `migration/conn-tasks` | `conn` (9), `project` (4), `tasks` (10), `proof` (3), `executor` (2) | 2 proven, 26 remaining (28 total) |
| 5 | `mig-instance-fleet` | `migration/instance-fleet` | `instance` (25), `fleet` (5), `gateway` (1) | 1 proven, 30 remaining (31 total) |
| **Total** | **5 instances** | **5 branches** | **23 prefixes** | **25 proven, 104 remaining (129 total)** |
