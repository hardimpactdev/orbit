# conn.gateway_sessions_revoke

Draft for owner review on Beast 4225. [Numbered chart](gateway-sessions-revoke.mmd) · chart blob `892105d745d4a9e4c0aae01bb29642262b0f8ed7`.

## Selected scope

A single already registered host T3 environment with a pending cleanup revision and no in-flight hold or pairing. The public route is peer/Conn/Node-access gated and binds the caller. Registration can admit a cleanup and keep registration successful when its follow-up fails. Instance settle/wake and the owed-work tick are additional admissions for container environments. Preserve stock for those container admissions as a closed graph until explicitly selected. Targeted cleanup must not consume a pairing link.

Retain Laravel authorization and its terminal revision hook. Use one durable candidate worker and a scoped credential lease bound to the environment revision and trusted endpoint, with CA verification and the stock connection identity and endpoint validation. Missing direct T3 access, an ambiguous credential revision or unsupported transport selects stock before admission and its execution-copy write. Needed types are T3 session subscription/list reply, revoke-by-ID request and classified reply. No signed Node action is needed. The candidate must prove a T3 endpoint with the same approved trust and reachability as the current workflow's transport. Keep the environment fence across unproven network outcomes and suppress later effects after cancellation.

## One ordinary PHP comparison

Arrange equivalent disposable registered host T3 environments with exactly one old `Orbit Gateway` client, the current admin session and one control client with another label. Call the pinned ordinary PHP cleanup route once per leg. Require 202, then compare terminal `backend=revoked`, `revoked_sessions=1` and the exact completed revision. Expect one logical authenticated T3 list and one revoke, zero link requests, zero executor orders, and zero candidate Swamp submissions. Count session subscription transport setup separately from the list reply. Stock has one top-level run and one pairing-revoke workflow invocation. An independent authorized read must find exactly the original two protected sessions, confirm the old session is absent and verify the current credential still works. A replay observation after completion yields 204 without a second Operation. Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `f4e8b30dfe19210cd6a41167030936a12f50af30` `docs/cli/conn/gateway-sessions-revoke.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `7429330fcc23f9274b88c203fd8bb286d2e3393d` `apps/gateway/extensions/conn/src/Actions/AdmitConnCleanupAction.php`
- `8caca67ba13d027848ffdd6207c14e27cff87040` `apps/gateway/extensions/conn/src/Actions/RegisterConnEnvironmentAction.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `d8e1c57219438a23482b75f1821782546ad824dd` `apps/gateway/extensions/conn/src/Domain/ConnCleanupProjection.php`
- `02500ef6fc01519047af2e635e32d397963bf0ea` `apps/gateway/extensions/conn/src/Domain/ConnOperationCompletion.php`
- `5418688f45f02ff384b55db80301d7f507b6a23a` `apps/gateway/extensions/conn/src/Domain/ConnOwedWork.php`
- `66e22ede427be18defcb6ecf568aa73a2cf52b63` `swamp/workflows/workflow-operation-conn-direct.yaml`
- `23da9ffe037cc991cd5b08a60362e92337bac07b` `swamp/workflows/workflow-operation-conn-pairing-revoke.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
