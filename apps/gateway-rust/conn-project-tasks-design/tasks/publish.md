# tasks.publish

Phase 1 scope reviewed. [Numbered chart](publish.mmd) · chart blob `80e185f2116ed75d9c6b2f83299fb76d2ccc825f`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

The stock workflow exports through its copy phase, imports the bundle on the worker, checks the base and content, then pushes and handles the PR. The landed signed git.export.scan runs as the admitted copy user and binds the scan to the object-set digest. #4478 retains the opened directory for every Git command and source read. It returns verdict and count. The signed publication plan still needs a guest bundle export or equivalent digest-bound artifact handoff, scoped push and PR adapters, provider reconciliation and credential cleanup. git.bundle.ensure is Node-local.

## Scope and ownership

Hold until signed export scan proves real-caller admission in an already admitted copy and the full eligible plan has typed export, restricted artifact transfer, base validation, push, PR update and credential retirement. This slice is one clean candidate with stable base, no environment/schema/secret waiver case, no changed workflow, and one existing open matching PR with no text update. Retain the exact read/guard conditions so a dynamic invalidation cannot switch owner after the export or push. Bind the check and remote writes under the same Operation, preserve cleanup on failure and reconcile late PR/check results with the exact admitted head. The existing Swamp read client and native proof runner remain distinct from this runtime.

## One ordinary PHP comparison

Use equivalent isolated admitted copies with a known passed check, allowed work and a reusable draft PR. Expect one export scan, one bundle transfer, one branch push and a bounded PR read. Expect zero PR creates or edits for the selected fixture. Candidate concrete signed order total remains open until the pinned export/transfer and scratch plan is qualified. Independently compare exact pushed head, PR number/base and expected no text/state change, and verify copy HEAD, local status and scratch cleanup.

Comparison proposed and unrun.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `032c4f281476faca10a69642da90e2b7bafa3cf4` `docs/cli/task/publish.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `5fbd7253f39c5da7799fed6247d715995010e704` `apps/gateway/app/Actions/Tasks/StartTaskPublishAction.php`
- `f981045ab774a410c0612d1d980c387842df8c36` `apps/gateway/app/Actions/Tasks/RunTaskPublishWhenDoneAction.php`
- `c601085fad5103e20b07a28d91ab2b51978831fb` `apps/gateway/app/Domain/Tasks/TaskPublishIntent.php`
- `fdcdf16e7ce6d2efef39cafffe2729d32a05c621` `apps/gateway/app/Domain/Tasks/TaskPublishProjection.php`
- `be37df3974c94917e6199e9da0914ef1aceaa951` `apps/gateway/app/Domain/Tasks/TaskGitHubTokens.php`
- `ea4a31503217c54044271b0fec639e9a8aefe1b9` `swamp/workflows/workflow-operation-task-publish.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
