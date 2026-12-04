# project.pr_merge

Phase 1 chart approval applies to the scope below. [Numbered chart](pr-merge.mmd) · chart blob `c581119df458158aca6ff96e70f236350d992d0f`.


## Phase 1 review

Same-repository open non-draft PR, targeting the default branch, with a green configured check at the expected head. PHP keeps admission and the Project lock. Candidate activation requires bounded GitHub squash, authoritative readback and scoped token custody.

PHP checked at `origin/main` (`3c2770a9d8`) and migration base `f9f06d2cb1`. The latter includes Conn Server 0.7.0 and the `orbit-nats` rename. ADR 0275 owns shared machine and realtime transport contracts. None of the reviewed host primitives implements this operation’s application protocol. The stock proof workflow covers the PHP contract in a disposable Pest fixture with synthetic external boundaries. The full ordinary comparison below remains planned.

## Scope and ownership

Select a same-repository, open, eligible PR with green required checks and a fixed head. The existing PHP authorization and read-only admission stay authoritative. Candidate owns the persisted provider step. Use typed GitHub squash/head conflict, PR state and installation token revoke interfaces in the Gateway. Public HTTP, generated MCP and internal callers, where applicable, share the admission. The stock private run-bound token endpoint and execution copy remain owned by PHP for already started runs. Select stock on a missing typed transport or unsupported repository/PR shape before ledger binding or credential creation. A timed-out PUT requires authoritative readback and cannot fall back.

## One ordinary PHP comparison

Use one authorized ordinary request on each of two equivalent disposable PRs. Verify the base before calling and independently assert exact closed/merged PR identity, head SHA and merge commit on the base afterwards. Expect one logical squash PUT and one short-lived write token grant and one best-effort revoke attempt per successful leg. Candidate adds one PR readback after PUT. Stock uses its native merge reply and cleanup, and the same independent readback is measured separately. Admission reads and request polls are reported separately because check reads can paginate. Zero Node orders.

Comparison proposed and unrun.

## Source pins

All blobs are from `f9f06d2cb1`.

- `f609b85cfba95dbf9d0247db1a0d8e1d676f8a24` `docs/cli/project/pr-merge.mmd`
- `8247f19a5ae9385c0750a1689e305232a78bedc0` `apps/gateway/routes/api/project.php`
- `b0bca15459f3122ca96dfeed808ba567b1b206c0` `apps/gateway/app/Http/Controllers/Api/ProjectPullRequestController.php`
- `d4d0424fb9ba2013770c6c847c4dd6bde2aa0e58` `apps/gateway/app/Actions/Projects/StartProjectPullRequestMergeAction.php`
- `dc2a85abbf2e088d12b8a24c11e7d4725c67da22` `apps/gateway/app/Domain/Tasks/TaskPullRequestEvidence.php`
- `a500f1b51a91702448346adbbdd8930b704c9412` `apps/gateway/app/Domain/Tasks/TaskPullRequestMergeProjection.php`
- `be37df3974c94917e6199e9da0914ef1aceaa951` `apps/gateway/app/Domain/Tasks/TaskGitHubTokens.php`
- `be7e64e604824a0a4c757f778494b7dd599f606d` `swamp/workflows/workflow-operation-task-pr-merge.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `14a4ac349f790009bec251380a6aaeda19c71280` `docs/reference/executor.md`
