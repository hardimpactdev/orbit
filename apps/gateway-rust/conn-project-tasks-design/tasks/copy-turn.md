# tasks.copy_turn

Phase 1 scope reviewed. [Numbered chart](copy-turn.mmd) · chart blob `b1ce9a5e20dba4fa14b5a969b288a16258e7599d`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

Provider or base-model changes select a new thread. An effort-only change can reconfigure the same continuable thread and is projected only after the copy confirms it. Stock can also settle an earlier unresolved run before sending a new turn. #4488 wraps admission in the target Node capacity lock when a Node resolves. A signed guest-local T3 transport still needs typed thread and message submission, readback and stop for an exact run as the admitted agent.

## Scope and ownership

The native runtime writes a private intent, uses pinned SSH and guest-local T3 RPC as agent, captures a bounded result and removes temporary material. The provider can keep running after request timeout or after the turn Operation ends. Existing policy settles it on a later turn and blocks conflicting check/publish/proof work. Candidate needs typed T3 submit, observe, stop and pending-request handling with correlation and guest envelope protection. Select scope before any provider activity. Review checkout swaps, inherited turns, live questions, model fallback and dirty unproven restores stay on stock before a candidate submit. Preserve provider stop authorization and bind late results to the original role, subtask and thread. Candidate held pending that contract.

## One ordinary PHP comparison

Use equivalent already admitted disposable copies with one known idle implementer thread and one bounded controlled provider response. Send one ordinary continuation per leg. Expect exactly one message/send and one terminal outcome. Capture all run-status reads separately. Independently confirm the same admitted provider instance/model/effort, exact thread, one appended turn, no outstanding run and matching sanitized receipt. No new application child or independent proof runner invocation.

Comparison proposed and unrun.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `b219dce0266708bb3f6fa050be89a3ad8fe60381` `docs/cli/task/copy-turn.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `e1d1dc2cae327ddc26cd63cfadf06e3dde18ebcb` `apps/gateway/app/Actions/Tasks/StartTaskTurnAction.php`
- `4227cd6f5f55add97294fa16a294a9d7655f1c57` `apps/gateway/app/Domain/Tasks/TaskTurn.php`
- `df724e06f40f114854d06dc6ca3b870bdc30b5cb` `apps/gateway/app/Domain/Tasks/TaskTurnProjection.php`
- `215cc2bc32966fd56ac70421c91db242ca10e1b7` `apps/gateway/app/Domain/Tasks/TaskOperations.php`
- `e8450a2b0e299ba9861be79441d6ac024ed573a0` `swamp/workflows/workflow-operation-task-copy-turn.yaml`
- `83f4c16263ec90f0dfc333f1a02e328d982b66a8` `swamp/ansible/task-copy-turn.yml`
- `2af2959fcb88ba7d43e62bb301a8fff8fd07ba1e` `swamp/ansible/t3_copy_rpc.mjs`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
