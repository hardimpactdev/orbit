# Tasks integration with the Gateway engine registry

The base is `fdd9c1e3f5b621a8f2f1ea1670d19194f0ac96e5`, which includes the family registry at `c77157f0d8e674eaa39dff5903682a8b95b5ae15`. The current public Tasks routes and PHP worker selection are still authoritative.

## Sync

The family now has a registry handler in `tasks_sync.rs` and the existing plan in `tasks_sync_plan.rs`. Advance takes the shared SQLite writer claim before loading the operation. It verifies the Rust owner, run ID, plan ID and instance fence before selecting work. The receipt handler additionally checks the reporting Node and delegates receipt correlation to the receipt-bound helper. The plan retains the published-step drain and bounded resend window. When the graph finishes, the transition records the engine finish time and leaves the operation fence in place for projection.

The registration owned by the parent adds `mod tasks_sync;`, `mod tasks_sync_plan;` and `tasks_sync::ENGINE_HANDLER` to `conn_tasks::ENGINE_HANDLERS`. The handler selects only `tasks.sync`. It adds no public route.

Register it after the engine exposes the existing transition interfaces to family modules. The temporary test wiring used these interfaces.

- `engine` exposed `OpRow`, `StepRow`, `EXPIRES_AFTER_MS`, `TERMINAL`, `change`, `claim`, `fail`, `operation`, `progress`, `put_content`, `receipt_step`, `state_of`, `step_update`, `steps` and `StepRow::spec`.
- Operation queries also loaded `lock_key`. Step queries also loaded `first_order_expires_ms`, `optional`, `on_failure` and `success`. These columns already exist in Gateway.
- `engine::receipt_bound` was attached using the existing `engine_receipt_bound.rs`. The shared helper needs the current flat receipt line and `orbit_nats::machine::Outcome` in place of the removed executor-core receipt wrapper. Its signer entry used the current engine signer. Production diagnostic writes must retain PHP's existing sanitization contract.

Before selecting Rust at admission, PHP must bind `engine.owner = rust`, `engine.plan = tasks.sync.signed-v1`, the run ID and current signed step graph with the instance fence. PHP owns the credential admission and refresh behavior. The Rust Fetch step uses the credential digest, so the first publication requires the corresponding content under the Node's key. PHP also needs a finish handoff for a committed engine finish marker and must retry that handoff during reconciliation. Keep credential cleanup and the established `TaskSyncProjection::applyEngine` result and terminal settlement. An ordinary paired run still needs a reserved disposable app-dev copy and a trusted disposable HTTPS origin.

## Other Tasks operations

| Operation | Integration dependency |
| --- | --- |
| Cancel | Restore the Tasks PHP qualification and descriptor handoff, the private writer listener and the effect-relay schema and consumer before selecting the existing writer. The socket receives the same group flock that PHP acquired. A matching replay must stay read-only. The native pair runner stopped at the missing `RustTaskCancel.php` preflight on this base. |
| PR ready | Needs a typed provider transport, durable write ownership and authoritative readback for the eligible automatic draft transition. Selection must preserve the admitted head and controlled writer scope because GitHub's ready mutation identifies the PR by ID. |
| PR merge | Needs a typed provider transport and durable reconciliation of a possibly accepted SHA-guarded squash. Keep checked-head authorization and the group fence through readback and token retirement. |
| Dependency merge | Needs repository, registry and provenance adapters with the existing validation policy, then a durable conditional squash and reconciliation owner. |
| Maintenance finish | Selected finish writes occur in the same PHP transaction as the observe projection. A separate SQLite connection cannot read those uncommitted changes or commit as part of that transaction. |
| Provision | Current admission transfers the key and successful creation to `instance.create`. The Tasks kind is retained for request scope and legacy projection. It has no new durable run to register. |

The nested Swamp stock workflows exercise all seven source contracts. The Sync contract pair runs those PHP fixtures alongside the Rust transition fixtures with fixture receipts. An ordinary authenticated request, real signed execution and terminal projection comparison are still required for parity.
