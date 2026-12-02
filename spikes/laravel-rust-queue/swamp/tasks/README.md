# Tasks stock PHP baselines

Run each `proof.yaml` in a new Swamp repository on the nested Gateway. Stage this directory under a unique temporary directory owned by the nested Gateway's `orbit` user. Enter that directory, initialize it with `swamp repo init . --tool none --no-vault`, and copy each operation's `proof.yaml` to `workflows/workflow-<operation>.yaml`.

Use the nested Gateway's configured Swamp identity. The key stays in its configured file. Pass these workflow inputs.

- `proof_root` points to the staged directory containing `run-stock-contract`.
- `stock_root` points to a source repository with installed Gateway Composer dependencies for the selected lockfile.
- `stock_commit` is the full Git SHA of the stock source to archive.

For example, the sync workflow is `tasks-sync-stock-contract`. Run with a deadline of 190 seconds. The command stages committed files in a fresh checkout, copies the installed packages, and clears the environment before launching Pest. PHPUnit uses its stock testing bootstrap and disposable SQLite. Only exit status, test counts and cleanup markers enter Swamp output. Remove the staged Swamp repo after collecting those observations.

The baselines test stock Gateway contracts. The sync suite exercises the signed DAG with fixture receipts, including cancellation and fallback. The live sync proof requires a disposable copy and repository origin as described in the [sync comparison](../../conn-project-tasks-design/tasks/sync-r1-comparison.md). Cancel's previous paired proof is in the [cancel archive](../../conn-project-tasks-design/tasks/cancel-r2-native/README.md).
