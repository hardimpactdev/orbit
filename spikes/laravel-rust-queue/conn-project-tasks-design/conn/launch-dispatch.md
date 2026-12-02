# conn.launch_dispatch

Draft for owner review on Beast 4225. [Numbered chart](launch-dispatch.mmd) · chart blob `4f5fe3e4537a304fc6ce137b857d658781778af0`.

## Scope and ownership

Provider acceptance is distinct from later turn work. PHP uses a private Swamp execution copy and can create recovery children that observe the exact pinned message. Candidate needs a scoped typed send and readback on the same incarnation plus durable encrypted payload custody. A mode without equivalent provider-side identity, bounds or cancellation semantics selects stock before dispatch commit. Preserve the post-commit cancel refusal and publish-only retry. This is a hold until the parent and sibling have a qualified transport plan.

## One ordinary PHP comparison

On already running disposable existing Instances use one ordinary Conn launch with known provider/model and a unique first-message identity. Assert one typed submit, one acceptance receipt and no duplicate provider message. Independently read the exact thread, project, incarnation and message identity, then verify private copy retirement. Happy path has zero recovery reads. Count recovery reads separately if the provider response is ambiguous.

Comparison proposed and unrun.

The private children are in OperationKinds::PrivateConnKinds. Keep public visibility on the launch snapshot and the controller’s profile checks. Match exact child ID, run/attempt and incarnation before applying the receipt. The coordinator uses its own stage-aware recovery sequence when the launch attempt fails or times out.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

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
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
