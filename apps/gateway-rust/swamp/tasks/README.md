# Tasks stock PHP baselines

Run each `proof.yaml` in a new Swamp repository on the nested Gateway. Stage this directory under a unique temporary directory owned by the nested Gateway's `orbit` user. Enter that directory, initialize it with `swamp repo init . --tool none --no-vault`, and copy each operation's `proof.yaml` to `workflows/workflow-<operation>.yaml`.

Use the nested Gateway's configured Swamp identity. The key stays in its configured file. Pass these workflow inputs.

- `proof_root` points to the staged directory containing `run-stock-contract`.
- `stock_root` points to a source repository with installed Gateway Composer dependencies for the selected lockfile.
- `stock_commit` is the full Git SHA of the stock source to archive.

For example, the sync workflow is `tasks-sync-stock-contract`. Run with a deadline of 190 seconds. The command stages committed files in a fresh checkout, copies the installed packages, and clears the environment before launching Pest. PHPUnit uses its stock testing bootstrap and disposable SQLite. Only exit status, test counts and cleanup markers enter Swamp output. Remove the staged Swamp repo after collecting those observations.

The baselines test stock Gateway contracts. The sync suite exercises the signed DAG with fixture receipts, including cancellation and fallback. The live sync proof requires a disposable copy and repository origin as described in the [sync comparison](../../conn-project-tasks-design/tasks/sync-r1-comparison.md). Cancel's previous paired proof is in the [cancel archive](../../conn-project-tasks-design/tasks/cancel-r2-native/README.md).

## Paired cancel proof

From the repository root, run `apps/gateway-rust/swamp/tasks/cancel/run-native-pair STOCK_COMMIT CANDIDATE_COMMIT CANDIDATE_BINARY`. Use matching PHP lockfiles, a candidate binary built from the given commit, and a nested Gateway whose disposable Node can reach its WireGuard address on port 18468. The runner stages both trees as `orbit`, validates the workflow, and emits the source pins, run ID and sanitized comparison metrics. It disposes of the staged repository and both runtime fixtures. Each leg runs through PHP's authenticated HTTP entry point, and the assertions require Rust writer provenance on the candidate leg.

The Rust leg configures `ORBIT_RUST_TASK_CANCEL_SOCKET` on both processes and pins the PHP store with `ORBIT_RUST_TASK_CANCEL_STORE` in `device:inode` form. Both processes run under the same account with the same canonical SQLite and `ORBIT_HOME` paths. The Gateway machine-bus subscriber claims abandoned batches under the Task's execution lock.

## Paired Sync contract fixtures

Build the main Gateway test executable with `cargo test --locked --no-run` from the spike crate, using the shared cargo target directory. Run `sync/run-native-contract-pair STOCK_COMMIT CANDIDATE_TEST_BINARY` on this checkout. The stock commit must be present in the nested Gateway checkout. The runner stages the suite, pins the executable hash and stock source, validates the workflow, runs it as `orbit`, and verifies removal of the staging directory.

The workflow runs the stock PHP fixture suite and the Rust transition fixtures, including cancellation after publication and receipt correlation. Both legs use disposable databases. A signed Sync parity run still needs independently reserved disposable copies with a trusted HTTPS origin and real executor receipts. [Sync comparison scope](../../conn-project-tasks-design/tasks/sync-r1-comparison.md)

## Provision routing control

Run `apps/gateway-rust/swamp/tasks/provision/run-native-routing-control GATEWAY_COMMIT` from the repository root. This stages the pinned PHP Gateway and its matching dependencies on nested-gateway as `orbit`. Swamp runs the same authenticated start request with the Tasks socket unset and configured to an absent endpoint. Each leg starts Caddy and PHP-FPM on the nested WireGuard address on port 18469 with a fresh SQLite database.

Both legs check that no Operation or queued job exists and the group stays in Todo with no workspace. Provision admission stays in PHP and returns the same 422 placement error on both legs. [Run evidence](provision/evidence/routing-control.json)

## Public Sync admission

Stage the candidate and NATS executable according to the [managed service proof](../service-packaging/README.md). Run `gateway-task-sync-admission` with `sync/admission/proof.yaml` in the nested Swamp repository. The paired run uses fixture copy records with the start queue paused. It compares HTTP admission and MCP replay, validation and access refusals, one Activity per request, and the authorized Reverb admission frames with Rust publisher attribution. It also checks the HTTP outage and PHP switchback. This fixture covers admission and its outbox. Execution and terminal progress still require a live task copy and repository origin.
