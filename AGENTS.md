# Orbit

- Speed first. Work directly on machines and sync with `dev/`; do not wait on Git pushes, auto-deploys or CI. Proofs follow once things settle.
- Code and docs use Orbit names. Omega prefixes or suffixes exist only as config values for nodes shared with the running Orbit (see "Running next to the current Orbit" in README.md). Never touch the running Orbit's files, units or Instances.
- The Gateway uses SQLite in WAL mode.
- There is no CLI. Callers use the HTTP API or MCP.

## Build on what already exists — contract parity, native implementation

This repo migrates Orbit's **operations, HTTP API endpoints, MCP tools, and domain semantics** onto a new stack — it does **not** blindly copy old Orbit's implementation mechanics.

Before building or modifying any subsystem, read **[docs/design/architecture-charter.md](docs/design/architecture-charter.md)** first. Its locked decisions and hard invariants override any older design notes or old-Orbit code.

- **Preserve the contracts:** operations, endpoints, MCP tools, and user-facing behavior for each slice.
- **Optimize natively for Omega's stack:** Rust Gateway (`laravel-rust` + SQLite WAL + `Encrypted<T>`), NATS (JetStream WorkQueues for multi-minute jobs, JetStream KV for presence/state/config sync, Core NATS Request/Reply for fast reads, NATS WebSockets for HUD live events), Incus 7.0.2 on ZFS for app containers, Docker via `bollard` for managed databases / Reverb / user Docker processes, pure netlink nftables (`crates/firewall`), Rust `orbit-proxy`, and Caddy Admin JSON API (`admin.sock`).
- **Reject legacy edge cases that cannot occur here:** never port PHP stateless-request patterns, SQLite outbox triggers, `tokio::time::sleep` polling loops, `ufw`/`nft` CLI wrappers (outside the single ~40-LOC Beast coexistence shim), Squid/Ansible/Swamp workarounds, pre-v1 `agent_features` flags, untyped in-process JSON-RPC wrappers, Caddyfile text rendering / `caddy.adopt`, Gateway-hairpin wake, or shared-host DB paranoia.

Reference sources (read-only; never edit, commit, or push there) — use them to check **expected API contracts, edge semantics, and proof coverage**, not to copy legacy plumbing:

1. **Proofs and specs:** `docs/design/architecture-charter.md` (authoritative), `docs/design/flows/` (contract reference; overridden by the charter where they conflict), and `swamp/proof/<family>/*.cases.yaml` in `hardimpactdev/orbit` (`feat/gateway-rust-migration` / `main`).
2. **Old Orbit (`hardimpactdev/orbit`, `feat/gateway-rust-migration`):** consult `apps/gateway-rust`, `apps/agent`, and `apps/gateway` only to verify contract details and domain rules — never copy an old workaround without proving it still applies on Omega's stack.

Every hand-back notes what contract it satisfies and confirms compliance with the Hard Invariants in `docs/design/architecture-charter.md`.

Never ask questions and never end on a question. When a decision is needed, follow `docs/design/architecture-charter.md` and first principles, note it in your hand-back, and continue.

## Code and boundaries

- Fix the root cause from first principles. Add no fallback, compatibility path, or legacy branch.
- Keep one rule in one place. The Gateway records state, starts Operations and sends actions; the agent carries out whole actions (such as `instance.create`) in `executor/` and reports node state in `observer/`.
- Keep secrets out of logs, errors, and command arguments.
- Follow the `rust-best-practices` skill when writing Rust and `rust-review` when reviewing it.
- Every behavior change has a test that fails without it. Update `docs/` with the change (see the `writing-documentation` skill). The docs are Orbit's own: they use no other product or project name and never compare with an earlier Orbit.

## Build, test and lint

On Beast and Shark, run every cargo command through `dev/cargo.sh` (same arguments), never `cargo` directly. It queues on the host's shared build slots.

From the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace
```

Commit `Cargo.lock` with dependency changes.

From `apps/hud/` (Orbit HUD; Bun):

```sh
bun install --frozen-lockfile
bun run typecheck
bun test
bun run build
```

From `docs/`:

```sh
npx mint validate
npx mint broken-links
```
