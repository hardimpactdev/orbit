# conn.pairing_revoke

Draft for owner review on Beast 4225. [Numbered chart](pairing-revoke.mmd) · chart blob `c4615a0816cafa705ad17a48cfe2f6b2a6084675`.

## Scope and ownership

Select a registered host environment with exactly one issued non-held pairing, known provider link ID and no competing labels or renewals. Bound candidate uses encrypted revision-scoped lease plus typed T3 session list, client revoke and pairing-link revoke classification. Preserve stock for managed token revocation, held sessions and any case with owed work unless the total graph is explicitly approved. The operation has no authority to revoke any unrelated label. Cancel stops further effects and retains the fence for uncertain requests.

## One ordinary PHP comparison

Use a selected unredeemed link with no matching session and one unrelated control link. Expect one session list, zero client revoke calls and one link revoke call with one settled link. Compare independent listing proving the owned link is gone and the control link is retained. Read the terminal counters and matching local pairing status on each owner. Zero Node orders.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `e127c487851be0d081cc3627ef1bf82e6f253f72` `docs/cli/conn/pairing-revoke.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `73519ff46bb73ad01d15c87d3bcee0c3b4bfbea3` `apps/gateway/extensions/conn/src/Http/Controllers/ConnPairingsController.php`
- `e4820cb0926979d10b26a1f88dae8e48a873ce48` `apps/gateway/extensions/conn/src/Actions/RevokeConnPairingsAction.php`
- `a059813e9a3164dc0c0ecec5f5e7f3f873a2e3bd` `apps/gateway/extensions/conn/src/Domain/ConnRevocationProjection.php`
- `02500ef6fc01519047af2e635e32d397963bf0ea` `apps/gateway/extensions/conn/src/Domain/ConnOperationCompletion.php`
- `23da9ffe037cc991cd5b08a60362e92337bac07b` `swamp/workflows/workflow-operation-conn-pairing-revoke.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
