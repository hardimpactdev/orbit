# project.observe

Phase 1 chart approval applies to the scope below. [Numbered chart](observe.mmd) · chart blob `151ff72961d65530dcb012128bf863f515077d40`.


## Phase 1 review

Scheduled stock trigger, one stable watched PR and a group with no possible maintenance finish or provision effect. Candidate activation requires an authoritative typed findings read and refresh contract.

PHP checked at `origin/main` (`3c2770a9d8`) and migration base `f9f06d2cb1`. The latter includes Conn Server 0.7.0 and the `orbit-nats` rename. ADR 0275 owns shared machine and realtime transport contracts. None of the reviewed host primitives implements this operation’s application protocol. The stock proof workflow covers the PHP contract in a disposable Pest fixture with synthetic external boundaries. The full ordinary comparison below remains planned.

## Scope and ownership

No public observe route. Its native hourly trigger is separate from the observe runtime. Keep that trigger and its replay guard on PHP for the comparison. A complete Swamp-independent schedule requires a single durable Gateway timer using the checked-in source allowlist, exact :17:40 firing, priority and persisted tick keys, with one active scheduler owner across replacement. The typed runtime needs watched PR evidence and the current findings refresh contract. Qualify before enqueue using an admitted group set for which no possible PR state triggers provisioning or maintenance finish. Others stay on PHP. Full scope must bind follow-ups to their own owners before admission.

## One ordinary PHP comparison

Use one ordinary scheduled tick with a recorded stable open watched PR in equivalent Projects and an already satisfied routine key. Expect one logical watched PR snapshot and one findings refresh verdict, zero children, zero signed orders. Count provider pagination/metadata reads separately. Candidate replaces the observe run and its child workflow. Independently compare watched number, open state, findings index and unchanged group status.

Comparison proposed and unrun.

The findings index is currently Swamp model data. A Gateway-owned version requires one authoritative revision and a typed read/refresh contract for all consumers. Candidate eligibility is held on that dependency. The scheduled stock comparison also keeps the original timer and scheduled-result reader unless the separately approved trigger replacement is present.

## Source pins

All blobs are from `f9f06d2cb1`.

- `1706b33b1a667f9eb9c91c436dcc9c6b7d514400` `docs/cli/project/observe.mmd`
- `e073ecb09be5584ead4fcf20bd51070584c2c679` `apps/gateway/app/Domain/Projects/ScheduledProjectMaintenance.php`
- `59052c0c2e4fc2bb196cb2ea97db62c3c72099d1` `apps/gateway/app/Domain/Projects/ProjectMaintenanceIntent.php`
- `0542fb433cbf11c98b1ec885b3d07928e3d1cf3b` `apps/gateway/app/Domain/Projects/ProjectMaintenanceProjection.php`
- `18f356a5913f4bd7ee7ae580b58f807fbd2bbddd` `apps/gateway/app/Domain/Projects/direct-operations.php`
- `7a6dcab723f7f9ae52b21425bda0331d50c28731` `swamp/workflows/workflow-project-observe.yaml`
- `63d525445b4d3093a56bf5bc3320397b68071f1f` `swamp/workflows/workflow-project-dependency-evidence.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `14a4ac349f790009bec251380a6aaeda19c71280` `docs/reference/executor.md`
- `063b0cbb6fb8c2fa554654916d186b6d567b3c99` `swamp/extensions/behaviors/operations/project-maintenance/metadata.ts`
