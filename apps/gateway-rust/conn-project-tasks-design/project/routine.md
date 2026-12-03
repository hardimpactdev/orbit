# project.routine

Phase 1 chart approval applies to the scope below. [Numbered chart](routine.mmd) · chart blob `50dac712e85ce4120759d2221f7a532300d42f6e`.


## Phase 1 review

Manual keyed routine with an already fulfilled weekly slot, using the captured groups and admission time. Preserve legacy schedule-key reuse and admit no provision child in this fixture.

PHP checked at `origin/main` (`3c2770a9d8`) and migration base `f9f06d2cb1`. The latter includes Conn Server 0.7.0 and the `orbit-nats` rename. ADR 0275 owns shared machine and realtime transport contracts. None of the reviewed host primitives implements this operation’s application protocol. The stock proof workflow covers the PHP contract in a disposable Pest fixture with synthetic external boundaries. The full ordinary comparison below remains planned.

## Scope and ownership

Select one already fulfilled weekly slot whose captured group and policy make it a deterministic no-op. Retain the checked-in selector and its dedupe semantics in a typed Gateway-local function with a bound projection. No host primitive is necessary. Selection from the scheduled tick must preserve source configuration, repository/check identity, ordering and recorded tick keys. Scheduled eligibility stays stock until a trigger owner is qualified. A route input that can admit a child stays stock before the Operation starts. The parent must not qualify on an early read and later admit on a different configuration. Cancel before projection, and recover the same durable decision after a lost wake or worker death.

## One ordinary PHP comparison

Send one ordinary keyed manual routine request to matching PHP and candidate projects with an existing group for the pinned weekly slot. Freeze or record the same admitted UTC instant, compare the exact result and verify project/group snapshots independently. Stock runs one workflow, the candidate zero. Both have zero GitHub calls, executor orders, group admissions and provision children. Require one Operation per leg.

Comparison proposed and unrun.

## Source pins

All blobs are from `f9f06d2cb1`.

- `ce1127ffe3535c2b9814dca7dbf84f78086e8062` `docs/cli/project/routine.mmd`
- `8247f19a5ae9385c0750a1689e305232a78bedc0` `apps/gateway/routes/api/project.php`
- `fc4b364ebd9672044619f3b44073a7270908cb03` `apps/gateway/app/Http/Controllers/Api/ProjectMaintenanceController.php`
- `59052c0c2e4fc2bb196cb2ea97db62c3c72099d1` `apps/gateway/app/Domain/Projects/ProjectMaintenanceIntent.php`
- `0542fb433cbf11c98b1ec885b3d07928e3d1cf3b` `apps/gateway/app/Domain/Projects/ProjectMaintenanceProjection.php`
- `e073ecb09be5584ead4fcf20bd51070584c2c679` `apps/gateway/app/Domain/Projects/ScheduledProjectMaintenance.php`
- `18f356a5913f4bd7ee7ae580b58f807fbd2bbddd` `apps/gateway/app/Domain/Projects/direct-operations.php`
- `6c5ef69e28fb3e7f683f761a8b1d64a81b968cd3` `swamp/workflows/workflow-project-routine.yaml`
- `063b0cbb6fb8c2fa554654916d186b6d567b3c99` `swamp/extensions/behaviors/operations/project-maintenance/metadata.ts`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `14a4ac349f790009bec251380a6aaeda19c71280` `docs/reference/executor.md`
