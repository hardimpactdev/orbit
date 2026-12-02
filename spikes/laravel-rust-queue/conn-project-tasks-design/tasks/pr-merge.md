# tasks.pr_merge

Phase 1 scope reviewed. [Numbered chart](pr-merge.mmd) · chart blob `c3154abdba8d8d334d67bd3b4a116d91ff3be4da`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

Stock refuses a known Task-copy PR before GitHub reads and checks same-repository copy branch provenance after fetching the PR. It requires a non-draft exact head, a passed configured merge check and current or carried approval. The direct merge workflow uses a head-guarded squash and retires its grant. Uncertain write readback and the typed GitHub adapter are Gateway work.

## Scope and ownership

Select a same-repository, open, eligible PR with green required checks and a fixed head. The existing PHP authorization and read-only admission stay authoritative. Candidate owns the persisted provider step. Use typed GitHub squash/head conflict, PR state and installation token revoke interfaces in the Gateway. Public HTTP, generated MCP and internal callers, where applicable, share the admission. The stock private run-bound token endpoint and execution copy remain owned by PHP for already started runs. Select stock on a missing typed transport or unsupported repository/PR shape before ledger binding or credential creation. A timed-out PUT requires authoritative readback and cannot fall back.

## One ordinary PHP comparison

Use one authorized ordinary request on each of two equivalent disposable PRs. Verify the base before calling and independently assert exact closed/merged PR identity, head SHA and merge commit on the base afterwards. Expect one logical squash PUT and one short-lived write token grant/revoke per successful leg. Candidate adds one PR readback after PUT. Stock uses its native merge reply and cleanup, and the same independent readback is measured separately. Admission reads and request polls are reported separately because the check/approval read has polling and pagination branches. Zero Node orders.

Comparison proposed and unrun.

The selected PR must be a non-copy PR watched by the eligible group. RunTaskPullRequestGateAction can admit this kind from its scheduled review/merge progression. Route it using the same stable caller scope, gate key and checked head. Reconcile GitHub state before interpreting a lost response as a failed merge.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `d87f6b91daba5b5df567f603b20b6c9c31957f63` `docs/cli/task/pr-merge.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `9bff6bc7d1fe31e869f7a9d457b9e9b208d237f0` `apps/gateway/app/Http/Controllers/Api/TaskPullRequestController.php`
- `2f9d83c9110d979ed052acea77eaf2fe15b022a4` `apps/gateway/app/Actions/Tasks/StartTaskPullRequestStepAction.php`
- `dc2a85abbf2e088d12b8a24c11e7d4725c67da22` `apps/gateway/app/Domain/Tasks/TaskPullRequestEvidence.php`
- `a500f1b51a91702448346adbbdd8930b704c9412` `apps/gateway/app/Domain/Tasks/TaskPullRequestMergeProjection.php`
- `be37df3974c94917e6199e9da0914ef1aceaa951` `apps/gateway/app/Domain/Tasks/TaskGitHubTokens.php`
- `be7e64e604824a0a4c757f778494b7dd599f606d` `swamp/workflows/workflow-operation-task-pr-merge.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
- `f53c54a8ce829e7db5797acca7602909b6c09129` `apps/gateway/app/Actions/Tasks/RunTaskPullRequestGateAction.php`
- `a775732a404aef4e28f4dfe1b751e528f916c0cc` `apps/gateway/app/Domain/Tasks/TaskApprovalCarry.php`
