# Stock PHP baselines

Run each workflow from the migration worktree on Beast's `mig-conn-tasks` instance. The launcher stages the chosen Git revision in a fresh private directory under the nested Gateway's `orbit` account. It checks Composer lockfile equality before reusing the nested install. Swamp uses the account's existing local key file. The tests use stock in-memory SQLite and isolated temporary directories. The workflow asserts the stock test verdict and checks runtime cleanup after the case finishes, including on failure. The launcher removes the staged source, vendor tree and private Swamp repository after every run.

```bash
spikes/laravel-rust-queue/swamp/proof/run/run-stock proof.verify origin/main
spikes/laravel-rust-queue/swamp/proof/run/run-stock proof.command origin/main
spikes/laravel-rust-queue/swamp/proof/run/run-stock proof.run origin/main
spikes/laravel-rust-queue/swamp/proof/run/run-stock executor.proof origin/main
spikes/laravel-rust-queue/swamp/proof/run/run-stock executor.power_proof origin/main
```

These workflows exercise the stock Gateway's admission, reducer and lifecycle assertions through Pest. The native fleet cases require extra fixtures.

| Kind | Baseline assertion scope | Fixture for a native parity run |
| --- | --- | --- |
| `proof.verify` | Standalone admission and terminal report projection | Ready disposable task-owned copy with a working nested fleet |
| `proof.command` | Assigned batch and terminal projection, including interruption and cleanup dispatch | Trusted selection and an eligible disposable proof copy |
| `proof.run` | Parent admission, equal-base selection and nonancestor refusal | Controlled trusted GitHub source for the ordinary keyed CLI and queue case |
| `executor.proof` | Signed no-op, first result, replay, wait and close | Enrolled no-op executor, matching fixture key and serving Reverb with the result listener |
| `executor.power_proof` | Power admission, signed target and terminal projection | Owned disposable swap-backed clone with T3 and Vite and independently qualified teardown |

Treat a passing baseline as PHP contract evidence. A paired run must independently verify placement, host effects, receipts and teardown for both legs before the ledger records parity.
