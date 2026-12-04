# tasks.provision

Phase 1 scope reviewed. [Numbered chart](provision.mmd) · chart blob `3b7b5f03b7762190ad0565ed5ea5c2825f062556`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

The pinned origin/main baseline transfers the key into instance.create before source reads and rechecks eligibility under its admission transaction. The later #4488 tree adds early lifecycle and Node-capacity checks, keyed drive-claim validation and a locked capacity recheck. Its placement refusal can release a previously claimed workspace-free group. The selected stock case uses an unclaimed group and covers only the early placement refusal.

## Scope and ownership

Keep the PHP admission owner. The durable kind appears in definitions and the direct registry as request scope and legacy projection, with zero new provision rows. Successful task-copy creation crosses into the Instance family and its task-workspace settlement. The current child remains with its existing owner for start, receipt, cancellation and removal. A standalone Rust kind cannot replace this path. Admission must retain refusal and key transfer before any child's effects. No new primitive is needed for this retiring registry entry.

## One ordinary PHP comparison

Use one already recorded group whose Project refuses task-copy placement before source reads and submit the same ordinary POST to each owner selection. Compare the exact refusal at the HTTP boundary and read the Operation counts. Expect zero new tasks.provision, zero instance.create and zero runtime dispatches on both legs. This is a registration and refusal control. Successful creation and Instance cleanup are outside this chart scope.

Comparison proposed and unrun.

TaskStart owns key transfer and replay in instance.create, pre-reads before its transaction, and rechecks the group and seeded default under lock. The selected early refusal comparator uses a Project whose default shape fails InstancePlacement::taskCopy, so the zero runtime dispatch expectation does not rely on a later group refusal avoiding pre-reads.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `aba46d7eb000fe875240d3ef1cf1bbe3b39c6451` `docs/cli/task/start.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `4b686556db55f1e26180a9e91cd2e3d0c9808c3c` `apps/gateway/app/Http/Controllers/Api/TaskGroupsController.php`
- `c6b6c5811ee7a508950202bae46f9269d29385d5` `apps/gateway/app/Actions/Tasks/StartTaskProvisionAction.php`
- `4e869dc960026994c0615153611d51c7158fe270` `apps/gateway/app/Domain/Tasks/TaskProvisionIntent.php`
- `edee30832981dbc7fa222b0d0c1e9edb955693da` `apps/gateway/app/Domain/Tasks/TaskProvisionProjection.php`
- `593b825573e041ad512b96de5a03c83d58297600` `apps/gateway/app/Domain/Tasks/direct-operations.php`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
- `ab10f5ab0aa2e6522b777ce2e73a5f3daffdc7df` `apps/gateway/app/Domain/Tasks/TaskStart.php`
- `ce73f1d4a1c496b80da2ba2fd940b5b9796b28e2` `apps/gateway/app/Domain/Instances/InstancePlacement.php`
