# conn.environment_restart

Draft for owner review on Beast 4225. [Numbered chart](environment-restart.mmd) · chart blob `b6b9f6a3a67af66f7d85c2338df3726d649f4beb`.

## Scope and ownership

Current code has a direct workflow and a draft engine chart. Neither an EngineKinds binding nor a guest instance variant of host `systemd.unit.restart` is loaded. Select the single-Instance active app-dev container. Needed primitives are guest systemd read and same-resource guarded try-restart with invocation and cgroup-member validation, at-most-once attempt recovery and readback. The Gateway owns the machine-info predicate and T3 label contract. Use an admitted public endpoint and equivalent trusted transport for label readback, or hold the design when the same-endpoint check is impossible. Keep admin shell credentials in the trusted Gateway read client. The Node-order payload is secret-free.

## One ordinary PHP comparison

Use equivalent already-running disposable idle T3 Instances with deliberately stale visible label and correct written name. Observe the prior invocation, name and label independently. Require one accepted restart, one replacement invocation, one try-restart and a final exact label. Candidate success with first label poll has three signed orders/receipts (file, unit read, guarded restart) and one post-effect public label GET. Include the two initial T3 reads independently. Record physical poll and read counts. Zero candidate Swamp runtime dispatches.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `d5d07af2222b921860341b89e0b36e3b32c4f1f4` `docs/cli/conn/environment-restart.mmd`
- `82388990469c413e9271d49865a7abf73ced1662` `docs/cli/conn/engine/environment-restart.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `2bace271a3954e0b2481cdd420f1eebf4be43a48` `apps/gateway/extensions/conn/src/Http/Controllers/ConnEnvironmentRestartController.php`
- `e20a51846cf21956e736bad5225f3295f9d4bb31` `apps/gateway/extensions/conn/src/Actions/AdmitConnEnvironmentRestartAction.php`
- `e281d03771090df0195624a1a139441a90a706f5` `apps/gateway/extensions/conn/src/Domain/ConnEnvironmentRestart.php`
- `99b038830bd368b011667bd758dd41a08eb55cfe` `apps/gateway/extensions/conn/src/Domain/ConnEnvironmentRestartProjection.php`
- `e3b4d4eb1840a2403d0c3f254ff4b46b24cdb44f` `swamp/workflows/workflow-operation-conn-environment-restart.yaml`
- `aec3d59b7150ed5d7ed63412c2cccde20aa4f755` `apps/agent/crates/executor-core/src/action.rs`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
