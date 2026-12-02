# Project worker integration

The Project module exposes one engine handler for `project.detect`, `project.observe`, `project.pr_merge` and `project.routine`. The existing `project::ENGINE_HANDLER` entry in `conn_tasks/mod.rs` already registers this handler. The fulfilled manual Routine uses the existing private engine socket and has no Project route registrar. The Project family socket selects the complete public Project route group. Leave it unset for the Routine worker rollout so PHP can perform request validation and admission. Observe enters from the scheduled PHP trigger and needs its own owner binding.

## Handoff

The Rust worker consumes a version 1 Operation with a persisted Rust owner, local plan matching the kind, `swamp_run_id` set to `engine-<id>`, a pending start and a pinned deadline and budget. A trusted producer must persist the result under the relevant engine state key before waking the worker. Each envelope contains `operation_id` and `outcome`. The worker checks it against the Operation and rechecks the admitted Project or PR identity. The private evidence envelope must come from the Gateway worker. Public request fields cannot supply this envelope.

| Kind | State and projection | Integration needed |
| --- | --- | --- |
| Detect | `project_detect` supplies the admitted snapshot and unchanged, fresh selector prefix. The worker updates inspection fields and preserves the retained registry and package data. | Attempt-bound head/tree reads and selection, authenticated continuation and stock failure mapping. |
| Observe | `project_observe` supplies the admitted snapshot, ordered typed PR readings and a findings refresh verdict. Scope covers groups with no maintenance payload. The worker rechecks the watched URL and captured state before updating each row. | Scheduled owner binding, authoritative findings read and refresh, and qualification under the admitted group snapshot. |
| PR merge | `project_pr_merge` supplies the admitted repository, number and expected head with a squash receipt, a refusal, or ambiguous PUT readback. The worker checks the Project lock and validates the readback before reporting a merged commit. | Scoped write grant and revoke, bounded squash transport, durable effect claim and authoritative readback. After dispatch, cancellation and recovery need to resolve the in-flight effect before clearing the lock. A lost PUT reply needs a readback, never a second PUT. |
| Routine | Captured Project settings, groups and UTC admission time determine the fulfilled or blocked weekly slot. Both have an empty requests array. | PHP admits the keyed manual request and binds the version 1 Operation in the transaction that captures the groups. |

The SQLite settlement test covers the four bounded paths, Detect cancellation and replay, retained inspection state, a stale watched-PR snapshot and refusal on mismatched merge readback. The existing Swamp selector pair compares Detect and Routine with stock captures. The stock Observe and PR merge workflows exercise PHP independently. The public stock-versus-Rust matrix requires the integrations above. Keep the Project socket unset until all selected Project routes have handlers.

## Routine rollout

Set `ORBIT_ENGINE_KINDS` to include `project.routine` and configure `ORBIT_RUST_ENGINE_SOCKET` on the PHP Gateway. PHP binds Rust ownership only for the keyed manual request with a completed group carrying the current weekly schedule marker and matching Project policy. Scheduled requests and manual requests that can create a group continue through the stock workflow. The reconciler republishes a pending local start after an interrupted wake.

The [Routine worker pair](../../swamp/project/routine/worker-pair.yaml) uses the normal PHP API route in a disposable Gateway fixture. It projects a result from the stock Swamp selector on one Operation and dispatches the private engine start event to the actual Rust worker on another Operation. It compares terminal SQLite results, checks replay and the preserved Task row, and removes the fixture and worker. The fixture supplies the native run binding and invokes the engine event directly.
