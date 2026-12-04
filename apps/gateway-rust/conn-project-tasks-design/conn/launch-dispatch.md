# conn.launch_dispatch

Phase 1 chart approval applies to the scope below. [Numbered chart](launch-dispatch.mmd) · chart blob `cbc2edf639b893e8a4f46d169669957679319435`.


## Phase 1 review

First-message handoff for the frozen attempt, including exact-incarnation read-only reconciliation, refusal of late cancel, and retirement of the private copy before publication or recovery. Candidate activation requires typed send and readback with equivalent authority and provider semantics.

PHP checked at `origin/main` (`3c2770a9d8`) and migration base `f9f06d2cb1`. The latter includes Conn Server 0.7.0 (T3 server 0.1.10 contract) and the `orbit-nats` rename. ADR 0275 owns shared machine and realtime transport contracts. None of the reviewed host primitives implements this operation’s application protocol. The stock proof workflow covers the PHP contract in a disposable Pest fixture with synthetic external boundaries. The full ordinary comparison below remains planned.

## Scope and ownership

Provider acceptance is distinct from later turn work. PHP uses a private Swamp execution copy and can create recovery children that observe the exact pinned message. Candidate needs a scoped typed send and readback on the same incarnation plus durable encrypted payload custody. A mode without equivalent provider-side identity, bounds or cancellation semantics selects stock before dispatch commit. Preserve the post-commit cancel refusal and publish-only retry. This is a hold until the parent and sibling have a qualified transport plan.

## One ordinary PHP comparison

On already running disposable existing Instances use one ordinary Conn launch with known provider/model and a unique first-message identity. Assert one typed submit, one acceptance receipt and no duplicate provider message. Independently read the exact thread, project, incarnation and message identity, then verify private copy retirement. Happy path has zero recovery reads. Count recovery reads separately if the provider response is ambiguous.

Comparison proposed and unrun.

The private children are in OperationKinds::PrivateConnKinds. Keep public visibility on the launch snapshot and the controller’s profile checks. Match exact child ID, run/attempt and incarnation before applying the receipt. The coordinator uses its own stage-aware recovery sequence when the launch attempt fails or times out.

## Source pins

All blobs are from `f9f06d2cb1`.

- `32f906692d178f185ed30903e8d0b5376f7083e2` `docs/cli/conn/launch-dispatch.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `08f5b0ffa8566eeaeb6c9e0aca2748c8f258047a` `apps/gateway/extensions/conn/src/Domain/ConnLaunchState.php`
- `f47e711c8672cf4d0a2d9040cb60618391d5e548` `apps/gateway/extensions/conn/src/Domain/ConnLaunchNativeWork.php`
- `b4912543ce0928d16ac90f9bc2edcd21ebd6138b` `apps/gateway/extensions/conn/src/Domain/ConnLaunchNativeProjection.php`
- `da297adc24bef068e72166536c84d41bac32e137` `apps/gateway/extensions/conn/src/Domain/ConnLaunchSettlement.php`
- `fd9ed0b435613fbb78157f9275cb4074b92e990a` `swamp/workflows/workflow-operation-conn-launch.yaml`
- `58f3ca3e64fcb994154d2a1e9cc52f6cc9438771` `apps/gateway/extensions/conn/src/Domain/ConnLaunchDispatchSource.php`
- `a7a40c343834e40a6db6ee63b6350ad8630f1b42` `apps/gateway/extensions/conn/src/Actions/ControlConnLaunchAction.php`
- `565d1b7ebaf88319f15a7471d92786bdc0f105d5` `apps/gateway/extensions/conn/src/Actions/PublishConnLaunchAction.php`
- `0a5ce4c27c6af0d8018c6461e71b0323a0726452` `swamp/ansible/conn-launch.yml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `14a4ac349f790009bec251380a6aaeda19c71280` `docs/reference/executor.md`
- `2af2959fcb88ba7d43e62bb301a8fff8fd07ba1e` `swamp/ansible/t3_copy_rpc.mjs`
- `55001f149f7d35aab0ed6139debcf698ce3d9f82` `apps/gateway/tests/Fixtures/conn-server-release.json`
- `621e3a211a8d7b89e478402ad348d3ff6d9bd64c` `docs/decisions/0275-share-nats-types-and-events-in-orbit-nats.md`
