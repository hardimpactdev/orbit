# Parallel Gateway Rust Migration Orchestration (Orbit + Executor + Swamp Proofs)

- **Base branch:** `feat/gateway-rust-migration` (branched from `origin/main` `f9f06d2cb1` — includes `orbit-nats` #4490 / ADR 0275, Conn Server 0.7.0 #4489, and latest executor primitives #4432-#4478).
- **Full Beast 4225 archive:** `archive/beast-4225` (`ef9b18a331`) preserves every commit, chart, brief, Swamp proof, dirty file, and evidence artifact from Beast 4225.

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
   - Charts & briefs: `spikes/laravel-rust-queue/charts/<family>/...` (or existing family dir)
   - Swamp proofs: `spikes/laravel-rust-queue/swamp/<family>/<op>/...`
   - Ledger: `spikes/laravel-rust-queue/ledger/families/<family>.json`
   - Only `mig-core-ops` edits shared runtime wiring (`Cargo.toml`, `src/main.rs`, `src/engine.rs`, `src/families/mod.rs`) during bootstrap; afterwards each family adds its own module + registers it cleanly on its family branch before merging to `feat/gateway-rust-migration`.

## The 5 Parallel Beast Instances
1. **`mig-core-ops`** (`migration/core-ops`): Upgrade shared runtime to `orbit-nats` + `laravel-rust 0.1.2` + integrate the 25 proven 4225 handlers; complete **Process**, **Schedule**, **Analytics**, **Metrics**, **Vault**, **AI Router**, and **Route R3**.
2. **`mig-database`** (`migration/database`): **Database**, **Database Server**, **Database User** (10 ops).
3. **`mig-node-tool`** (`migration/node-tool`): **Cluster**, **Tool**, **Node** (19 remaining ops, incl. `node.worker_known_hosts` native Swamp proof).
4. **`mig-conn-tasks`** (`migration/conn-tasks`): **Conn**, **Project**, **Tasks**, **Proof**, **Executor** (24 remaining ops).
5. **`mig-instance-fleet`** (`migration/instance-fleet`): **Instance**, **Fleet**, **Gateway** (30 remaining ops).
