# Beast 4225 operation migration handoff

## Delegated decision rule

On 2026-12-01 UTC Nick delegated approval of exact operation-flow revisions to the parent after personal review of raw charts, dependencies and pinned PHP. An approval records its scope and named exclusions. Audit direct and conditional calls, child dispatch, vault/control APIs, cancellations, timeouts, retries and later effects before releasing the selected scope. Preserve the original PHP reference and native Swamp proof runner. Stock selection excluded before candidate admission and a Rust-owned Operation cannot fall back to Swamp. Earlier Nick decisions, superseded charts, native results and holds retain their exact provenance.

## Loaded inventory and work order

Bootstrapped the Beast Gateway with in-memory SQLite and array cache. At lead source `21852095ee922bb6063ebaa185268e9da5391f8a`, the loaded `OperationKinds` registry has **129** durable IDs across **23** prefixes, the loaded direct registry has **119** entries and **16** kinds have PHP engine bindings. The panel's pinned snapshot `2fdece380f431f9a2018857dd5a3c6695593e2d8` shows 130 IDs. Its only additional entry is `firewall.list`, the proved read. Public route names, synchronous calls and aliases are separate from durable kind IDs. The recorded public audit covers 355 operator routes in 31 route families, including the already-proven Activity reads. [Panel inventory audit](swamp/evidence/panel-family-audit-4225.json) · [Loaded registry](../../apps/gateway/app/Domain/Operations/OperationKinds.php) · [PHP engine bindings](../../apps/gateway/app/Domain/Engine/EngineKinds.php)

Continue the established Route, Process, Instance and Schedule lanes. Use the small Gateway-local families next as slots clear. The queue below names concrete slices. A row identifying missing charts is a planning status, not a design approval.

| Durable prefix | Loaded verbs | Coverage and next slice |
|---|---|---|
| route | `caddy_converge`, `create`, `destroy`, `target_set`, `update` | Five pinned revisions. Create, Update and Destroy have ordinary paired evidence. Caddy Converge and Target Set have existing active owners. |
| process | `create`, `destroy`, `install_instance_definitions`, `restart`, `start`, `stop`, `update`, `upgrade` | Eight revised kinds. Start and Stop have exact paired evidence. Restart R2 is released below. Create, Update, Destroy, Upgrade and the internal installer need scoped reviews of their concrete runtime gaps. |
| instance | `clone`, `complete`, `connection_environment`, `create`, `deploy`, `destroy`, `env_import`, `finalize`, `fleet`, `mail_update`, `migrate`, `node_service_detach`, `php_index`, `register`, `restore`, `rollback`, `run_steps`, `seed_copy`, `server_switch`, `sleep`, `start`, `sync_environment`, `transfer`, `unregister`, `wake` | All 25 have prior handoff charts and history. Re-audit each selected path under the delegated runtime rule. First shortlist is Sleep, genuine no-work Complete, then Fleet's child execution, each subject to source review. |
| schedule | `create`, `destroy`, `disable`, `enable`, `install_instance_definitions`, `run` | Enable and Disable drafts exist. Create, Run, Destroy and internal Install are assigned for new charts. Enable can only progress in the declared retained host-timer scope after the delayed-fire boundary is recorded. |
| firewall | `allow`, `deny`, `remove` | Existing verified Allow, Deny and Remove scopes. The panel also tracks the proven List read. Re-audit uncovered distribution/fallback branches before broader credit. |
| websocket | `app_create`, `app_destroy`, `app_rotate`, `sync` | Next unowned small chart family. Gateway-local registration makes all four first-pass candidates for a source audit. |
| analytics | `disable`, `enable`, `update` | Unowned charts. Group credentials/configuration and update paths. |
| metrics | `credentials_reset`, `disable`, `enable`, `exporter_disable`, `exporter_enable` | Unowned charts. Group exporter lifecycle separately from credentials and scheduler callbacks. |
| database | `create`, `destroy`, `import`, `read`, `update`, `write` | Unowned charts. Group read/write separately from lifecycle/import. |
| database_server | `close`, `create`, `destroy` | Unowned charts. Coordinate with database lifecycle, health and defined ownership. |
| database_user | `create` | Unowned chart. Coordinate with database credential custody. |
| cluster | `router_set`, `router_unset` | Unowned charts. Trace router publish and dependent Node work together. |
| tool | `apt_repository_add`, `apt_repository_remove`, `converge`, `install`, `release`, `remove`, `update` | Unowned charts. Reuse existing package/host primitive evidence where the exact contract matches. |
| node | `add`, `agent_rekey`, `base_inventory`, `converge`, `remove`, `role_add`, `role_converge`, `role_relocate`, `role_remove`, `ssh_access_converge`, `update`, `worker_known_hosts` | Unowned charts. Separate role/tool/route compositions from peer and inventory lifecycle. |
| conn | `environment_renew`, `environment_restart`, `gateway_sessions_revoke`, `launch`, `launch_dispatch`, `launch_inspect`, `pairing_create`, `pairing_revoke`, `session_hold` | Unowned charts. Separate Gateway launch coordinator, its children and environment/session work. |
| project | `detect`, `observe`, `pr_merge`, `routine` | Unowned charts. Separate read/observe behavior, routine callbacks and merge. |
| tasks | `cancel`, `check`, `copy_turn`, `dependency_merge`, `maintenance_finish`, `pr_merge`, `pr_ready`, `provision`, `publish`, `sync` | Unowned charts. Start with the existing signed tasks.sync PHP flow when its admitted branch is ready, then group copy/PR and managed operations. |
| vault | `setup`, `sync`, `teardown` | Unowned charts. Trace credential custody and operational setup, synchronization and teardown. |
| ai_router | `model_forwarder`, `task_guard` | Unowned charts. Verify provider execution and task-related children. |
| fleet | `cli_converge`, `conn_server_rollout`, `peer_dns`, `reboot`, `rollout` | Unowned charts. Existing rollout reference is preserved. Isolated chart audit only until a disposable case is qualified. |
| gateway | `release` | Unowned release chart. Chart the execution boundary in isolation; production rollout is outside this spike. |
| proof | `command`, `run`, `verify` | Unowned coordinator charts. Preserve the native Swamp proof runner role and distinguish it from product-candidate runtime. |
| executor | `power_proof`, `proof` | Unowned proof-only operation charts. Preserve their admission and fixture-only role. |

## Released revisions and active ownership

| Slice | Exact approval and coverage | Execution and proof |
|---|---|---|
| `process.restart` R2 | **Parent approved under Nick's delegation, 2026-12-01 UTC.** Commit `8fe333d415345ce061f24a4b76dbd7d0d1609a81`, chart blob `1115cb420c0e14d10c3f6dfc72cc2c384286f992`, brief blob `39e0c38431d04677c67e86d29976878b016b560c`. Reviewed the public PHP admission, capability selection, persistent owner, fenced read/restart, terminal Process projection, and cancel, expiry and reconcile branches. Approval covers only the Node-owned ordinary app-dev host systemd worker with the two advertised executor capabilities and all listed exclusions. R1 remains history. [Chart](process-control/restart-r2.mmd) · [Source and Swamp audit](process-control/restart-r2-review.md) | Implementation release is scoped to the chart. The paired `control-restart-unit` case is planned. |
| `process.start` and `process.stop` | Earlier individual Nick approvals on the exact R1 pins. | Both paired cases passed at `093accd6ee` and shared binary `f94c72edcba2`. Start evidence `1d55ab54ef`; Stop evidence `0577a199e8`. Type-only follow-up `277d766d19` has focused checks. [Process handoff](process-review.md) |
| Route Caddy Converge and Target Set | Earlier explicit approvals stay attached to their reviewed pins and scopes. | Existing two owners continue. Caddy owns the shared staged publisher and combined Route build. [Route handoff](route-create-review.md) |
| Schedule next charts | Owns the missing four kinds as one chart preparation slice. Individual exact approvals await source review. | `schedule.create`, `schedule.run`, `schedule.destroy`, and internal `schedule.install_instance_definitions`. |

## Dependency decisions open

- **Instance Sleep / Wake.** Pinned `ExecutorWake::complete` calls `recoverInSwamp` on a `!$sleep` condition. Sleep R1 `1f4bf913` therefore has a smaller candidate, with `beforeSleep` extensions and API ownership still to audit. Wake R1 `ea7162fd` retains an unresolved stopped-boot/recovery branch. A managed-frozen wake claim cannot cover that branch. [Power completion](../../apps/gateway/app/Domain/Instances/Power/ExecutorWake.php:280) · [Instance handoff](instance-review.md)
- **Schedule Enable / Disable.** Enable R1's selected retained app-dev timer uses one strict order. Native cron and live production branches still use Swamp, and subsequent timer `schedule.run` execution needs its own audit. Disable R1 needs both persisted override removal and a live trigger update. These pins do not clear whole-operation runtime coverage. [Schedule handoff](schedule-review.md)
- **Instance schedules.** Transfer gates published Swamp Schedules before changes and republishes only after terminal commit. Destroy and Unregister gate the full removal set, including Swamp rows with no workflow ID. Schedule-free scope remains a subset. [Instance Schedule clarifications](instance-review.md#swamp-runtime-and-guest-session-boundaries)
