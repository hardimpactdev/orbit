# tasks.copy_turn

Draft for owner review on Beast 4225. [Numbered chart](copy-turn.mmd) · chart blob `2bc4141ffd260f4472829159f5a13f73d2451d5c`.

## Scope and ownership

The native runtime writes a private intent, uses pinned SSH and guest-local T3 RPC as agent, captures a bounded result and removes temporary material. The provider can keep running after request timeout or after the turn Operation ends. Existing policy settles it on a later turn and blocks conflicting check/publish/proof work. Candidate needs typed T3 submit, observe, stop and pending-request handling with correlation and guest envelope protection. Select scope before any provider activity. Review checkout swaps, inherited turns, live questions, model fallback and dirty unproven restores stay on stock before a candidate submit. Preserve provider stop authorization and bind late results to the original role, subtask and thread. Candidate held pending that contract.

## One ordinary PHP comparison

Use equivalent already admitted disposable copies with one known idle implementer thread and one bounded controlled provider response. Send one ordinary continuation per leg. Expect exactly one message/send and one terminal outcome. Capture all run-status reads separately. Independently confirm the same admitted provider instance/model/effort, exact thread, one appended turn, no outstanding run and matching sanitized receipt. No new application child or independent proof runner invocation.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `f28babb55f919de60f6de3aed25eed5e4629b8c2` `docs/cli/task/copy-turn.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `e1d1dc2cae327ddc26cd63cfadf06e3dde18ebcb` `apps/gateway/app/Actions/Tasks/StartTaskTurnAction.php`
- `930abf9551ac160103fd3c6f4261c1077d67854e` `apps/gateway/app/Domain/Tasks/TaskTurn.php`
- `012cabd5118ed599c16cf8f360a8ec645c5340b2` `apps/gateway/app/Domain/Tasks/TaskTurnProjection.php`
- `215cc2bc32966fd56ac70421c91db242ca10e1b7` `apps/gateway/app/Domain/Tasks/TaskOperations.php`
- `e8450a2b0e299ba9861be79441d6ac024ed573a0` `swamp/workflows/workflow-operation-task-copy-turn.yaml`
- `9e788ccc26915a64ece5c7374d5a50be3620c1f2` `swamp/ansible/task-copy-turn.yml`
- `cb07a645ffc0f20f7d47dfa2175aef3726ddb9b9` `swamp/ansible/t3_copy_rpc.mjs`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
