# conn.launch

Phase 1 chart approval applies to the scope below. [Numbered chart](launch.mmd) · chart blob `7982699965245c14be6ac5884be6149fd583abfb`.


## Phase 1 review

Existing active Instance with application completion already resolved. Preserve current profile/target authorization on admission, replay and controls, parent/child version pins, and the publication-only retry. Keep create, wake, application retries and cleanup on PHP.

PHP checked at `origin/main` (`3c2770a9d8`) and migration base `f9f06d2cb1`. The latter includes Conn Server 0.7.0 (T3 server 0.1.10 contract) and the `orbit-nats` rename. ADR 0275 owns shared machine and realtime transport contracts. None of the reviewed host primitives implements this operation’s application protocol. The stock proof workflow covers the PHP contract in a disposable Pest fixture with synthetic external boundaries. The full ordinary comparison below remains planned.

## Scope and ownership

This special coordinator is registered outside DirectOperation. Keep its sweeper and completion wakeups with the bound parent owner. The first proposed scope is an existing active target whose exact application completion is already resolved. New clone, sleep/wake, pending app completion, app retry and destructive cleanup stay on PHP until their owners qualify. Bind every inspect/dispatch child with the parent under the exact stage and owner before effects. Stock create, wake, later completion and destroy/sleep each retain their own lifecycle. A timeout is a blocked or unresolved stage until its owner settles. Cleanup must prove the current owned target is still safe after checking activity and other consumers.

## One ordinary PHP comparison

Use one ordinary public launch on equivalent already-running existing targets with recorded completed application. Verify one parent, one inspect, one accepted dispatch, one profile thread publication, and zero create, wake, complete or delete children in the selected fixture. Independently read the exact provider thread/member and check its first-message identity. Candidate has zero runtime Swamp submissions only after both child designs qualify. Record delayed application observation separately.

Comparison proposed and unrun.

## Source pins

All blobs are from `f9f06d2cb1`.

- `1c9d70a612cd7d10a35863d8d316822206a6c7e5` `docs/cli/conn/launch.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `08f5b0ffa8566eeaeb6c9e0aca2748c8f258047a` `apps/gateway/extensions/conn/src/Domain/ConnLaunchState.php`
- `f47e711c8672cf4d0a2d9040cb60618391d5e548` `apps/gateway/extensions/conn/src/Domain/ConnLaunchNativeWork.php`
- `b4912543ce0928d16ac90f9bc2edcd21ebd6138b` `apps/gateway/extensions/conn/src/Domain/ConnLaunchNativeProjection.php`
- `da297adc24bef068e72166536c84d41bac32e137` `apps/gateway/extensions/conn/src/Domain/ConnLaunchSettlement.php`
- `fd9ed0b435613fbb78157f9275cb4074b92e990a` `swamp/workflows/workflow-operation-conn-launch.yaml`
- `cc6670443c5f2cb347844db331744ba9900a246b` `apps/gateway/extensions/conn/src/Http/Controllers/ConnLaunchesController.php`
- `b7d6d7ccd4ba5cceb8af306174ca2a8095ae47f1` `apps/gateway/extensions/conn/src/Actions/AdmitConnLaunchAction.php`
- `a7a40c343834e40a6db6ee63b6350ad8630f1b42` `apps/gateway/extensions/conn/src/Actions/ControlConnLaunchAction.php`
- `565d1b7ebaf88319f15a7471d92786bdc0f105d5` `apps/gateway/extensions/conn/src/Actions/PublishConnLaunchAction.php`
- `15ece99fdf3a935e34f170635f4105c2a76c8a40` `apps/gateway/extensions/conn/src/Domain/ConnLaunchInstances.php`
- `5e594d0725e0aab5c4587dc327ba0bd8f727c553` `apps/gateway/extensions/conn/src/Domain/ConnLaunchChild.php`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `14a4ac349f790009bec251380a6aaeda19c71280` `docs/reference/executor.md`
- `2af2959fcb88ba7d43e62bb301a8fff8fd07ba1e` `swamp/ansible/t3_copy_rpc.mjs`
- `55001f149f7d35aab0ed6139debcf698ce3d9f82` `apps/gateway/tests/Fixtures/conn-server-release.json`
- `621e3a211a8d7b89e478402ad348d3ff6d9bd64c` `docs/decisions/0275-share-nats-types-and-events-in-orbit-nats.md`
