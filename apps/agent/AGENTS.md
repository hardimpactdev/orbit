# Rust agent

`orbit-agent` has observer, command, and fixed service entry points. The observer is an outbound-only Linux service: never add a listener to it, and keep its only child program read-only `journalctl` with fixed arguments ([Live logs](../../docs/reference/live-logs.md#the-observer-runs-no-program-that-changes-the-node)). Command mode runs one named command that SSH or the Gateway starts ([Node agent](../../docs/reference/node-agent.md#commands)): give each command typed input, output, and errors, declare its privilege, refuse before any change, and test it in Rust against temporary directories. Run fixed executables with fixed argument construction, never a shell or delivered source. Keep credentials, signatures, and the agent secret out of logs, and load trust only from `/etc/orbit/agent/ca.pem`. Read the agent secret only from `/etc/orbit/agent/secret` and send it only to the Gateway ([Node agent](../../docs/reference/node-agent.md#agent-secret)). Schedule service entry points run project commands only as the target account; their root completion handler reads only the pinned CA and runs no project code. Keep process-name filtering, event serialization, and snapshot sizing covered by unit tests.

## Executor actions

The executor mode runs primitives, never Operations. Before you add or change an action, read [Primitives](../../docs/reference/executor.md#primitives): an action acts on one host resource, takes every name, path and content from the Gateway's order, and knows no Orbit concept. Compose the Operation from the catalogue in the Gateway's flow first, and add a primitive only for a resource the catalogue lacks. The actions listed as predating the rule are not a pattern to copy. A new action is one line in wire-name order in each list: one line of the `actions!` table in `executor-core/src/action.rs`, one dispatch arm to its own primitive in `executor/src/lib.rs`, one entry in the Gateway's signer list, and one catalogue row ([Where a new action goes](../../docs/reference/executor.md#where-a-new-action-goes)). `bin/check-executor-actions` fails an Orbit literal, such as `/etc/orbit` or `orbit-`, in an executor crate's code outside its tests ([No Orbit literal](../../docs/reference/executor.md#no-orbit-literal)).

## Checks

Before submitting agent changes, run from this directory:

```sh
cargo fmt --all -- --check
scripts/check-crates clippy --locked --all-targets -- -D warnings
scripts/check-crates test --locked
cargo build --release --locked
```

This moves to agent PR CI (musl delivery target) in a follow-up; until then build release locally only for agent changes, then run the [Cargo ownership check](../../AGENTS.md#rust-builds-and-disk-use) from this directory (`apps/agent`) with the same Cargo configuration before cleaning release artifacts.

Run `cargo test` as a normal user, not as root. The agent refuses to tail a log file that root owns, and one log stream test fails when root creates its fixture. CI additionally builds the static `x86_64-unknown-linux-musl` release target with `scripts/build-delivery`, which needs `musl-tools`. Orbit builds no Linux ARM agent. Commit `Cargo.lock` with dependency changes.
