# Schedule create review

[Optimized chart](create.mmd). Draft for parent audit. Beast `gateway-rust-spike` Instance `4225`, isolated `t3/1523b393` at clean base `21852095ee922bb6063ebaa185268e9da5391f8a`. Stock PHP and docs are pinned at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Paths and blobs below refer to that stock revision unless marked otherwise.

## Existing and scope

[Existing raw chart](../../../docs/cli/schedule/create.mmd) is `docs/cli/schedule/create.mmd`, blob `4fefb29485150f1783942b7181650e6d8fb0afc3`, last chart commit `5fbd824612c4c50bc1393e20223cbec4a362e22e`. The raw chart is preserved. Its command also describes Project definition creation, which uses the Project definition API and creates no Schedule Operation.

Node and Instance creates use the public POST and its ordinary CLI and MCP adapters. Keep peer authentication, owning-Node access, validation, keyed replay, and HTTP 202. Defaults are 3,600 seconds and enabled. A Schedule reserves an identity under its owner lock and keeps desire and trigger on matched repeats. A different immutable specification, moved placement, removing row or held UUID fence refuses. Public admission sets every fresh row to `trigger=swamp` and refuses a development container placement even before looking for a retained row. The registered host installer can also be reached by an internal definition view. The calendar classifier is used for definition copies. Treating fresh public systemd-looking calendars as retained timers would change behavior.

## Pre-effect eligibility and blocked contracts

Determine the stored trigger or fresh default under the same owner lock and resolve the complete placement before saving a reservation, writing a vault, opening a workflow or allocating an executor order. Leave unsupported scopes on the ordinary PHP owner before that boundary. Selection needs a durable owner on admission and terminal work. After a Rust bind, use the matching receipt, terminal projection and recovery owner through failure, deadline and cancellation. The PHP `StartOperationAction::execute` start enqueue, `DirectOperation::workflowInputs` and Swamp completion helpers belong to the stock owner.

- **Native publication.** PHP reserves `provisioning`, captures the target context and command hash and secret reference, synchronizes `schedule-command-<uuid>` through a digest-stamped `vault.put` on a miss, issues `workflow.create` when the ID is absent, edits authoritative contents by ID, saves that ID, then sets or removes the effective cron override. The workflow has owner tags, fixed target and pinned transport, `autoContinue: false`, a 300-second queue timeout, and one `task-command-run` child with the private vault reference and root fire ID. Requires equivalent private material, stable workflow ID and edit, effective trigger and durable recovery before selection. The stock command source stays on the Schedule row, with the public Operation holding only reference and hash.
- **Native result and repeat.** The trigger confirmation precedes a transaction that records `succeeded` with `ready=true`, activates the row and emits created or updated. A publication error records `failed` at `publish`, returns the existing 422 calendar refusal or 503 control/copy error, and has no create Operation. Earlier confirmed effects stay, including a workflow ID saved before a trigger error. A lost reply can follow an applied change. A matched request without replay keeps the UUID, re-edits and reapplies desire. With `--no-start` the fresh Schedule still has a private copy and workflow. Serve removes any override by name.
- **Retained host timer.** The loaded workflow writes the two root-owned 0644 public unit files, reloads the system manager, converges the timer, removes obsolete `.sh` and `.complete`, and checks all four paths and the timer. `SshScheduleRuntimeAccountResolver` reads online Node account facts, despite its name. The host service authenticates to the Gateway with the Node connection and sends the invocation ID as the key. It carries context and digest, not command bytes. Where internal placement input names a development container, the host installer still writes host units and uses `/` as service cwd. This does not bypass the public create guard. Existing `file.ensure` handles one resource and strict host `systemd.unit.ensure` handles an already loaded unit. The pinned host action lacks manager reload for a newly installed unit pair. Exact ordered file/timer verification and public failure mapping are open. Enabled scope also depends on the later `schedule.run` owner. [Run review](run-review.md)
- **Live AppProd timer.** At worker start, require the same admitted production placement. `ScheduleControlProjection` renders only this UUID's service and timer plus a command script and syncs `schedule-control-operation-<id>`. The alternate workflow validates the owner and passes `vault.get` on stdin over pinned SSH. The release helper verifies and locks the live release, writes a protected orbit-owned 0400 script and guest units, reloads, converges the timer and atomically publishes the host release record. The guest timer fires locally with `Persistent=false` and `DeferReactivation=true`. These guest effects, private delivery and the locked host record need an exact contract.
- **Asynchronous stock completion.** The host selector is `schedule / Check the installation`. AppProd selects `schedule / Apply the live Schedule`. PHP queues after commit and applies the first terminal outcome through `ScheduleOperationCompletion`. Success activates the same UUID. Projected native failed or interrupted work can keep partial files and a failed row. A pre-start refusal or expiry can terminate the Operation without applying Schedule completion. The Schedule need not leave provisioning in that case. Cancelled or already-removing rows keep the stock projection guard. Safe pre-submit deferral and uncertain-start recovery belong to the shared native queue, as do event, history, cancel and timeout routing. [Run review](run-review.md)

## Runtime Swamp audit

Command confidentiality here concerns execution transport, Operation input and history. The stock Schedule read and the private record event serialize ScheduleData, which includes the command by default. Keep the existing access contract.
A fresh native create synchronously uses the vault and workflow control APIs even when disabled. After create, enabled native cron starts a separate root, whose child consumes `vault.get` and executes through pinned SSH. The Gateway lists finished runs, reads exact root and child history and projects the separate fire Operation. A later Instance transfer or release change can pause or republish the native workflow. These dependencies remain in PHP before selection. Retained host install has a Swamp root with a public render and cfgmgmt steps, followed by native terminal recovery. An enabled host timer adds the public run route and its current Swamp execution. Live AppProd adds private plan sync and its vault read. **No create branch is selected.** A scheduler replacement or a generic command or admin action supplies no contract for these branches.

## One planned native PHP comparison

**`create-enabled-native-node-schedule`.** From the same authorized public CLI or POST on matched disposable Linux Node fixtures, create a fresh Node-owned Schedule with an enabled UTC cron and a harmless command producing a journal marker separate from a private test sentinel. Assert terminal HTTP 202 with one succeeded Operation, `ready=true`, an active enabled Schedule, one effective trigger and one named workflow with only a command reference. Check that the workflow and public Operation omit command bytes. Observe the first due fire, its root and child, one journal marker and the separate `schedule.run` fire projection as end-to-end effects. Compare against pinned PHP only after the open contracts are supplied. Runner support for correlated trigger, delayed event and private-value assertions is uncovered. Source counts for the fresh PHP create are one public POST, four Swamp requests on an uncached fresh key (put, create, edit, set), zero create workflows, **zero signed orders and zero signed receipts**. Count the first fire's one root, one child, one worker `vault.get`, one SSH step and history reads separately. A retained host install has one root and 11 expanded Node-facing workflow tasks on clean success. Host and AppProd stock create likewise have zero signed orders and receipts. These are source counts, not measured latencies. The chart groups multiple requests into a single publication row. Candidate signed counts are open. Existing native and retained-timer cases stay in their pinned sources. This case is unrun.

## Validation

Scratch `bin/check-flows` and `bin/docs-flows` passed. The pinned Orbit renderer opened 26 Existing and 14 Optimized rows, checked their annotations and handled keyboard navigation. The row counts describe the visual grouping.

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
| [docs/cli/schedule/create.mdx](../../../docs/cli/schedule/create.mdx) | `15d87c462a0b06a1cb64ef02ad4f6b5a1070105e` |
| [apps/gateway/app/Actions/Schedules/CreateScheduleAction.php](../../../apps/gateway/app/Actions/Schedules/CreateScheduleAction.php) | `6b4123c704c480d8c6fc3abeeb11d6261df9a747` |
| [apps/gateway/app/Domain/Schedules/ScheduleSpecificationValidator.php](../../../apps/gateway/app/Domain/Schedules/ScheduleSpecificationValidator.php) | `9b41b013c756e98f20ccd4ec208d6dfdad097620` |
| [apps/gateway/app/Domain/Schedules/ScheduleTrigger.php](../../../apps/gateway/app/Domain/Schedules/ScheduleTrigger.php) | `4a26206e6dd25bc50766a9e840dfb755bf97ccc7` |
| [apps/gateway/app/Infrastructure/Schedules/SshScheduleRuntimeAccountResolver.php](../../../apps/gateway/app/Infrastructure/Schedules/SshScheduleRuntimeAccountResolver.php) | `98b44eabc42e3f831255fac2a4acffb82138603c` |
| [swamp/workflows/workflow-operation-schedule-create.yaml](../../../swamp/workflows/workflow-operation-schedule-create.yaml) | `ebef157f8f00c8f9587410bdfc10d0c1d23ff4ac` |
| [swamp/workflows/workflow-production-schedule-control.yaml](../../../swamp/workflows/workflow-production-schedule-control.yaml) | `e243351edc10b7042dc06366936db568bfc2477c` |
| [swamp/workflows/workflow-task-command-run.yaml](../../../swamp/workflows/workflow-task-command-run.yaml) | `88552bdd8a978b5631468768a77fd0eaccc3904c` |
| [swamp/extensions/behaviors/operations/schedule-run/assets.ts](../../../swamp/extensions/behaviors/operations/schedule-run/assets.ts) | `b3cef79ac9c2151fc6917fd384879c8cfa022738` |
| [swamp/extensions/behaviors/operations/processes-schedules/unit-templates.json](../../../swamp/extensions/behaviors/operations/processes-schedules/unit-templates.json) | `7b4492799834ba3ecc35cc04855f4ac21bc6b3d7` |
| [apps/gateway/app/Domain/Instances/NativeInstanceTransferProjection.php](../../../apps/gateway/app/Domain/Instances/NativeInstanceTransferProjection.php) | `944c9e9cc111c4d5874aef0241dc3e9a9dbb10f3` |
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
