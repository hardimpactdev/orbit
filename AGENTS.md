# Orbit and Conn

One repository, two products that build, release and deploy separately. **Orbit** manages a fleet of machines, the development instances on them and the tasks that run there. **Conn** runs coding-agent threads: one server with a Mac and an iPhone client.

**Before you touch anything under `conn/`, read [conn/AGENTS.md](conn/AGENTS.md), then the `AGENTS.md` nearest the file.** Most agents do not load nested files on their own. This file covers everything else.

## Names

The code still carries older names for the same things.

| Name | Also called | Code |
| --- | --- | --- |
| Hub | Gateway | `crates/gateway*`, `crates/ext-*`; binary `orbit-gateway` |
| Orbit Agent | Technician, node agent | `crates/agent*`; binary `orbit-agent` |
| Conn Server | Station, Agent Station, Factory | `conn/apps/server`; binary `conn-server` |
| Conn for Mac | Commander, Conn Desktop | `conn/apps/gpui`; binary `conn-app` |
| Conn for iPhone | Commander | `conn/apps/ios` |
| Remote Control | ConnScreen, Factory Portal | `apps/remote-control` |
| Mission Control | the Orbit panel | not in this repository |

`crates/ext-factory` holds project and GitHub settings for tasks. It is not Conn Server.

## Where to start

| To change | Start in |
| --- | --- |
| What an operation does | its chart, `docs/flows/<family>/<command>.mmd` |
| A Hub route or MCP tool | `crates/gateway-<area>/src/api/`; tasks in `crates/ext-tasks/`; releases, realtime and convergence in `crates/gateway/src/` |
| Hub state, access rules, migrations | `crates/gateway-core/` |
| What happens on a node | `crates/agent/src/executor/` on Linux, `crates/agent/src/macos/` on macOS |
| A message between the Hub and a node | `crates/proto/` |
| The HTTP contract | `docs/openapi.json` by hand, except operations defined in `contracts/gateway-operations` (Conn uses them too) and `contracts/hub-operations` (Hub only) |
| Which jobs CI runs | `tools/ci-plan/`, `monorepo/check.py` |

## Rules

- The flow chart is the operation's contract: steps, refusals and error codes. When behavior changes, correct the chart first, then the code. [docs/design/architecture-charter.md](docs/design/architecture-charter.md) holds the invariants every change keeps.
- Fix the cause in the component that owns it. Add no fallback, compatibility path or legacy branch.
- Every operation has an end-to-end proof in `swamp/proof/<family>/<command>.cases.yaml`. Update it with the operation and never delete one. `proofs/` is a newer Bun suite on trial for a few operations: when an operation has a test there, update both.
- Callers use the HTTP API or MCP. There is no CLI.
- Cover a behavior change with one focused regression test. A test that needs a real daemon or wall-clock time is opt-in (`ORBIT_TEST_*` or `#[ignore]`).
- On Linux use `dev/cargo.sh` in place of `cargo` for anything that compiles. Keep both products independently buildable in their owning workspace, toolchain and lockfile.
- Before committing Rust changes on Linux in an automated task turn, format your changes, run the exact clippy command from `python3 monorepo/check.py plan --task-check` once, and run only the tests you added or changed by name filter in their owning workspace (`CARGO_INCREMENTAL=0 dev/cargo.sh test --locked -p <crate> <filter>`, never a full workspace suite and without assuming `--lib` on binary-only crates).
- Never touch the running Orbit's files, units or instances on a live host.
- This repository is public. Keep secrets, private hosts and personal apps out of files, logs, errors and command arguments.

## Generated files

Change the source, regenerate, commit both.

| Generated | Source | Regenerate |
| --- | --- | --- |
| `docs/flows-data/` | `docs/flows/**/*.mmd` | `python3 docs/flows/build.py` |
| Rust-defined parts of `docs/openapi.json` | `contracts/*-operations/` | in `contracts/`: `cargo run --locked -p orbit-gateway-openapi -- --write` |
| <a id="gateway-api-pins"></a>`conn-gateway-api/src/{types,ops}.rs`, `contracts/typescript/hub-bridge.export.ts` | `docs/openapi.json` | `dev/regenerate-gateway-api-pins.sh`, also after merging `main` |
| `conn/apps/ios/ConnCore/Generated/` | `conn/crates/conn-ffi/` | `conn/apps/ios/scripts/ios-bindings.sh` |

`contracts/gateway-inventory/*.json` is hand-kept: update it when a route or a caller changes.

## Consumers the compiler will not show you

| When you change | Also check |
| --- | --- |
| Conn Server's `/api/orbit/*` routes, or how task threads start | `crates/proto/src/conn.rs`, `crates/agent/src/conn_relay/`, `crates/ext-tasks/src/teardown.rs` |
| Hub broker config (`crates/gateway-core/src/nats_config.rs`) | nested fleets: `crates/agent/src/executor/instance/fleet.rs`, `dev/fanout/orbit-runtime-refresh` |
| A node role, a launcher script, or a file path that CI knows | `tools/ci-plan/test_*.py`, `monorepo/test_*.py` |
| A Conn wire type | both clients, and installed clients that are older than the server |
