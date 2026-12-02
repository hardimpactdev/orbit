# tasks.cancel

Draft for owner review on Beast 4225. [Numbered chart](cancel.mmd) · chart blob `91a4d3d64184b22e9977787c16ccb70e66033e7d`.

## Scope and ownership

Keep the selected no-work transaction at the Gateway. Future Rust record ownership requires the same keyed replay and group lock/store transaction, with current PHP hooks projected exactly once. A workspace read or unresolved child, unknown approved-work state, or held fence selects the current PHP path before forwarding or cancelling anything. A copy destroy is separately owned even when the cancellation returns its ID. There is no current native cancel run for the record-only case. Legacy projection may still settle historical runs.

## One ordinary PHP comparison

Use one already admitted disposable workspace-free open group per leg, no approval and no open Operation. Compare the public ending answer and independent group read. Expect one tasks.cancel terminal row and one group state change, zero provider calls, child dispatches, NATS orders or runtime Swamp runs. A keyed replay returns the same ID.

Comparison proposed and unrun.

The 202 response is OperationData::summary. Read the terminal result through operation:show for released and instance_id. Board-only CancelTaskGroupAction covers untouched generated groups. Public subtask cancel returns synchronous Task data, so neither surface supplies evidence for the selected durable ending.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `9113f5a77ebfae4a99f80a94e6dc89d56a18ee89` `docs/cli/task/cancel.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `dc5bcd198e5d84d491d46db60162e4a82a9f5b37` `apps/gateway/app/Http/Controllers/Api/TaskGroupsController.php`
- `cf409e5ae4d8d623274ff7d7a114b231bb80dc72` `apps/gateway/app/Actions/Tasks/CancelTaskGroupAction.php`
- `5d5668a43c4c2204796f74e0f6e838cd4b76ad1a` `apps/gateway/app/Domain/Tasks/TaskCancelIntent.php`
- `e4ffca60fdd8b31e6b2ca9090bb3597bbb66f829` `apps/gateway/app/Domain/Tasks/TaskEnd.php`
- `ffd445618ac5045dd3a8c83278c57faa48579dc6` `apps/gateway/app/Domain/Tasks/TaskCancelProjection.php`
- `ca577ad4d63ec2b4ed332b69839bf4b781296848` `apps/gateway/app/Domain/Tasks/TaskGroupEnding.php`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
