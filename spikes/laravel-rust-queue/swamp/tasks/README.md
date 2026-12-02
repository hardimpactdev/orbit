# Tasks stock PHP baselines

Run each `proof.yaml` in a new Swamp repository on the nested Gateway. Stage this directory under a unique temporary directory owned by the nested Gateway's `orbit` user. Enter that directory, initialize it with `swamp repo init . --tool none --no-vault`, and copy each operation's `proof.yaml` to `workflows/workflow-<operation>.yaml`.

Use the nested Gateway's configured Swamp identity. The key stays in its configured file. Pass these workflow inputs.

- `proof_root` points to the staged directory containing `run-stock-contract`.
- `stock_root` points to a source repository with installed Gateway Composer dependencies for the selected lockfile.
- `stock_commit` is the full Git SHA of the stock source to archive.

For example, the sync workflow is `tasks-sync-stock-contract`. Run with a deadline of 190 seconds. The command stages committed files in a fresh checkout, copies the installed packages, and clears the environment before launching Pest. PHPUnit uses its stock testing bootstrap and disposable SQLite. Only exit status, test counts and cleanup markers enter Swamp output. Remove the staged Swamp repo after collecting those observations.

The baselines test stock Gateway contracts. The sync suite exercises the signed DAG with fixture receipts, including cancellation and fallback. The live sync proof requires a disposable copy and repository origin as described in the [sync comparison](../../conn-project-tasks-design/tasks/sync-r1-comparison.md). Cancel's previous paired proof is in the [cancel archive](../../conn-project-tasks-design/tasks/cancel-r2-native/README.md).

## Paired cancel proof

From the repository root, run `spikes/laravel-rust-queue/swamp/tasks/cancel/run-native-pair STOCK_COMMIT CANDIDATE_COMMIT CANDIDATE_BINARY`. Use matching PHP lockfiles, a candidate binary built from the given commit, and a nested Gateway whose disposable Node can reach its WireGuard address on port 18468. The runner stages both trees as `orbit`, validates the workflow, and emits the source pins, run ID and sanitized comparison metrics. It disposes of the staged repository and both runtime fixtures. Each leg runs through PHP's authenticated HTTP entry point, and the assertions require Rust writer provenance on the candidate leg.

The merged Phase 2 base cannot start that pair. It carries the Rust cancel writer source, but needs the PHP lock-transfer hook, qualification SQL, effect relay schema, and the private listener boot path. Restore the matching cancel support before registering the listener through `task_cancel::serve`. The current writer calls private or absent shared helpers for socket binding and notice snapshots.

Sync's existing modules need to be attached under the engine where their `pub(super)` interfaces can reuse the engine internals. The hooks are `task_sync_runtime::reserve` and `task_sync_runtime::dispatch`, with receipt handling through `engine_receipt_bound` and output validation through `task_sync::output_valid`. The active engine also needs the bound plan and instance fence, PHP admission ownership selection, and PHP result projection. The live proof needs reserved copies and an isolated trusted origin as described in the [sync comparison](../../conn-project-tasks-design/tasks/sync-r1-comparison.md).
