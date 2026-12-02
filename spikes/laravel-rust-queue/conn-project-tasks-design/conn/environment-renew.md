# conn.environment_renew

Draft for owner review on Beast 4225. [Numbered chart](environment-renew.mmd) · chart blob `8236928664053f2c060d09409edda364963de56a`.

## Scope and ownership

Candidate is blocked on typed admin issuance with encrypted transfer and the post-renew graph. Current Swamp runs the guest T3 issue command, copies a session into a private worker path and validates/stores it in Swamp vault for PHP projection. Proposed generic custody is a single recipient-encrypted use-bound credential object recovered by operation identity. Actual host privilege and provider idempotency must be qualified. Ordinary Gateway route and sweep share admission and cannot select candidate with unqualified cleanup or due hold successors. Stock remains active before effects.

## One ordinary PHP comparison

Use isolated already registered active disposable Instances with exactly one expiring admin session, no held-session renewal due and a qualified cleanup owner. Expect one logical issuer call, one validation read, one durable credential replacement and one subsequent cleanup admission. The candidate design has one signed issuer crossing if a qualified action exists. Read expiry, environment identity, registration version and old-session revocation independently. Report the cleanup call counts under its own kind.

Comparison proposed and unrun.

## Source pins

All blobs are from `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `02094a44fbfed09c4ad974578e44edebc268b3f8` `docs/cli/conn/environment-renew.mmd`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `d105c6e038e0be4e1ba596c58f74a9529f684974` `apps/gateway/extensions/conn/src/Http/Controllers/ConnEnvironmentsController.php`
- `cd3a0ef66b450b3a2c44e72cea01cfd016cde772` `apps/gateway/extensions/conn/src/Actions/AdmitConnRenewalAction.php`
- `f24c40996fde62aa51dbd4a70dd4fb93625ee141` `apps/gateway/extensions/conn/src/Domain/ConnRenewalSweep.php`
- `ab4eaba4e17ebe9cb0ffcdf62a14722a183f4cf3` `apps/gateway/extensions/conn/src/Domain/ConnRenewalProjection.php`
- `5faf0834b19b888e6739dd08888d06e6f1c39882` `apps/gateway/extensions/conn/src/Domain/ConnHeldSessions.php`
- `1549767c202e1a87e083639feaf72ab62b04b094` `swamp/workflows/workflow-operation-conn-environment-renew.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `fed982d1170bfa4b39663bcb2f366cb5b97f7022` `apps/gateway/app/Domain/Engine/Engine.php`
- `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` `docs/reference/executor.md`
