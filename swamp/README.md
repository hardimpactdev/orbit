# Swamp

`swamp/` is the Swamp repository for Orbit's proofs. Swamp does not operate the fleet: the Gateway's `node:add` bootstraps a node over SSH, and the agent does the rest (see "Add a node" in the root README.md).

## Layout

- `swamp/proof/batches.yaml` — shared proof batches for the inner fleet (`fresh-fleet`, `enrolled-nodes`, `no-grant`).
- `swamp/proof/runner/` — proof runner (`runner.py`, `spec.py`, `registry.py`, `fleet.py`, `steps.py`, `selection.py`, and unit tests under `tests/`).
- `swamp/proof/<family>/*.cases.yaml` — declarative proof cases per family and command.
- `swamp/workflows/` — Swamp workflows (`workflow-proof-verify.yaml`, `workflow-proof-slice4.yaml`) that drive proofs on fan-out clones (`dev/fanout/fanout-proof.sh`) across Beast, Shark and Sabre.
- `swamp/extensions/models/upstream_extensions.json` — pinned `@swamp/cfgmgmt` extension.

See `swamp/proof/README.md` for commands to validate plans, run unit tests, and execute proofs on fan-out clones.

## Validate proof workflows

Use the release listed in `.swamp.yaml`. From `swamp/`, check the CLI with `swamp --version`, then run `swamp workflow validate`. The proof workflows use `autoContinue: false` to leave interrupted runs for manual recovery after a server restart. Releases without automatic continuation reject that field.
