# Swamp

`swamp/` is the permanent declarative proof suite for Orbit's operations and API endpoints. Swamp does not operate the fleet: the Gateway's `node:add` bootstraps a node over SSH, and `orbit-agent` handles everything else (see "Add a node" in the root [README.md](../README.md)).

## Retention & coverage invariant

- **Never delete `swamp/` proofs during cleanup or refactoring.** Proofs are essential for debugging and verifying every Orbit operation end-to-end.
- **Every current Orbit operation must have Swamp proof cases.** When adding, renaming, or changing any core or extension operation, add or update the corresponding `swamp/proof/<family>/<command>.cases.yaml` spec and run:

```sh
python3 -m unittest discover -s swamp/proof/runner/tests
python3 swamp/proof/runner/runner.py validate
```

CI enforces both checks on every pull request touching `swamp/` or `docs/openapi.json`, requiring 100% OpenAPI operation coverage with zero obsolete commands.

- **A proof follows its flow chart.** Each spec's `chart:` names the operation's chart under `docs/flows/` (`<family>/<command>`), drawn before the operation was built. `python3 docs/flows/check.py` refuses a spec whose chart does not exist. `docs/flows/uncharted.txt` lists the specs that had no chart when the check was added; that list only shrinks.

## Layout

- `swamp/proof/batches.yaml` — shared proof batches for the inner fleet (`fresh-fleet`, `enrolled-nodes`, `no-grant`, `prod-fleet`, `service-fleet`, `standing-fixture`, `core-canary`).
- `swamp/proof/runner/` — proof runner (`runner.py`, `spec.py`, `registry.py`, `fleet.py`, `steps.py`, `selection.py`, `step_ops/`, and unit tests under `tests/`).
- `swamp/proof/<family>/*.cases.yaml` — declarative proof cases covering every current core and extension operation.
- `swamp/workflows/` — Swamp workflows (`workflow-proof-verify.yaml`, `workflow-proof-slice4.yaml`, `workflow-proof-slice6-prod.yaml`) that drive proofs on fan-out clones (`dev/fanout/fanout-proof.sh`) across Beast, Shark, and Sabre.
- `swamp/extensions/models/upstream_extensions.json` — pinned `@swamp/cfgmgmt` extension.

See [swamp/proof/README.md](proof/README.md) for commands to validate plans, run unit tests, and execute proofs on fan-out clones.

## Validate proof workflows

Use the release listed in `.swamp.yaml`. From `swamp/`, check the CLI with `swamp --version`, then run `swamp workflow validate`. The proof workflows use `autoContinue: false` to leave interrupted runs for manual recovery after a server restart. Releases without automatic continuation reject that field.
