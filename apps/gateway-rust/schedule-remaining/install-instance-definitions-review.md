# Install Instance Schedule definitions review

[Optimized chart](install-instance-definitions.mmd). Draft for parent audit. Beast `gateway-rust-spike` Instance `4225`, isolated `t3/1523b393` at clean base `21852095ee922bb6063ebaa185268e9da5391f8a`. Stock PHP and docs are pinned at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Paths and blobs below refer to that stock revision unless marked otherwise.

## Existing and ownership

[Existing raw chart](../../../docs/cli/schedule/install-instance-definitions.mmd) is `docs/cli/schedule/install-instance-definitions.mmd`, blob `621669dc288678f87360e25fc75abd7096431cdd`, last chart commit `5f838b6d1a9ce386be6bfec227f54a813b6a3227`. The raw chart is preserved. The loaded declaration gives `ScheduleInstanceOperation::execute` an internal start and its own terminal selector. There is no public CLI/MCP entry and no ordinary caller of this execute method found at the pin. The ordinary clone path calls `capture` and `input` using a parent view. Clone issues its own children and projects them from its own terminal. It never submits this registered root.

## Pre-effect eligibility and blocked contracts

Choose ownership before capture mutates the Instance or member rows, before any vault sync, and before dispatch. Gate the entire admitted member set under the Instance lock with the same placement and definition validation. A proposed member path needs a parent owner that binds all children and completes once from matching results. If the current parent or any member needs Swamp, keep the parent on its stock owner before effects. A bound Rust parent may not escape to the registered wrapper, the clone child workflow, native vault or history during retry, cancellation, timeout or projection.

- **Capture.** AppProd capture runs once per Instance and selects production definitions, reusing the shared Process and Schedule capture marker. It creates Instance-owned Schedule records with source IDs and copies the private command and timeout. It refuses target/name collisions. Every new Schedule is desired disabled. Cron copies start active with no workflow ID. Systemd calendar copies start provisioning. The installer selects definition rows outside active and removing, locks them ordered by UUID, rejects a 4,097th member, checks each member's target Node and drops the command reference from its admitted input. Each member is later rechecked for owner, host and live placement.
- **Registered wrapper.** The loaded `operation-schedule-install-instance-definitions` queues one root and expands fixed `operation-schedule-create` children with concurrency one and shared parent Operation ID. Children get empty execution secrets and have no independent Gateway Operations. Host members render public units and converge the disabled timer without command bytes. Requires the host unit/reload/check contract and exact parent-to-member result mapping. Empty membership has no machine work but the current path still starts and settles a root. It needs an explicit record-only equivalence and entry owner before selection. [Create review](create-review.md)
- **Live-release mismatch.** Materializing a live AppProd member goes through `ScheduleControlProjection::input` and can stage `schedule-control-operation-<parent id>` even though the wrappers keep only its intent. Several such members would share that key. The fixed host child receives empty secrets and expects the host `schedule` shape rather than the live `target` and `action` shape. Neither wrapper nor clone dispatches the alternate production workflow for these members. Keep that branch open at materialization, including per-member identity, copy lifetime, target and actual native outcome. Do not treat this as functioning live installation with zero vault traffic.
- **Ordinary clone.** `StartInstanceCloneAction` records `schedule_members`. `InstanceCloneProjection` builds runtime inputs with parent-owned SSH and other vault material, including Git and rendered environment and optional Process/Route material. The clone root starts `instance-clone-runtime`, which expands the fixed kept host create children without the wrapper's explicit concurrency limit. Clone's terminal result projects member outcomes via the same Schedule completion rules. No wrapper selector or Schedule worker owns that route. Deleting the wrapper registration or changing its child alone cannot make clone Swamp-free.
- **Completion.** Wrapper uses `instance / Check the members`. Shared native settlement is keyed to the exact root, with startup deferral only before submission, uncertain-start history recovery, budget/cancel settlement and no child resubmission as a proxy for lost history. The first projected native terminal result applies to every captured member. Generic start refusal or expiry can end the wrapper Operation without projecting its member rows. On success surviving member records become active and keep their stored desired state. Failure or interruption can leave files from earlier members and marks captured create rows failed. Cancelled and already-removing rows keep the existing completion guard. Clone applies the clone terminal outcome instead. [Run review](run-review.md)

## Runtime Swamp audit

The stock internal wrapper uses a Swamp root, one child per retained member, the host installation work and root completion recovery. Clone nests the same children under an additional runtime workflow and uses its own Swamp starts, copies, events and history. AppProd member input materialization can write the control vault before child validation. A disabled native copy is a Gateway record without its workflow or key until enable publishes it. A disabled retained host member does not fire during installation. A later enable can activate its Gateway-calling service, which reaches the current Swamp-backed public run. A guest production release can instead render retained records as local units with a private command script and local fires. These later effects have independent owners. **No installer branch is selected.** The wrapper cannot certify the clone or enable path. [Enable/disable review](../schedule-review.md) · [Run review](run-review.md)

## One planned native PHP comparison

**`install-one-retained-instance-definition`.** In a disposable proof environment use a real eligible AppProd host checkout fixture with the account observed and no live-release alternate. Create one production systemd-calendar definition through the Project API. Call the exact internal `ScheduleInstanceOperation::execute` with the fixture Instance and allow its normal queue and Swamp worker to process it. Call the equivalent candidate entry only after the open contracts and proof harness are supplied. Verify a single parent Operation, one linked disabled copied Schedule, active row after terminal `ready=true`, both files at their canonical paths and ownership/mode, stopped disabled timer, absent obsolete paths, no command bytes in public units, no Schedule command vault copy and no automatic run. This case uses the wrapper, with no fabricated public route or substitution of the separate clone entry. The current native runner lacks an ordinary wrapper invocation and eligible fixture contract. PHP source counts are one root start, one child, 11 expanded Node-facing tasks, and **zero signed orders and zero signed receipts**. The host member has no vault copy. The chart groups the machine work. The candidate signed counts are open. Existing clone and mutation cases stay in their pinned sources. This case is unrun.

## Validation

Scratch `bin/check-flows` and `bin/docs-flows` passed. The pinned Orbit renderer opened 8 Existing and 11 Optimized rows, checked their annotations and handled keyboard navigation. The row counts describe the visual grouping.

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
| [apps/gateway/app/Domain/Instances/Deployment/ProductionContainerRelease.php](../../../apps/gateway/app/Domain/Instances/Deployment/ProductionContainerRelease.php) | `3af4c5e6c6894f77122b1ed84cafca2d65d83239` |
| [apps/gateway/app/Domain/Instances/Deployment/ProductionContainerUnits.php](../../../apps/gateway/app/Domain/Instances/Deployment/ProductionContainerUnits.php) | `e0195594ac5b4735c34d1d8d3a172a05e19b19d7` |
| [swamp/ansible/files/instance-control-schedule.py](../../../swamp/ansible/files/instance-control-schedule.py) | `ce2224626ff36cae3da436308538313adf50c3db` |
| [apps/gateway/app/Domain/Schedules/ScheduleInstanceOperation.php](../../../apps/gateway/app/Domain/Schedules/ScheduleInstanceOperation.php) | `988c53fc66da8283e92828628e5c1c2550b7618c` |
| [apps/gateway/app/Actions/Instances/InstantiateProjectRuntimeDefinitionsAction.php](../../../apps/gateway/app/Actions/Instances/InstantiateProjectRuntimeDefinitionsAction.php) | `8a791566afaf861c57e0f2c57ac7d9981a269b0f` |
| [apps/gateway/app/Actions/Instances/StartInstanceCloneAction.php](../../../apps/gateway/app/Actions/Instances/StartInstanceCloneAction.php) | `d9c745db6e834a0cd63379c546212096f4ce4442` |
| [apps/gateway/app/Domain/Instances/InstanceCloneProjection.php](../../../apps/gateway/app/Domain/Instances/InstanceCloneProjection.php) | `8545dabf7ac727b911a5a9a731d6d3180ca3ef6f` |
| [swamp/workflows/workflow-operation-schedule-install-instance-definitions.yaml](../../../swamp/workflows/workflow-operation-schedule-install-instance-definitions.yaml) | `8835d8c2aa6cb4f442d3bd745c00800ab3d6e099` |
| [swamp/workflows/workflow-operation-instance-clone.yaml](../../../swamp/workflows/workflow-operation-instance-clone.yaml) | `20bbe4c9b916de79e9b8b818cc63cb6230416448` |
| [swamp/workflows/workflow-instance-clone-runtime.yaml](../../../swamp/workflows/workflow-instance-clone-runtime.yaml) | `3ce4465c897276fb72cf44d9abb6fc4117d29ec9` |
| [swamp/workflows/workflow-operation-schedule-create.yaml](../../../swamp/workflows/workflow-operation-schedule-create.yaml) | `ebef157f8f00c8f9587410bdfc10d0c1d23ff4ac` |
| [swamp/workflows/workflow-production-schedule-control.yaml](../../../swamp/workflows/workflow-production-schedule-control.yaml) | `e243351edc10b7042dc06366936db568bfc2477c` |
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
