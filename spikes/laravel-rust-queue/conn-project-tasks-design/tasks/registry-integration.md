# Tasks integration with the Gateway engine registry

The base is `e456184dbbac21d5fd595a1214862652c88ce1ea`. It includes the family registry and public route assignments from `a7b1c4cf1e48d0be0ee9455145eccec4bfa943c4`. Configuring the Tasks family socket on this base forwards task list, create, show, update and cancel. Sync, PR ready, PR merge, dependency merge and provision still reach the PHP controllers. Maintenance finish is internal to the observation transaction.

## Sync

The family now has a registry handler in `tasks_sync.rs` and the existing plan in `tasks_sync_plan.rs`. Advance takes the shared SQLite writer claim before loading the operation. It verifies the Rust owner, run ID, plan ID and instance fence before selecting work. The receipt handler additionally checks the reporting Node and delegates receipt correlation to the receipt-bound helper. The plan retains the published-step drain and bounded resend window. When the graph finishes, the transition records the engine finish time and leaves the operation fence in place for projection.

The registration owned by the parent adds `mod tasks_sync;`, `mod tasks_sync_plan;` and `tasks_sync::ENGINE_HANDLER` to `conn_tasks::ENGINE_HANDLERS`. The handler selects only `tasks.sync`. It adds no public route.

Register it after the engine exposes the existing transition interfaces to family modules. The temporary test wiring used these interfaces.

- `engine` exposed `OpRow`, `StepRow`, `EXPIRES_AFTER_MS`, `TERMINAL`, `change`, `claim`, `fail`, `operation`, `progress`, `put_content`, `receipt_step`, `state_of`, `step_update`, `steps` and `StepRow::spec`.
- Operation queries also loaded `lock_key`. Step queries also loaded `first_order_expires_ms`, `optional`, `on_failure` and `success`. These columns already exist in Gateway.
- `engine::receipt_bound` was attached using the existing `engine_receipt_bound.rs`. The shared helper needs the current flat receipt line and `orbit_nats::machine::Outcome` in place of the removed executor-core receipt wrapper. Its signer entry used the current engine signer. Production diagnostic writes must retain PHP's existing sanitization contract.

Before publishing the start event, the PHP engine must bind `engine.owner = rust`, `engine.plan = tasks.sync.signed-v1`, the run ID and signed step graph with the instance fence in one transaction. `Engine::start` currently replaces the engine state after its bind callback, so ownership set only in that callback would be lost.

The Rust fetch order refers to the admitted credential by digest. The sender needs the Node-scoped content for that digest before first publication. PHP's stock `TaskSyncEngineFlow` keeps the bytes in an encrypted cache entry and can refresh them before first publication. The runtime handoff needs to reuse that policy, carry only the digest on the order, and preserve the original digest once publication is possible.

After a private worker delivery commits, `Engine::onEvent` and `Engine::onReceipt` currently return when Rust owns the Operation. They need a projection handoff that sees the committed finish marker and calls the existing PHP finish path, including its retry and credential cleanup. Redelivery and reconciliation must still reach projection after a crash between the Rust commit and the PHP projection. The fence is held until PHP settles the Operation. An ordinary paired run needs a disposable app-dev copy and trusted HTTPS origin.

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

## Wave 4 handoff

The PHP execution lock now exposes the held file description for transfer and uses close-only cleanup once a transfer is attempted. A socket-pair regression exercises custody across a throwing PHP scope. Public Cancel still needs the qualification query, descriptor exchange, SQLite store identity check, and grouped effect relay. The Rust listener also needs writable_gateway and unix_descriptor registered, access to the private socket binder, and an Operation snapshot helper that can record both notice identities in the cancel transaction. Keep public PHP admission ahead of the private writer when wiring the cancel route.

A committed tasks.sync.signed-v1 finish can now enter PHP projection through the engine event path while the worker is offline. The receipt path projects after the worker acknowledges the commit, and late receipts still reach the Rust worker. Admission still needs to bind the Rust owner with the plan, run, graph, and copy fence. The first publishing attempt needs the Node-scoped credential content for the persisted digest. The parent registration in the Sync section still depends on the shared receipt interfaces listed there.

The Gateway verifies the ready receipt's PR number and head, and bounds the dependency merge result to its admitted head and merge commit. The ready, merge, and dependency merge mutations still run on their existing provider workflows. An independent Rust provider writer requires the authority and reconciliation described above. Provision resolves the transferred instance.create key before looking at current placement. Maintenance finish continues inside the observe transaction.

The Wave 4 Swamp run passed the public provision and cancel routing control on nested-gateway. Both provision legs returned the same placement refusal. The configured cancel route returned 503 with the writer socket absent. The runner removed both runtime fixtures and its staging directory. [Wave 4 routing evidence](../../swamp/tasks/provision/evidence/wave4-routing-control.json)
