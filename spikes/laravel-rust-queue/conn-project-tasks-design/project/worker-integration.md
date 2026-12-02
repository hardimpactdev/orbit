# Project worker integration

The Project module exposes one engine handler for `project.detect`, `project.observe`, `project.pr_merge` and `project.routine`. The existing `project::ENGINE_HANDLER` entry in `conn_tasks/mod.rs` already registers this handler. Public HTTP still requires the parent to call a Project route registrar from `conn_tasks::register` once ingress admission is available. The parent baseline `e456184dbb` supplies the PHP Project family socket switch. It selects the complete public Project route group when configured. Observe enters from the scheduled PHP trigger and needs its own owner binding.

## Handoff

The Rust worker consumes a version 1 Operation with a persisted Rust owner, local plan matching the kind, `swamp_run_id` set to `engine-<id>`, a pending start and a pinned deadline and budget. A trusted producer must persist the result under the relevant engine state key before waking the worker. Each envelope contains `operation_id` and `outcome`. The worker checks it against the Operation and rechecks the admitted Project or PR identity. The private evidence envelope must come from the Gateway worker. Public request fields cannot supply this envelope.

| Kind | State and projection | Integration needed |
| --- | --- | --- |
| Detect | `project_detect` supplies the admitted snapshot and unchanged, fresh selector prefix. The worker updates inspection fields and preserves the retained registry and package data. | Attempt-bound head/tree reads and selection, authenticated continuation and stock failure mapping. |
| Observe | `project_observe` supplies the admitted snapshot, ordered typed PR readings and a findings refresh verdict. Scope covers groups with no maintenance payload. The worker rechecks the watched URL and captured state before updating each row. | Scheduled owner binding, authoritative findings read and refresh, and qualification under the admitted group snapshot. |
| PR merge | `project_pr_merge` supplies the admitted repository, number and expected head with a squash receipt, a refusal, or ambiguous PUT readback. The worker checks the Project lock and validates the readback before reporting a merged commit. | Scoped write grant and revoke, bounded squash transport, durable effect claim and authoritative readback. After dispatch, cancellation and recovery need to resolve the in-flight effect before clearing the lock. A lost PUT reply needs a readback, never a second PUT. |
| Routine | Captured Project settings, groups and UTC admission time determine the fulfilled or blocked weekly slot. Both have an empty requests array. | Keyed manual admission and binding under the same captured group snapshot. |

The SQLite settlement test covers the four bounded paths, Detect cancellation and replay, retained inspection state, a stale watched-PR snapshot and refusal on mismatched merge readback. The existing Swamp selector pair compares Detect and Routine with stock captures. The stock Observe and PR merge workflows exercise PHP independently. The public stock-versus-Rust matrix requires the integrations above. Keep the Project socket unset until all selected Project routes have handlers.

No PHP Gateway runtime files or parent-owned registration were edited. The nested test bundle uses a temporary Swamp repository to stage the stock proof definitions and a separately copied Rust test binary.
