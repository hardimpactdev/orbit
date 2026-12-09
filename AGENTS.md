# Orbit

The canonical repository is `hardimpactdev/orbit`.

- Speed first. Work directly on machines and sync with `dev/`; do not wait on Git pushes, auto-deploys or CI. Proofs follow once things settle.
- Code and docs use Orbit names. Never touch the running Orbit's files, units or Instances.
- The Gateway uses SQLite in WAL mode.
- There is no CLI. Callers use the HTTP API or MCP.

## Build on what already exists — contract parity, native implementation

Orbit preserves the **operations, HTTP API endpoints, MCP tools, and domain semantics** of the archived PHP implementation. Implement those contracts using the stack below.

Before building or modifying any subsystem, read **[docs/design/architecture-charter.md](docs/design/architecture-charter.md)** first. Its locked decisions and hard invariants override earlier design notes and code from the archived PHP implementation.

- **Preserve the contracts:** operations, endpoints, MCP tools, and user-facing behavior for each slice.
- **Optimize natively for Orbit's stack:** Rust Gateway (`laravel-rust` + SQLite WAL + `Encrypted<T>`), NATS (JetStream WorkQueues for multi-minute jobs, JetStream KV for presence/state/config sync, Core NATS Request/Reply for fast reads, NATS WebSockets for HUD live events), Incus 7.0.2 on ZFS for app containers, Docker via `bollard` for managed databases / Reverb / user Docker processes, pure netlink nftables (`crates/firewall`), Rust `orbit-proxy`, and Caddy Admin JSON API (`admin.sock`).
- **Reject legacy edge cases that cannot occur here:** never port PHP stateless-request patterns, SQLite outbox triggers, `tokio::time::sleep` polling loops, `ufw`/`nft` CLI wrappers (outside the single ~40-LOC Beast coexistence shim), Squid/Ansible/Swamp workarounds, pre-v1 `agent_features` flags, untyped in-process JSON-RPC wrappers, Caddyfile text rendering / `caddy.adopt`, Gateway-hairpin wake, or shared-host DB paranoia.

Reference sources (read-only; never edit, commit, or push there) — use them to check **expected API contracts, edge semantics, and proof coverage**, not to copy legacy plumbing:

1. **Proofs and specs:** `docs/design/architecture-charter.md` (authoritative), `swamp/proof/<family>/*.cases.yaml` in this repository (live declarative operation & endpoint proofs), `docs/design/flows/` (contract reference; overridden by the charter where they conflict), and the archived proof cases in `hardimpactdev/orbit-php` (`feat/gateway-rust-migration` / `main`).
2. **Archived PHP repository (`hardimpactdev/orbit-php`, `feat/gateway-rust-migration`):** Consult `apps/gateway-rust`, `apps/agent`, and `apps/gateway` to verify contract details and domain rules. Copy a workaround only if you can prove it still applies on Orbit’s stack.

Every hand-back notes what contract it satisfies and confirms compliance with the Hard Invariants in `docs/design/architecture-charter.md`.

Never ask questions and never end on a question. When a decision is needed, follow `docs/design/architecture-charter.md` and first principles, note it in your hand-back, and continue.

## Code and boundaries

- Fix the root cause from first principles. Add no fallback, compatibility path, or legacy branch.
- Keep one rule in one place. The Gateway records state, starts Operations and sends actions; the agent carries out whole actions (such as `instance.create`) in `executor/` and reports node state in `observer/`.
- Keep secrets out of logs, errors, and command arguments.
- Follow the `rust-best-practices` skill when writing Rust. For slice/family reviews, follow the blockers-only Charter review bar in `docs/design/architecture-charter.md` and `dev/orchestration.md` (use `rust-review` only when explicitly asked for a deep style/API audit).
- **Focused, deterministic tests — no bloat:** Every behavior change gets a concise regression test covering the changed behavior (unit test or in-process fake). Do not pad test files with redundant helper permutations. Any test that spawns external daemons (`caddy`, `nats-server`, Incus, Docker) or relies on wall-clock timing must be opt-in (`ORBIT_TEST_*` env var or `#[ignore]`) so `cargo test` stays fast and flake-free under load.
- **Swamp proofs are permanent and mandatory:** `swamp/` holds Orbit's declarative operation & endpoint proofs (`swamp/proof/<family>/*.cases.yaml`, `swamp/proof/runner/`, `swamp/workflows/`). Swamp does not operate the fleet — it proves and debugs Orbit operations. **NEVER delete `swamp/` proofs during cleanup or refactoring.** Every new or modified Orbit operation (core or extension) MUST add or update corresponding Swamp proof cases so `python3 swamp/proof/runner/runner.py validate` maintains 100% coverage of `docs/openapi.json` with zero obsolete commands.
- **Docs are batched, not inline per worker:** Implementation workers do **not** edit Mintlify `docs/` or run `npx mint validate` unless their task brief explicitly owns docs or OpenAPI updates. Instead, list any user-facing contract change in the hand-back for the docs pass (using Orbit's own terminology per the `writing-documentation` skill).

## Build, test and lint

On Beast and Shark, run every compiling `cargo` command through `dev/cargo.sh` (same arguments), never `cargo` directly. It queues on the host's shared build slots and uses warm `sccache`. (`cargo fmt` and `cargo metadata` bypass build slots.)

**Worker fast loop (default for implementation & fix tasks):**
- Gateway-only / proto-only tasks run natively on macOS (`cargo test -p orbit-gateway`) rather than queuing on Linux build hosts.
- While iterating, run targeted tests: `dev/cargo.sh test -p <touched-crate> <module_or_test_filter>`.
- Before hand-back, run **targeted checks only** (never `--workspace`):

```sh
cargo fmt --all -- --check
dev/cargo.sh clippy -p <touched-crate> --tests -- -D warnings
dev/cargo.sh test -p <touched-crate>
```

- Commit cleanly on your task branch and hand back immediately. Do **not** rebase-loop or push straight to `origin/main`; the orchestrator runs the single merge gate and pushes.

**Merge gate (orchestrator only, batched per landing on idle Shark/Mac):**

```sh
cargo fmt --all -- --check
dev/cargo.sh clippy --workspace --all-targets -- -D warnings
dev/cargo.sh test --workspace
```

Commit `Cargo.lock` with dependency changes.

Only when `apps/hud/` changed:

```sh
bun install --frozen-lockfile && bun run typecheck && bun test && bun run build
```

Only when `swamp/` or `docs/openapi.json` changed:

```sh
python3 -m unittest discover -s swamp/proof/runner/tests
python3 swamp/proof/runner/runner.py validate
```

Only when `docs/` changed:

```sh
npx mint validate && npx mint broken-links
```
