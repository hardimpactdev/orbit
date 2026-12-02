# tasks.check

Phase 1 scope reviewed. [Numbered chart](check.mmd) · chart blob `d53670a6551f77120b9083588349e9c0968576cb`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

Keep the stock Swamp check and scheduled-result owner. The landed systemd unit controls cover lifecycle of an existing unit. The selected candidate still needs a bounded declared guest check launch, observation and stop contract tied to the exact invocation and output receipt, plus qualification of the signed Git snapshot. Keep check outcome and cancellation fences at the Gateway.

## Scope and ownership

The configured Task check is product runtime, even when it happens to execute a Project test. A first scope uses a fixed local baseline with no custom setup, hosted CI, handoff base merge, gated deliverables or proof-runner invocation. Hold until the guest can start or observe a declared, bounded check with a scoped user, loss recovery, stop semantics and an exact output receipt. The Gateway owns the Task decision and result projection. The guest executes the fixed check and Git primitives. Admission must bind the entire process and snapshot plan before creating a candidate check row. Handoff and hosted CI stay stock; any future port of those needs both the base merge and the scheduled poll owner, branches/credentials, stale callback checks and cancellation. The current native operation transport and delayed scheduled-result reader remain necessary for stock in-flight rows.

## One ordinary PHP comparison

Use one already admitted disposable group and ready copy per leg at a known clean baseline, with one declared passing local command and no provider config. Submit once through the ordinary route. Require one check execution and one check receipt, compare the pinned Git head/tree and pass outcome with an independent clean-copy read. Candidate target count is one signed process crossing and one signed snapshot read, pending qualification of the snapshot contract. Expect zero Child Operations, hosted pushes or scheduled CI callbacks. Record subordinate Git reads by transport.

Comparison proposed and unrun.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `9a970e24b0f624053e50bb96174b6727158f1ae6` `docs/cli/task/check.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `4b686556db55f1e26180a9e91cd2e3d0c9808c3c` `apps/gateway/app/Http/Controllers/Api/TaskGroupsController.php`
- `e38ef81dd53e51c7d5970ef2636bc77019f16508` `apps/gateway/app/Actions/Tasks/StartTaskCheckAction.php`
- `df05c3ccd2a71b0931b92eaf4842a9e18c247823` `apps/gateway/app/Actions/Tasks/CancelTaskCheckAction.php`
- `10f26fbae7be03c862701a46ab0fe41743feeebf` `apps/gateway/app/Domain/Tasks/TaskCheckIntent.php`
- `b2cabdff8b361a64037455ee7b23f56f82ff2aff` `apps/gateway/app/Domain/Tasks/TaskCheckProjection.php`
- `593b825573e041ad512b96de5a03c83d58297600` `apps/gateway/app/Domain/Tasks/direct-operations.php`
- `27bca37e0225842d56f6aec7cbeed981143f3930` `swamp/workflows/workflow-operation-task-check.yaml`
- `3214fd222f3fa68050272d79904ddf006a04e032` `swamp/workflows/workflow-task-check-ci.yaml`
- `4a4c61877501d6cf5a1fefe07e83fd1854ed9da9` `swamp/workflows/workflow-task-instance-check.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
