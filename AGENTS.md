# Working on Orbit and Conn

Start at the [documentation index](README.md#documentation). Use a Linux feature Instance for docs and integration work. The managed default Instance stays available for its users.

- For Orbit files at the root, including `crates/`, `dev/`, `docs/` and `swamp/`, follow [Orbit instructions](AGENTS.orbit.md). Orbit owns the charter, operation charts, Swamp proofs and `dev/cargo.sh`.
- For `conn/`, follow [Conn instructions](conn/AGENTS.md) and the affected app's guide. Conn paths in those guides are relative to `conn/` unless they name another starting directory.
- For shared files such as this index, `monorepo/` and cross-product CI, follow the [cross-product verification guide](monorepo/README.md). Apply product rules within each product's files.
- When `docs/openapi.json` changes, regenerate its pins as [Gateway API pins](AGENTS.orbit.md#gateway-api-pins) says, also after every rebase or merge of `main`.

Keep both products independently buildable. Run commands in the owning workspace with its toolchain and lockfile. Keep secrets out of the tree, logs and command arguments.

## Inside a task instance

A task instance runs one Orbit task on its own task branch. It has less access than a feature instance or a checkout on a host:

- It has no GitHub credentials, no Gateway API token and no Recall access. It cannot reach the fan-out hosts Beast, Shark and Sabre over SSH or the network.
- Commit on the checked-out task branch and do not push. Orbit publishes the branch.
- Swamp `proof-verify` runs on fan-out clones belong to the coordinator or the proof lane outside the task instance. Run the local checks you can and record their results. Report each check you cannot run as skipped or blocked, and name the missing access. Do not report it as passed.
- Rules in the guides above that need this access apply only outside a task instance.
