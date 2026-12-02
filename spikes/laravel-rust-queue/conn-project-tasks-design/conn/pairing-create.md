# conn.pairing_create

Draft for owner review on Beast 4225. [Numbered chart](pairing-create.mmd) · chart blob `fc345cb40028eaf1b0af77fa0a6eda376c8786ea`.

## Scope and ownership

Candidate hold until the T3 service supports correlated issuance and the Gateway can preserve the existing one-time storage and revoke/reveal ownership. Typed boundaries are link issue, per-request recovery, encrypted credential write/take and receipt parsing. Candidate must enforce expiry and limit against the same app-level bounds, preserve caller-only reveal, distinguish transient transport failure from successful issue, and honor the effect claim before any retry. PHP uses a private reply, a per-operation Swamp execution copy and the issued credential vault entry. Owner eligibility must precede row creation and vault copy.

## One ordinary PHP comparison

One ordinary create per leg for equivalent registered isolated T3 servers. Expect one issue POST, one encrypted held value, one caller read revealing the link and a second read without reveal. Independently read authorized provider link metadata and its expiry, verify expected client restriction and absence of raw link in Operation or logs. Zero signed orders. Candidate waits for the recovery/storage prerequisites.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `a5c33a5a44ce52d6883e6b343c7f4b820d2e35bf` `docs/cli/conn/pairing-create.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `73519ff46bb73ad01d15c87d3bcee0c3b4bfbea3` `apps/gateway/extensions/conn/src/Http/Controllers/ConnPairingsController.php`
- `d3a671a38e031e20dcac7818b0dad91b06c5f010` `apps/gateway/extensions/conn/src/Actions/IssueConnPairingAction.php`
- `890234b63fbe77ca82937b063a2a0a00ce3b2f53` `apps/gateway/extensions/conn/src/Domain/ConnPairingProjection.php`
- `c1ccac8e67077a0f1f320fa7485a6fc761fb0d5c` `apps/gateway/extensions/conn/src/Domain/ConnPairingCredentialStore.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `ecae12c7b92ccb9ecd392f18acf6588a146e9c46` `swamp/workflows/workflow-operation-conn-pairing-create.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
