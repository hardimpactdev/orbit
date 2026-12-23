# Orbit

These rules govern Orbit product files, including its root Cargo workspace, docs and proofs. See the [repository instructions](AGENTS.md) for shared files and Conn.

The canonical repository is `hardimpactdev/orbit`.

- Work in an Orbit feature Instance. Use the isolated environments in `dev/` for proofs.
- Code and docs use Orbit names. Never touch the running Orbit's files, units or Instances.
- The Gateway uses SQLite in WAL mode.
- Give every new task ordered objectives, including backlog drafts. Use focused commands or review notes and report evidence for each ID. Keep objective commands local and leave out the Project check. Set `requires_hosted_ci: true` on any objective whose reviewer needs settled Actions evidence for the published head.
- There is no CLI. Callers use the HTTP API or MCP.

## Feature workflow

Every feature and every behavior change goes through these four stages, in this order. A stage starts only when the one before it is done.

1. **Discuss.** Agree the behavior before anything is drawn or built: terms, ownership, and what happens in normal use, failure, recovery, and removal. Use the `grill-with-docs` skill. `docs/design/architecture-charter.md` bounds the discussion.
2. **Get the Mermaid flowchart right.** Draw or correct the operation's chart in `docs/flows/<family>/<command>.mmd`: every lane, step, branch, refusal, and error code. Then run `python3 docs/flows/build.py` and `python3 docs/flows/check.py`. The chart is the contract for the next two stages, and it is agreed before implementation starts.
3. **Implement.** Build what the chart shows, natively on Orbit's stack, with focused tests. When the code must differ from the chart, go back to stage 2: correct the chart first, then the code.
4. **Prove via a reproducible Swamp workflow.** Add or update the operation's proof cases in `swamp/proof/<family>/<command>.cases.yaml` (its `chart:` names the chart from stage 2) and run them with the `proof-verify` Swamp workflow (`swamp/workflows/workflow-proof-verify.yaml`) on a fan-out clone. The feature is done when that run passes. A local test run is not a proof.

Stages 1 and 2 settle every open question. From stage 3 on, do not ask questions and never end on a question: follow the chart, `docs/design/architecture-charter.md` and first principles, note the decision in your hand-back, and continue.

## Build on what already exists — contract parity, native implementation

Orbit preserves the **operations, HTTP API endpoints, MCP tools, and domain semantics** of the archived PHP implementation. Implement those contracts using the stack below.

Before building or modifying any subsystem, read **[docs/design/architecture-charter.md](docs/design/architecture-charter.md)** first. Its locked decisions and hard invariants override earlier design notes and code from the archived PHP implementation.

- **Preserve the contracts:** operations, endpoints, MCP tools, and user-facing behavior for each slice.
- **Optimize natively for Orbit's stack:** Rust Gateway (`laravel-rust` + SQLite WAL + `Encrypted<T>`), NATS (JetStream WorkQueues for multi-minute jobs, JetStream KV for presence/state/config sync, Core NATS Request/Reply for fast reads, NATS WebSockets for live UI events), Incus 7.0.2 on ZFS for app containers, Docker via `bollard` for managed databases / Reverb / user Docker processes, pure netlink nftables (`crates/firewall`), Rust `orbit-proxy`, and Caddy Admin JSON API (`admin.sock`).
- **Reject legacy edge cases that cannot occur here:** never port PHP stateless-request patterns, SQLite outbox triggers, `tokio::time::sleep` polling loops, `ufw`/`nft` CLI wrappers (outside the single ~40-LOC Beast coexistence shim), Squid/Ansible/Swamp workarounds, pre-v1 `agent_features` flags, untyped in-process JSON-RPC wrappers, Caddyfile text rendering / `caddy.adopt`, Gateway-hairpin wake, or shared-host DB paranoia.

Reference sources (read-only; never edit, commit, or push there) — use them to check **expected API contracts, edge semantics, and proof coverage**, not to copy legacy plumbing:

1. **Proofs and specs:** `docs/design/architecture-charter.md` (authoritative), `docs/flows/<family>/<command>.mmd` (each operation's flow chart: the contract from stage 2), `swamp/proof/<family>/*.cases.yaml` in this repository (live declarative operation & endpoint proofs), `docs/design/flows/` (design notes; overridden by the charter and the charts where they conflict), and the archived proof cases in `hardimpactdev/orbit-php` (`feat/gateway-rust-migration` / `main`).
2. **Archived PHP repository (`hardimpactdev/orbit-php`, `feat/gateway-rust-migration`):** Consult `apps/gateway-rust`, `apps/agent`, and `apps/gateway` to verify contract details and domain rules. Copy a workaround only if you can prove it still applies on Orbit’s stack.

Every hand-back notes what contract it satisfies and confirms compliance with the Hard Invariants in `docs/design/architecture-charter.md`.

## Code and boundaries

- Fix the root cause from first principles. Add no fallback, compatibility path, or legacy branch.
- Keep one rule in one place. The Gateway records state, starts Operations and sends actions; the agent carries out whole actions (such as `instance.create`) in `executor/` and reports node state in `observer/`.
- Keep secrets out of logs, errors, and command arguments.
- Follow the `rust-best-practices` skill when writing Rust. For slice/family reviews, follow the blockers-only Charter review bar in `docs/design/architecture-charter.md` and `dev/orchestration.md` (use `rust-review` only when explicitly asked for a deep style/API audit).
- **Focused, deterministic tests — no bloat:** Every behavior change gets a concise regression test covering the changed behavior (unit test or in-process fake). Do not pad test files with redundant helper permutations. Any test that spawns external daemons (`caddy`, `nats-server`, Incus, Docker) or relies on wall-clock timing must be opt-in (`ORBIT_TEST_*` env var or `#[ignore]`) so `cargo test` stays fast and flake-free under load.
- **Swamp proofs are permanent and mandatory:** `swamp/` holds Orbit's declarative operation & endpoint proofs (`swamp/proof/<family>/*.cases.yaml`, `swamp/proof/runner/`, `swamp/workflows/`). Swamp does not operate the fleet — it proves and debugs Orbit operations. **NEVER delete `swamp/` proofs during cleanup or refactoring.** Every new or modified Orbit operation (core or extension) MUST add or update corresponding Swamp proof cases so `python3 swamp/proof/runner/runner.py validate` maintains 100% coverage of `docs/openapi.json` with zero obsolete commands. Each spec's `chart:` names an existing chart under `docs/flows/`; `python3 docs/flows/check.py` refuses a new spec without one.
- **Docs are batched, not inline per worker:** Implementation workers do **not** edit Mintlify `docs/` or run `npx mint validate` unless their task brief explicitly owns docs or OpenAPI updates. Instead, list any user-facing contract change in the hand-back for the docs pass (using Orbit's own terminology per the `writing-documentation` skill). The flow chart is not part of that batch: it is stage 2 and is right before implementation starts. A worker that finds the chart wrong reports it, and the chart is corrected before the code.

## Build, test and lint

In Beast and Shark feature Instances, run every compiling `cargo` command through `dev/cargo.sh` (same arguments), never `cargo` directly. It queues on the host's shared build slots and uses warm `sccache`. (`cargo fmt` and `cargo metadata` bypass build slots.)

`dev/cargo.sh` needs Linux, `flock` and Bash 4.1 or later for its build slots. On macOS, or when `flock` or Bash 4.1 is missing, it prints a note and runs plain `cargo` with the same arguments. It still refuses a target dir in a tmpfs `/tmp` on Linux first.

**Worker fast loop (default for implementation & fix tasks):**
- Run Gateway and proto tests in the feature Instance. For macOS-specific work use the [Apple build environment](monorepo/README.md#builds-and-releases).
- While iterating, run targeted tests: `dev/cargo.sh test -p <touched-crate> <module_or_test_filter>`.
- Before hand-back, run **targeted checks only** (never `--workspace`):

```sh
cargo fmt --all -- --check
dev/cargo.sh clippy -p <touched-crate> --tests -- -D warnings
dev/cargo.sh test -p <touched-crate>
```

- Commit cleanly on your task branch and hand back immediately. Do **not** rebase-loop or push straight to `origin/main`; the orchestrator runs the single merge gate and pushes.

**Merge gate (orchestrator only, batched per landing in the isolated build environment):**

```sh
cargo fmt --all -- --check
dev/cargo.sh clippy --workspace --all-targets -- -D warnings
dev/cargo.sh test --workspace
```

Commit `Cargo.lock` with dependency changes.

Only when `swamp/` or `docs/openapi.json` changed:

```sh
python3 -m unittest discover -s swamp/proof/runner/tests
python3 swamp/proof/runner/runner.py validate
python3 docs/flows/check.py
```

Only when `docs/` changed:

```sh
python3 docs/flows/build.py && python3 docs/flows/check.py
python3 -m unittest discover -s docs/flows && node --test docs/flows/render_test.mjs
(cd docs && npx mint validate && npx mint broken-links)
```

`docs/flows/check.py` fails when the generated scripts in `docs/flows-data/` are out of date, when a chart has a line `docs/flow.js` does not draw, or when a proof spec names a chart that does not exist.

### Gateway API pins

A change to an API route, schema, error code or attention reason changes `docs/openapi.json`. Two generated consumers hold the operations they use from it: Conn's `conn/apps/server/crates/conn-gateway-api/src/` and `contracts/typescript/hub-bridge.export.ts`. Nothing pins the whole document's sha256, so an edit to an operation neither consumes changes neither file. CI fails when a consumed operation changed and its consumer was not regenerated. When a Rust API definition changed, including anything under `contracts/gateway-operations` or `contracts/hub-operations`, first export the document with `cargo run --locked -p orbit-gateway-openapi -- --write` from `contracts/`; the script does not. After every change to the document, and again after every rebase or merge of `main`, run from the repository root:

```sh
dev/regenerate-gateway-api-pins.sh
```

It runs `cargo run --locked --manifest-path crates/conn-gateway-api/Cargo.toml --features gen` in `conn/apps/server/`, and runs `bun install --frozen-lockfile` and `node export.mjs` in `contracts/typescript/`. When no consumed operation changed, it leaves the tree as it was. Commit what it changes, then run `contracts/check-gateway-api.sh`, `contracts/typescript/check.sh` and `conn/apps/server/tools/check.sh --group rust`.

`contracts/check-gateway-api.sh` runs only on Linux, as the [cross-product verification guide](monorepo/README.md#checks) says. On macOS, report it as `INAPPLICABLE (platform)`.

`dev/regenerate-gateway-api-pins.sh` does not touch `contracts/gateway-inventory/`. Its `inventory.json` and `callers.json` hold facts that no other file owns, such as open admission reasons and the classification of each Gateway caller. Update them by hand when a route or a caller changes, then run `python3 contracts/gateway-inventory/callers.py check` and `python3 contracts/gateway_inventory.py check --require-callers`.
