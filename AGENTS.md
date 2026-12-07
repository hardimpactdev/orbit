# Orbit

- Speed first. Work directly on machines and sync with `dev/`; do not wait on Git pushes, auto-deploys or CI. Proofs follow once things settle.
- Code and docs use Orbit names. Omega prefixes or suffixes exist only as config values for nodes shared with the running Orbit (see "Running next to the current Orbit" in README.md). Never touch the running Orbit's files, units or Instances.
- The Gateway uses SQLite in WAL mode.
- There is no CLI. Callers use the HTTP API or MCP.

## Build on what already exists: this is a migration

This repo is a migration of Orbit, not a new design. Before writing anything, take the existing work as context and port it. Write new code only where nothing exists, or where you read the existing solution and deliberately chose a better way. In both cases, say why in your hand-back and name the old source you considered.

Sources, in this order (read only; never edit, commit or push there). Clone hardimpactdev/orbit read-only (for example to /tmp/orbit-old) and fetch the branch:

1. **Rust, branch `feat/gateway-rust-migration` of hardimpactdev/orbit.** It is newer than main.
   - `apps/gateway-rust`: the Rust Gateway on laravel-rust (families, route publication, credentials and sealing, MCP, activity, GitHub App, operation rules).
   - `apps/agent`: the Rust agent and its primitives (crates host, incus, git, docker, firewall, instance, route, and more). Never port the agent from main; main is older.
2. **Proofs and flows.**
   - Swamp proof cases: `swamp/proof/<family>/*.cases.yaml`, `swamp/proof/runner`, `batches.yaml` in hardimpactdev/orbit (branch and main).
   - Sequence diagrams and flows: `docs/cli/<family>/*.mmd`, `docs/reference/gateway-engine.md`, and the ADRs in `docs/decisions` of hardimpactdev/orbit. Copy them; change only clear deviations.
   - Review checks and target shapes: `review/first-pass/` and `review/target/` in hardimpactdev/orbit-omega-panel-old.
   - Fan-out and proof tooling: `dev/fanout/` here (the weekend model: base on Beast, LAN copies to Shark and Sabre, clones).
3. **Orbit's PHP Gateway (`apps/gateway`) and Ansible (`swamp/ansible`)**, only for behavior the Rust code does not cover.

Port what is proven and useful, with its tests. Leave out what is bad: legacy or compatibility paths, PHP admission quirks, Swamp-run operations, signed-order and receipt-plan machinery, WireGuard-era plumbing, dead code. Every hand-back lists old path → new path for what you ported and what you left out and why.

Never ask questions and never end on a question. When a decision is needed, follow Orbit's way or the recorded decisions, note it in your hand-back, and continue.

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
