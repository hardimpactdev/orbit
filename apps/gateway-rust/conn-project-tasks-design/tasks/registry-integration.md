# Tasks integration with the Gateway engine registry

The base is `e456184dbbac21d5fd595a1214862652c88ce1ea`. It includes the family registry and public route assignments from `a7b1c4cf1e48d0be0ee9455145eccec4bfa943c4`. Configuring the Tasks family socket on this base forwards task list, create, show, update and cancel. Sync, PR ready, PR merge, dependency merge and provision still reach the PHP controllers. Maintenance finish is internal to the observation transaction.

## Sync

The family registry selects the handler in `tasks_sync.rs` for `tasks.sync`. The worker takes the shared SQLite writer claim before loading the Operation and verifies the owner, run ID, plan ID and Instance fence. The receipt handler checks the reporting Node, order identity and expected primitive output. The transition retains the published-step drain and bounded resend window. When the graph finishes, the worker commits a finish marker and leaves the fence in place for PHP projection.

For qualified Engine admissions, `ORBIT_RUST_TASKS_SYNC=true` selects Rust with the configured `ORBIT_RUST_ENGINE_SOCKET`. PHP uses the existing credential cache and minting policy, stages its bytes under the target Node's content key, and commits the owner with the plan, run ID and signed graph under the Instance fence. Signing uses the existing worker. PHP projects the committed finish from event delivery, receipt delivery, or reconciliation. The original signed comparison needs independently reserved app-dev copies, a trusted HTTPS origin and live Node receipts.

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

The Gateway verifies the ready receipt's PR number and head, and bounds the dependency merge result to its admitted head and merge commit. The ready, merge, and dependency merge mutations still run on their existing provider workflows. An independent Rust provider writer requires the authority and reconciliation described above. Provision resolves the transferred instance.create key before looking at current placement. Maintenance finish continues inside the observe transaction.

The Wave 4 Swamp run passed the public provision and cancel routing control on nested-gateway. Both provision legs returned the same placement refusal. The configured cancel route returned 503 with the writer socket absent. The runner removed both runtime fixtures and its staging directory. [Wave 4 routing evidence](../../swamp/tasks/provision/evidence/wave4-routing-control.json)
