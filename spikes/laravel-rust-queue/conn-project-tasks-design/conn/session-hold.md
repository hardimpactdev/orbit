# conn.session_hold

Draft for owner review on Beast 4225. [Numbered chart](session-hold.mmd) · chart blob `cd7e211c1cc5228f44031067cff65c4d5bdd2ec2`.

## Scope and ownership

Stock runtime uses private vault copies and link exchange. Hold candidate until typed T3 issue, exchange recovery and secure ownership of the resulting session are available. Session GET is side-effectful on miss and must take the same selection as the sweeper and renewal callbacks. Advance deferred cleanup or renewals only under their own eligibility and still-current environment revision. Cancel stops the next phase, preserves the old credential where usable and retains unresolved claims across timeout or an unreadable provider reply.

## One ordinary PHP comparison

Use one already registered disposable container environment for each owner with no current hold for the caller. Expect first GET 202, one link issue and one redemption, then one authorized GET 200 with no-store. Compare public metadata and independently verify the session can read its own authority. A different caller cannot receive the held bearer. Zero signed orders. Candidate awaits typed recovery.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `3f42d7aa53fe6cb02d886db384d61829494344e6` `docs/cli/conn/session-hold.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `3c93a915f1f2262bd029d7e75664136e7a3d089e` `apps/gateway/extensions/conn/src/Http/Controllers/ConnSessionsController.php`
- `cfb481c932f12543214ffd557b6079219bf5bc10` `apps/gateway/extensions/conn/src/Actions/AdmitConnSessionHoldAction.php`
- `5faf0834b19b888e6739dd08888d06e6f1c39882` `apps/gateway/extensions/conn/src/Domain/ConnHeldSessions.php`
- `f327c37a206716b5588551c0cdee3df369c1272a` `apps/gateway/extensions/conn/src/Domain/ConnHeldSessionSweep.php`
- `7b46006e8bbc4235579bcc658ae0ca82a1464f99` `apps/gateway/extensions/conn/src/Domain/ConnSessionHoldProjection.php`
- `b9b928809a5c2f3b48d1e9df2ad04d6414db5f3e` `swamp/workflows/workflow-operation-conn-session-hold.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
