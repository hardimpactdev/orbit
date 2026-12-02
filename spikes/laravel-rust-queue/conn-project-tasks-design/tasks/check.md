# tasks.check

Draft for owner review on Beast 4225. [Numbered chart](check.mmd) · chart blob `715e40916a9eb610126c49c35baeb0bbe4cb0d77`.

## Scope and ownership

The configured Task check is product runtime, even when it happens to execute a Project test. A first scope uses a fixed local baseline with no custom setup, hosted CI, handoff base merge, gated deliverables or proof-runner invocation. Hold until the guest can start or observe a declared, bounded check with a scoped user, loss recovery, stop semantics and an exact output receipt. The Gateway owns the Task decision and result projection. The guest executes the fixed check and Git primitives. Admission must bind the entire process and snapshot plan before creating a candidate check row. Handoff and hosted CI stay stock; any future port of those needs both the base merge and the scheduled poll owner, branches/credentials, stale callback checks and cancellation. The current native operation transport and delayed scheduled-result reader remain necessary for stock in-flight rows.

## One ordinary PHP comparison

Use one already admitted disposable group and ready copy per leg at a known clean baseline, with one declared passing local command and no provider config. Submit once through the ordinary route. Require one check execution and one check receipt, compare the pinned Git head/tree and pass outcome with an independent clean-copy read. Candidate target count is one signed process crossing and one signed snapshot read, pending qualification of the snapshot contract. Expect zero Child Operations, hosted pushes or scheduled CI callbacks. Record subordinate Git reads by transport.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `9a970e24b0f624053e50bb96174b6727158f1ae6` `docs/cli/task/check.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `dc5bcd198e5d84d491d46db60162e4a82a9f5b37` `apps/gateway/app/Http/Controllers/Api/TaskGroupsController.php`
- `e38ef81dd53e51c7d5970ef2636bc77019f16508` `apps/gateway/app/Actions/Tasks/StartTaskCheckAction.php`
- `df05c3ccd2a71b0931b92eaf4842a9e18c247823` `apps/gateway/app/Actions/Tasks/CancelTaskCheckAction.php`
- `10f26fbae7be03c862701a46ab0fe41743feeebf` `apps/gateway/app/Domain/Tasks/TaskCheckIntent.php`
- `b2cabdff8b361a64037455ee7b23f56f82ff2aff` `apps/gateway/app/Domain/Tasks/TaskCheckProjection.php`
- `593b825573e041ad512b96de5a03c83d58297600` `apps/gateway/app/Domain/Tasks/direct-operations.php`
- `27bca37e0225842d56f6aec7cbeed981143f3930` `swamp/workflows/workflow-operation-task-check.yaml`
- `3214fd222f3fa68050272d79904ddf006a04e032` `swamp/workflows/workflow-task-check-ci.yaml`
- `4a4c61877501d6cf5a1fefe07e83fd1854ed9da9` `swamp/workflows/workflow-task-instance-check.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
