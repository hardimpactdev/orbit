---
name: migrate-gateway-operation
description: Port one PHP Gateway Operation to Rust (laravel-rust 0.1.2 + orbit-nats) with a persistent Swamp proof workflow. Use for chart self-review, handler/admission/engine/receipt parity, persistent Swamp proofs, and ledger updates.
---

# Migrate a Gateway operation

The family stays on PHP while its handlers are ported. Share the handler between caller paths. Keep MCP discovery and tool dispatch at the PHP front door. Include read-only routes in the family inventory even though they have no Operation. Once the whole family is ready, use [route a Gateway family](../route-gateway-family/SKILL.md) to exercise the switch through the public address.

## Rust builds and disk use

Build and test handlers with `CARGO_BUILD_JOBS=2`. Reuse one `target/` per checkout until the repo configures the shared `build-dir`. At teardown or after `rustup update`, [check who owns Cargo's target and build directories](../../../AGENTS.md#rust-builds-and-disk-use) before cleaning. If either is shared, remove only checkout-owned output. Update this skill with new lessons about handler builds or disk use.

## 1. Self-review & Approve the Chart (Delegated)

1. Start from the operation's existing `.mmd` chart in `apps/gateway-rust/` (and `docs/cli/` where present), plus current `origin/main` PHP entry points, queued jobs, engine flows (`apps/gateway/app/Domain/Engine/`), and landed executor primitives (`apps/agent/crates/`).
2. Verify every step against current `origin/main` PHP source (including `#4432`–`#4490` landed primitives and `orbit-nats` ADR 0275). Fix any drift, missing error/cancel/timeout branch, or stale subject directly in the `.mmd` and `-brief.md`.
3. Follow the [Orbit chart conventions](../../../docs/cli/README.md#header-and-lanes) and validate with `docs/flow.js` / `bin/check-flows` if touched.
4. Record delegated approval in `apps/gateway-rust/ledger/families/<family>.json` (`chart.status = "approved"`, `approved_by = "delegated-parent"`, exact `scope_notes`). Only escalate genuine product/UX trade-offs or missing host executor primitives to the orchestrator.

## 2. Build the Rust Handler (`laravel-rust 0.1.2` + `orbit-nats`)

Read [LARAVEL-RUST-AND-NATS-GUIDE.md](../../../apps/gateway-rust/docs/LARAVEL-RUST-AND-NATS-GUIDE.md) before writing code.

- Place family Rust code strictly inside your family module: `apps/gateway-rust/src/families/<family>/<op>.rs` (and register in `src/families/<family>/mod.rs`).
- Use **`orbit-nats`** (`orbit_nats::machine`, `orbit_nats::subjects`, `orbit_nats::events`) for all signed machine orders, receipts, nonces, subjects, and NATS notices—never hand-build NATS subjects or add duplicate DTOs.
- Use **`laravel-rust 0.1.2`** patterns (matching `conn-server`'s `laravel_app.rs` for SQLite / models / encryption / routing).
- Bind worker owner with the Operation and its steps so recovery, cancellation, timeout, and reconciliation remain safe even if the public route switches back.
- Implement admission, idempotency, and result projection once and unit-test every surface against PHP's exact values.
- Never delete or break legacy `swamp/` workflows—they remain intact as the PHP reference and fallback.

## 3. Prove Natively with Persistent Swamp Workflow(s) (Mandatory)

Swamp is our persistent end-to-end test runner. Every migrated operation MUST have **at least 1 persistent Swamp proof workflow** committed under `apps/gateway-rust/swamp/<family>/<op>/` so that future production bugs can follow test-first debugging (write failing Swamp proof -> fix code -> Swamp proof passes).

- **Work in the instance's nested fleet:** Run against the disposable nested Gateway + Swamp provisioned inside this Beast Orbit instance under its own disposable identity. Never copy production credentials or tokens.
- **Persistent workflow structure:** Keep requests, bounded waits, state reads, PHP-vs-Rust parity assertions, and guaranteed teardown in the committed Swamp workflow (`proof.yaml` + small helper scripts only where private namespaces require entry).
- **Clean up whatever happens:** Every run uses its own isolated fixture and tears it down unconditionally in a final job, asserting zero leftovers.
- **Evidence:** Save sanitized parity evidence JSON (scenario id, run id, job, assert step, observed vs expected, timings, zero secrets) under `apps/gateway-rust/swamp/<family>/<op>/evidence/` and record it in `apps/gateway-rust/ledger/families/<family>.json` with `stage: "proven"`.
- Clean temporary proof fixtures after each run.
