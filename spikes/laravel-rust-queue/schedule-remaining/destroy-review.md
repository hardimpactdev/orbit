# Schedule destroy review

[Optimized chart](destroy.mmd). Draft for parent audit. Beast `gateway-rust-spike` Instance `4225`, isolated `t3/1523b393` at clean base `21852095ee922bb6063ebaa185268e9da5391f8a`. Stock PHP and docs are pinned at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Paths and blobs below refer to that stock revision unless marked otherwise.

## Existing and ingress

[Existing raw chart](../../../docs/cli/schedule/destroy.mmd) is `docs/cli/schedule/destroy.mmd`, blob `08ea0b05339007f105f25339e75b5d271ee0cdb0`, last chart commit `71f50fa7bff15ba9e96b436337fd598940884411`. The raw chart is preserved. CLI confirms removal and calls the same empty-body DELETE as MCP. Require UUID and access through the active WireGuard peer and owning Node. The Project-name form deletes a definition via the Project API, with existing copies retained. The public controller always takes the ordinary noncascade admission path. Native removal from Instance destruction calls `NativeSchedules::removeForInstances` directly before the Instance run, without admitting this public Schedule Operation.

## Pre-effect eligibility and blocked contracts

Select by stored trigger, current owner and placement, and required effects before marking the row `removing`, issuing native control or scheduling a worker. Preserve native Instance migration guard. For a retained timer use removal placement and recorded host, the Instance admission lock where applicable and the UUID fence. Public legacy `trigger=container` is refused before that workflow. Leave unmatched routes on PHP before effects. Once a Rust owner binds, retries, cancellation, expiry, terminal verification and record deletion stay with that owner. The shared PHP queue, native cancellation and history readers remain stock-only for this kind.

- **Native.** Stock PHP marks `removing`, calls `workflow.trigger.remove` even with no workflow ID, calls `workflow.delete` by name only when an ID was recorded, and calls `vault.delete` regardless. It accepts documented missing replies, including the pinned serve missing-workflow error, and forgets the cached command-copy digest after confirmed key removal/absence. Require the exact persisted and live removal rules, named-workflow deletion, protected key deletion and repeat behavior. A control error records `failed_step=remove` and the stock error while retaining `removing`. An unconfirmed exchange can follow an applied effect. A subsequent admitted repeat treats absent resources as done. Only confirmed removal precedes a transaction that records success, deletes the row and broadcasts its deletion. A completed keyed replay uses the ordinary HTTP replay rules. A new absent UUID follows normal binding.
- **Retained host.** The loaded `operation-schedule-destroy` checks service idle only for `cascade=true` and stops the service only for `cascade=false`. The Existing chart and assertion text label that inverse case differently. The public noncascade workflow has no separate `schedule.run_active` preflight. The cascade guard accepts inactive, failed or unknown, and refuses active or transitional states before changing the timer. Both successful paths stop/disable the timer, remove four managed paths, reload the manager and check absent files plus a stopped, disabled, unloaded timer. The older synchronous `DestroyScheduleAction::execute` and runtime manager are distinct from public `admit`. Preserve the loaded path and leave the docs discrepancy for parent review.
- **Host resource gaps.** `file.ensure` and `systemd.unit.ensure` are one-resource operations. A converging stop is insufficient for the exact absent/unloaded end check. Strict ensure expects a loaded unit and the host variant does not reload the manager. Need a verified manager reload and absent/unloaded observation, service activity and stop semantics, guarded path cleanup, and a retryable receipt chain. The host service stops its admission oneshot on the ordinary path. That is a different effect from cancelling a previously admitted transient command.
- **Live AppProd.** The alternate workflow rechecks production placement and resolves one per-Operation vault plan on private stdin. The helper validates the owner, locks/selects the live release, disables and stops the present timer, removes the guest timer, service and private script, reloads the guest, and atomically updates the host release record. It permits an already running guest command to finish. Exact live-release locking, scoped guest operations, private plan delivery and host record publication are open.
- **Stock async projection.** Host selects `schedule / Check the removal`. AppProd selects `schedule / Apply the live Schedule`. After-commit start, pre-submit retry, uncertain native start-key recovery, cancellation and timeout settlement use the common native path. Only a matched succeeded terminal deletes the Schedule and broadcasts. Other matched terminal outcomes retain `removing` and the error for retry. A generic pre-start refusal or expiry can end the Operation without copying the error to the Schedule row. [Run review](run-review.md)

## Runtime Swamp audit

Native destroy synchronously controls serve and its vault. An already-started cron root can finish through its Swamp child and independent fire history. `ScheduleFires` can use ownership tags after deletion, but the normal finished-run poll only selects workflow IDs still known to a Schedule row. A fire that finishes after deletion and was never selected by the poll has no assured discovery path at this pin. Preserve that boundary and require evidence before claiming it as guaranteed. Earlier Operation history is retained. The retained host branch uses one native root and cfgmgmt/SSH, then native terminal reads. Live AppProd adds the vault plan, worker vault read and SSH helper. No branch has been selected for Rust.

## One planned native PHP comparison

**`destroy-disabled-native-node-schedule`.** Create the same disabled Node-owned cron fixture through the ordinary public create on each disposable leg. Submit the real authorized DELETE once with a fresh key. Require immediate 202 with terminal `succeeded` and `ready=true`, prior Operation history retained, row and named workflow gone, effective trigger absent and command copy absent. The disabled fixture exercises removal with the override already absent and still requires both workflow and vault deletion. Record the actual reply form. Observe downstream state through scoped reads outside the DELETE counts. PHP baseline has one DELETE, three synchronous Swamp requests and replies, zero destroy runs, **zero signed orders and zero signed receipts**. For a native copy with no recorded workflow ID, the source count is two requests. For retained host noncascade, one root executes 12 expanded Node-facing tasks. Those tasks and chart rows carry no signed-order implication. The candidate's signed counts and harness assertions for effective override and private key absence remain open. Prior cases are preserved. This case is unrun.

## Validation

Scratch `bin/check-flows` and `bin/docs-flows` passed. The pinned Orbit renderer opened 26 Existing and 14 Optimized rows, checked their annotations and handled keyboard navigation. The preserved Existing source has two unannotated steps. The row counts describe the visual grouping.

## Source pins

The loader imports each domain declaration with its native selector and workflow choices. Of the Schedule kinds, the PHP engine registry binds only enable. The stock docs, workflow and proof files below remain the references for behavior and earlier cases.

| Stock path | Git blob |
| --- | --- |
| [docs/reference/schedules.md](../../../docs/reference/schedules.md) | `1143ad9c087f970cfd554dd88c181ac038d4bc15` |
| [docs/decisions/0244-track-every-action-as-one-task.md](../../../docs/decisions/0244-track-every-action-as-one-task.md) | `e091da2942fcfaf7b9828cc2a5e320c98e4463a1` |
| [docs/flow.js](../../../docs/flow.js) | `aba4257e38b09c1762fc8e9864c60f5c0c38d635` |
| [apps/gateway/app/Domain/Operations/DirectOperation.php](../../../apps/gateway/app/Domain/Operations/DirectOperation.php) | `7ef6cff53603436ae5455c62a5804388b84ef9af` |
| [apps/gateway/app/Domain/Schedules/direct-operations.php](../../../apps/gateway/app/Domain/Schedules/direct-operations.php) | `74589d109915340c85a395b1023331df50ce696d` |
| [apps/gateway/app/Domain/Engine/EngineKinds.php](../../../apps/gateway/app/Domain/Engine/EngineKinds.php) | `5780546f3f2c17fd103ccfabb21eccc0bfafebe3` |
| [apps/gateway/app/Domain/Schedules/ScheduleOperationAdmission.php](../../../apps/gateway/app/Domain/Schedules/ScheduleOperationAdmission.php) | `d707ee6dd06de15021bd4ab81355b6ab3e321457` |
| [apps/gateway/app/Domain/Schedules/ScheduleTargetResolver.php](../../../apps/gateway/app/Domain/Schedules/ScheduleTargetResolver.php) | `b494ac4d6ff35349c4521d0cd4aa1125c5a83774` |
| [apps/gateway/app/Domain/Schedules/ScheduleControlProjection.php](../../../apps/gateway/app/Domain/Schedules/ScheduleControlProjection.php) | `7c784f01fd0530233967b505dd0ab657ae0409a2` |
| [apps/gateway/app/Domain/Schedules/ScheduleOperationCompletion.php](../../../apps/gateway/app/Domain/Schedules/ScheduleOperationCompletion.php) | `e0d88b9d23213af5cb732ba586fbe5022c846a57` |
| [apps/gateway/app/Actions/Operations/StartOperationAction.php](../../../apps/gateway/app/Actions/Operations/StartOperationAction.php) | `73aa746b9211fd84094b6bd7ec30e925358f3ecf` |
| [apps/gateway/app/Infrastructure/Swamp/SwampDispatch.php](../../../apps/gateway/app/Infrastructure/Swamp/SwampDispatch.php) | `792b1f48fe6bcb09e9036fa29518faee47a2c744` |
| [apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php](../../../apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php) | `9fbc68c5c955a55b9c5aea57b334f8657096f29b` |
| [apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php](../../../apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php) | `9d32535286de9084b67c04cce33581f6d786d3fb` |
| [apps/gateway/routes/api/schedule.php](../../../apps/gateway/routes/api/schedule.php) | `1227f517319f993850ebcedcdd6abae68c001fed` |
| [apps/gateway/app/Http/Controllers/Api/SchedulesController.php](../../../apps/gateway/app/Http/Controllers/Api/SchedulesController.php) | `aa2299363bc6f79dadadc3994b687df0b31c0ebd` |
| [apps/gateway/app/Domain/Schedules/NativeSchedules.php](../../../apps/gateway/app/Domain/Schedules/NativeSchedules.php) | `cd60b7f2f2e6b12f87a0440593fae61fb0fea104` |
| [apps/gateway/app/Infrastructure/Swamp/SwampScheduleWorkflows.php](../../../apps/gateway/app/Infrastructure/Swamp/SwampScheduleWorkflows.php) | `b67dae449b0d0f7b6a7c2671be19c57b66af698d` |
| [apps/gateway/app/Infrastructure/Swamp/SwampVaultExecutionCopy.php](../../../apps/gateway/app/Infrastructure/Swamp/SwampVaultExecutionCopy.php) | `eaf86561fbd179aa8b23b7958a98f43424405e9d` |
| [apps/gateway/app/Domain/Instances/Deployment/ProductionContainerRelease.php](../../../apps/gateway/app/Domain/Instances/Deployment/ProductionContainerRelease.php) | `3af4c5e6c6894f77122b1ed84cafca2d65d83239` |
| [apps/gateway/app/Domain/Instances/Deployment/ProductionContainerUnits.php](../../../apps/gateway/app/Domain/Instances/Deployment/ProductionContainerUnits.php) | `e0195594ac5b4735c34d1d8d3a172a05e19b19d7` |
| [swamp/ansible/files/instance-control-schedule.py](../../../swamp/ansible/files/instance-control-schedule.py) | `ce2224626ff36cae3da436308538313adf50c3db` |
| [docs/cli/schedule/destroy.mdx](../../../docs/cli/schedule/destroy.mdx) | `69c25b95935474d98ad69cc93120f716e029e787` |
| [apps/gateway/app/Actions/Schedules/DestroyScheduleAction.php](../../../apps/gateway/app/Actions/Schedules/DestroyScheduleAction.php) | `93ce4aa71b8d19ddb34149a334d13690ce7a5a65` |
| [apps/gateway/app/Actions/Instances/StartInstanceDestroyAction.php](../../../apps/gateway/app/Actions/Instances/StartInstanceDestroyAction.php) | `06f50c08f1730ab1178d5e0768e3bbc541315c84` |
| [apps/gateway/app/Infrastructure/Schedules/RemoteScheduleRuntimeManager.php](../../../apps/gateway/app/Infrastructure/Schedules/RemoteScheduleRuntimeManager.php) | `51c00813ae91762a818a2deb9dd22d6be85fce3e` |
| [swamp/workflows/workflow-operation-schedule-destroy.yaml](../../../swamp/workflows/workflow-operation-schedule-destroy.yaml) | `10aa0f33ceed8f2049177d2877bd7714212300cb` |
| [swamp/workflows/workflow-production-schedule-control.yaml](../../../swamp/workflows/workflow-production-schedule-control.yaml) | `e243351edc10b7042dc06366936db568bfc2477c` |
| [apps/gateway/app/Domain/Schedules/ScheduleFires.php](../../../apps/gateway/app/Domain/Schedules/ScheduleFires.php) | `7917b9f8e59a6eb33461c7d24172df5f68bfc627` |
| [apps/gateway/app/Infrastructure/Swamp/SwampScheduledResults.php](../../../apps/gateway/app/Infrastructure/Swamp/SwampScheduledResults.php) | `d105bcc62ddca342345895336c6c74e95aeb54da` |
| [swamp/proof/process/start.cases.yaml](../../../swamp/proof/process/start.cases.yaml) | `1682b3a51f9488b678cb6b429e2a7b026f2a6fb8` |
| [tools/swamp-proof-guest/process_control.py](../../../tools/swamp-proof-guest/process_control.py) | `34789eddaf0486e4b4a5ab567fa6352e3529cef4` |
| [swamp/proof/instance/clone.cases.yaml](../../../swamp/proof/instance/clone.cases.yaml) | `fc9a7e244db023926b713866ac92bea026b5c8e1` |
| [swamp/proof/instance/migrate.cases.yaml](../../../swamp/proof/instance/migrate.cases.yaml) | `8b63e17a51908dc53ec38679fb10c99b84b9f6f1` |
| [apps/gateway/tests/Feature/Domain/Schedules/NativeScheduleWorkflowTest.php](../../../apps/gateway/tests/Feature/Domain/Schedules/NativeScheduleWorkflowTest.php) | `f5d65588c9eca688b6b0d2bdbd7a986566b14541` |
| [apps/gateway/tests/Feature/Tasks/ScheduledResultsPollTest.php](../../../apps/gateway/tests/Feature/Tasks/ScheduledResultsPollTest.php) | `a0343c787e3f6f53b1173be3a29ee3fbedce1b24` |

Executor catalogue and host primitive sources use spike `50e40d378b93f172dcbde2e973e5898fa862db93`. The following blobs also match the isolated base.

| Spike path | Git blob |
| --- | --- |
| [apps/agent/crates/executor-core/src/action.rs](../../../apps/agent/crates/executor-core/src/action.rs) | `aec3d59b7150ed5d7ed63412c2cccde20aa4f755` |
| [apps/agent/crates/host/src/file.rs](../../../apps/agent/crates/host/src/file.rs) | `212c35012b3fc162c5984b1edbfb3762680144b7` |
| [apps/agent/crates/host/src/unit.rs](../../../apps/agent/crates/host/src/unit.rs) | `d5b904684158a6fb4dd4b8b0ec3079a1cb5826d7` |
