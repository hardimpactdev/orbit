# project.routine

Draft for owner review on Beast 4225. [Numbered chart](routine.mmd) · chart blob `6db77e094f389088bede56ffe67556f5224b942b`.

## Scope and ownership

Select one already fulfilled weekly slot whose captured group and policy make it a deterministic no-op. Retain the checked-in selector and its dedupe semantics in a typed Gateway-local function with a bound projection. No host primitive is necessary. Selection from the scheduled tick must preserve source configuration, repository/check identity, ordering and recorded tick keys. Scheduled eligibility stays stock until a trigger owner is qualified. A route input that can admit a child stays stock before the Operation starts. The parent must not qualify on an early read and later admit on a different configuration. Cancel before projection, and recover the same durable decision after a lost wake or worker death.

## One ordinary PHP comparison

Send one ordinary keyed manual routine request to matching PHP and candidate projects with an existing group for the pinned weekly slot. Freeze or record the same admitted UTC instant, compare the exact result and verify project/group snapshots independently. Stock runs one workflow, the candidate zero. Both have zero GitHub calls, executor orders, group admissions and provision children. Require one Operation per leg.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `ce1127ffe3535c2b9814dca7dbf84f78086e8062` `docs/cli/project/routine.mmd`
- `8247f19a5ae9385c0750a1689e305232a78bedc0` `apps/gateway/routes/api/project.php`
- `fc4b364ebd9672044619f3b44073a7270908cb03` `apps/gateway/app/Http/Controllers/Api/ProjectMaintenanceController.php`
- `59052c0c2e4fc2bb196cb2ea97db62c3c72099d1` `apps/gateway/app/Domain/Projects/ProjectMaintenanceIntent.php`
- `d1a4f4865376f68ff5ae260bf43d8cb81e6caac5` `apps/gateway/app/Domain/Projects/ProjectMaintenanceProjection.php`
- `e073ecb09be5584ead4fcf20bd51070584c2c679` `apps/gateway/app/Domain/Projects/ScheduledProjectMaintenance.php`
- `18f356a5913f4bd7ee7ae580b58f807fbd2bbddd` `apps/gateway/app/Domain/Projects/direct-operations.php`
- `6c5ef69e28fb3e7f683f761a8b1d64a81b968cd3` `swamp/workflows/workflow-project-routine.yaml`
- `16f0d43069c0f7dccd8275a25664d81cd4a7755a` `swamp/extensions/behaviors/operations/project-maintenance/metadata.ts`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
