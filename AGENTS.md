# Orbit Omega

- Speed first. Work directly on machines and sync with `dev/`; do not wait on Git pushes, auto-deploys or CI. Proofs follow once things settle.
- Name everything on a node `orbit-omega` (user, units, paths, Incus project, Caddy folder) and use NATS subjects under `omega.>`. Never touch the old Orbit's files, units or Instances.
- The Gateway uses SQLite in WAL mode. Omega Instances use `<name>.omega`.
- There is no CLI. Callers use the HTTP API or MCP.

## Code and boundaries

- Fix the root cause from first principles. Add no fallback, compatibility path, or legacy branch.
- Keep one rule in one place. The Gateway records state, starts Operations and sends actions; the agent carries out whole actions (such as `instance.create`) in `executor/` and reports node state in `observer/`.
- Keep secrets out of logs, errors, and command arguments.
- Follow the `rust-best-practices` skill when writing Rust and `rust-review` when reviewing it.
- Every behavior change has a test that fails without it. Update `docs/` with the change (see the `writing-documentation` skill).

## Build, test and lint

From the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace
```

Commit `Cargo.lock` with dependency changes.

From `docs/`:

```sh
npx mint validate
npx mint broken-links
```
