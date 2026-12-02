# tasks.provision

Draft for owner review on Beast 4225. [Numbered chart](provision.mmd) · chart blob `09b4c74767da7924f99cff034200ed6373ce8c3a`.

## Scope and ownership

Keep the PHP admission owner. The durable kind appears in definitions and the direct registry as request scope and legacy projection, with zero new provision rows. Successful task-copy creation crosses into the Instance family and its task-workspace settlement. The current child remains with its existing owner for start, receipt, cancellation and removal. A standalone Rust kind cannot replace this path. Admission must retain refusal and key transfer before any child's effects. No new primitive is needed for this retiring registry entry.

## One ordinary PHP comparison

Use one already recorded group whose Project refuses task-copy placement before source reads and submit the same ordinary POST to each owner selection. Compare the exact refusal at the HTTP boundary and read the Operation counts. Expect zero new tasks.provision, zero instance.create and zero runtime dispatches on both legs. This is a registration and refusal control. Successful creation and Instance cleanup are outside this chart scope.

Comparison proposed and unrun.

TaskStart owns key transfer and replay in instance.create, pre-reads before its transaction, and rechecks the group and seeded default under lock. The selected early refusal comparator uses a Project whose default shape fails InstancePlacement::taskCopy, so the zero runtime dispatch expectation does not rely on a later group refusal avoiding pre-reads.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `aba46d7eb000fe875240d3ef1cf1bbe3b39c6451` `docs/cli/task/start.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `dc5bcd198e5d84d491d46db60162e4a82a9f5b37` `apps/gateway/app/Http/Controllers/Api/TaskGroupsController.php`
- `c6b6c5811ee7a508950202bae46f9269d29385d5` `apps/gateway/app/Actions/Tasks/StartTaskProvisionAction.php`
- `4e869dc960026994c0615153611d51c7158fe270` `apps/gateway/app/Domain/Tasks/TaskProvisionIntent.php`
- `edee30832981dbc7fa222b0d0c1e9edb955693da` `apps/gateway/app/Domain/Tasks/TaskProvisionProjection.php`
- `593b825573e041ad512b96de5a03c83d58297600` `apps/gateway/app/Domain/Tasks/direct-operations.php`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
- `7f9942fc2f8066377a12e3759461f740ecb4efc0` `apps/gateway/app/Domain/Tasks/TaskStart.php`
- `ce73f1d4a1c496b80da2ba2fd940b5b9796b28e2` `apps/gateway/app/Domain/Instances/InstancePlacement.php`
