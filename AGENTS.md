# Orbit and Conn

One repository, two products that build, release and deploy separately. **Orbit** manages a fleet of machines, the development instances on them and the tasks that run there. **Conn** runs coding-agent threads: one server with a Mac and an iPhone client.

**Before you touch anything under `conn/`, read [conn/AGENTS.md](conn/AGENTS.md), then the `AGENTS.md` nearest the file.** Most agents do not load nested files on their own. This file covers everything else.

## Names

The code still carries older names for the same things. Do not add new uses: CI's [naming audit](contracts/README.md#retired-names) refuses them.

| Name | Also called | Code |
| --- | --- | --- |
| Hub | Gateway | `crates/hub*`, `crates/ext-*`; binary `orbit-hub` |
| Orbit Agent | Technician, node agent | `crates/agent*`; binary `orbit-agent` |
| Conn Server | Station, Agent Station, Factory | `conn/apps/server`; binary `conn-server` |
| Conn for Mac | Commander, Conn Desktop | `conn/apps/gpui`; binary `conn` |
| Conn for iPhone | Commander | `conn/apps/ios` |
| Remote Control | Factory Portal | `apps/remote-control` |
| Mission Control | the Orbit panel | not in this repository |

## Where to start

| To change | Start in |
| --- | --- |
| What an operation does | its chart, `docs/flows/<family>/<command>.mmd` |
| A Hub route or MCP tool | `crates/hub-<area>/src/api/`; tasks in `crates/ext-tasks/`; releases, realtime and convergence in `crates/hub/src/` |
| Hub state, access rules, migrations | `crates/hub-core/` |
| What happens on a node | `crates/agent/src/executor/` on Linux, `crates/agent/src/macos/` on macOS |
| A message between the Hub and a node | `crates/proto/` |
| The HTTP contract | `docs/openapi.json` by hand, except operations defined in `contracts/hub-shared-operations` (Conn uses them too) and `contracts/hub-operations` (Hub only) |
| Which jobs CI runs | `tools/ci-plan/`, `monorepo/check.py` |

## Rules

- The flow chart is the operation's contract: steps, refusals and error codes. When behavior changes, correct the chart first, then the code. [docs/design/architecture-charter.md](docs/design/architecture-charter.md) holds the invariants every change keeps.
- Fix the cause in the component that owns it. Add no fallback, compatibility path or legacy branch.
- Rust tests prove what an operation decides: validation, access, state, retries and refusals. The live proofs in `proofs/` ([proofs/README.md](proofs/README.md)) prove what it does to a real machine. Update both with the operation, and never weaken or delete a proof to get a change through.
- Before committing, run `./monorepo/task-check.sh`. It checks the branch's commits and every uncommitted change, runs `contracts/check-hub-api.sh` itself when a Hub API file changed, edits no tracked file and runs heavy checks one at a time. Commit once it passes.
- Callers use the HTTP API or MCP. There is no CLI.
- Cover a behavior change with one focused regression test. A test that needs a real daemon or wall-clock time is opt-in (`ORBIT_TEST_*` or `#[ignore]`).
- On Linux use `CARGO_INCREMENTAL=0 dev/cargo.sh` in place of `cargo` for anything that compiles. Keep both products independently buildable in their owning workspace, toolchain and lockfile.
- Never touch the running Orbit's files, units or instances on a live host.
- This repository is public. Keep secrets, private hosts and personal apps out of files, logs, errors and command arguments.

## Generated files

Change the source, regenerate, commit both.

| Generated | Source | Regenerate |
| --- | --- | --- |
| `docs/flows-data/` | `docs/flows/**/*.mmd` | `python3 docs/flows/build.py` |
| Rust-defined parts of `docs/openapi.json` | `contracts/*-operations/` | in `contracts/`: `cargo run --locked -p orbit-hub-openapi -- --write` |
| <a id="hub-api-pins"></a>`conn-hub-api/src/{types,ops}.rs`, `contracts/typescript/hub-bridge.export.ts` | `docs/openapi.json` | `dev/regenerate-hub-api-pins.sh`, also after merging `main` |
| `crates/proto/src/action_codes.txt` | the agent's error codes in its sources | `ORBIT_WRITE_ACTION_CODES=1 dev/cargo.sh test -p orbit-agent --test action_codes` |
| `conn/apps/ios/ConnCore/Generated/` | `conn/crates/conn-ffi/` | `conn/apps/ios/scripts/ios-bindings.sh` |

`contracts/hub-inventory/*.json` is hand-kept: update it when a route or a caller changes.
Every HTTP route has a Rust test that calls its method and path, or a reasoned entry in the shrinking `untested_routes` allowlist there.

## Consumers the compiler will not show you

| When you change | Also check |
| --- | --- |
| Conn Server's `/api/orbit/*` routes, or how task threads start | `crates/proto/src/conn.rs`, `crates/agent/src/conn_relay/`, `crates/ext-tasks/src/teardown.rs` |
| Hub broker config (`crates/hub-core/src/nats_config.rs`), `orbit-hub bus-config` or `orbit-bus.service` | nested fleets: `crates/agent/src/executor/instance/fleet.rs`, `dev/fanout/orbit-runtime-refresh`; proof worlds: `proofs/lib/world.ts` |
| A node role, a launcher script, or a file path that CI knows | `tools/ci-plan/test_*.py`, `monorepo/test_*.py` |
| A Conn wire type | both clients, and installed clients that are older than the server |
