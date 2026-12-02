# Vault Sync R1

Selected path is a configured Vault with one wanted MySQL or PostgreSQL Database item and a private collection. The ordinary comparison starts with one missing wanted item. [Optimized chart](vault-sync.mmd) · [Shared custody and recovery contract](README.md)

## Stock reference

| Source at `e41b21770bcdcebab1299b8476b61246484a48c5` | Git blob |
| --- | --- |
| [Existing chart](../../../docs/cli/vault/sync.mmd) | `0c45dfbd51cab3d0906b22542e77d5151c74bcd8` |
| [Command page](../../../docs/cli/vault/sync.mdx) | `ea7cf3fd010b787c670632a71a0d73db1f40b05b` |
| [Vaultwarden reference](../../../docs/reference/vaultwarden.md) | `246b2887b56137a1c45c3e7708e75ce354a85585` |
| [PHP action](../../../apps/gateway/extensions/vault/src/Actions/SyncVaultAction.php) | `6df050f4ea4ac1e06a4ab3d96bd802416ce2df8c` |
| [Stock workflow](../../../swamp/workflows/workflow-operation-vault-sync.yaml) | `0706b337ef3641a8a6aa92483d0e27232f9751c7` |

The operator uses POST `/api/v1/vault/sync` through the Gateway authorization and extension middleware and receives 202. The PHP scheduler queues `orbit:vault-sync` every minute while enabled. It skips unfinished work or missing configuration, then skips an unchanged plan verified within 60 minutes. The resulting admission is the same `SyncVaultAction` with trigger `schedule`. The Existing chart describes an immediate change trigger without a minute poll. The loaded scheduler and action are the stock reference. [Provider](../../../apps/gateway/extensions/vault/src/VaultServiceProvider.php) · [Schedule command](../../../apps/gateway/extensions/vault/src/Console/Commands/VaultSyncCommand.php) · [Admission](../../../apps/gateway/extensions/vault/src/Actions/StartVaultOperationAction.php)

The catalog selects local stored database credentials. Admission freezes the ledger and the wanted source/fingerprint pairs in public intent. The protected Swamp copy contains the cipher names, notes and fields, including passwords, plus account credentials. Runtime preparation checks the protected/public pairs, derives native sensitive keys and a native session reference, and writes private CLI data and payloads into a temporary workspace. The Swamp worker configures, logs in, unlocks, syncs and reads live and trash. The planner fans out permanent deletes, then encodes and writes via stdin. Logout and workspace cleanup precede the final check. The shared Gateway reader selects `sync / result`; the projection validates bounded fields, replaces ledger rows and timestamps on success and otherwise keeps the ledger. The sync has no child Operation and makes no family result callback. [Catalog](../../../apps/gateway/extensions/vault/src/Domain/DatabaseCredentialCatalog.php) · [Planner](../../../swamp/extensions/behaviors/operations/vault-sync/mod.ts) · [Shapers](../../../swamp/extensions/behaviors/operations/vault-sync/cli-data.ts) · [Completion](../../../apps/gateway/extensions/vault/src/Domain/VaultOperationCompletion.php)

## Optimized steps

1. Steps 1–5 preserve the entry points and family lock while replacing `vault.put`, start, placement, protected scratch exchange and `vault.get` with the bound local Vault worker, its immutable `VaultCredentialHandle` and private `VaultSession`.
2. Step 6 produces `SyncPlan { delete: DeleteMatch[], write: CipherWrite[], unchanged: LedgerRow[] }`. Scope is admitted organization and collection. Preserve stock exact ledger ID precedence, marker-based adoption without a ledger ID, and revision-plus-fingerprint skips. An admitted live or trashed exact deletion shared with a second collection aborts the plan before any write. Unmarked or out-of-scope ciphers stay untouched. Multiple plausible adoption matches are outside the ordinary comparison and need parity review before enabling that shape.
3. Steps 7–9 replace native fan-out with durable per-cipher effect claims. `CipherWrite` binds source, desired fingerprint, admitted scope and any existing identity to the private payload. An edit or delete revalidates the target. Stock encoding depends on completed deletion, so a failed deletion must not be assumed to block unrelated writes. Candidate blocks a write whose source has an unresolved delete and keeps a failed overall outcome if a deletion failed. After an uncertain create, recovery reads back the exact marker, scope and expected private field identity before adopting. A fresh scoped read confirms final ID/revision and absence of admitted deletions. The worker retires the CLI session and scratch before emitting terminal evidence.
4. Steps 10–13 replace native history and its status/result projection with bounded `SyncVerified { ledger_rows }` or a typed failure under the same writer. Failure retains previous ledger and known remote effects; the next sync reads remote state before planning. Cancel and expiry follow the shared lifecycle. A pending owner retains its snapshot through terminal projection. There are zero signed Node orders in either design.

Existing has 33 numbered rows. The optimized one-create success path has 11 rows including a terminal poll pair. The displayed Existing success path has 30 rows including its deletion row, 29 with the empty fan-out omitted. Grouping subprocesses and readback changes the drawing. The proposed fresh readback adds backend work.

## Planned ordinary comparison

`publish-one-vault-database-item` uses equivalent already-provisioned disposable Gateways and a synthetic database credential and collection per leg. Independently confirm that the collection has no matching source and the expected source is pending. Select stock PHP, issue one authorized keyed POST, observe its bound native run and require succeeded. Repeat on the separately selected candidate owner. Require exactly one scoped Database item with the expected marker, type and usable synthetic fields via a private observer that emits only booleans. Require matching ledger ID/revision, refreshed verification, empty pending count and redaction of the protected fields. Record distinct stage and backend call counts, response-to-terminal timing and source pins. Execution status is planned.

## Phase 1 chart review

Reviewed against upstream main `f9f06d2cb1917ed750371897a5805e0af5b797fe`. One published Database item in a configured private collection, including deletion and write reconciliation, scheduler admission and ledger completion. Remote execution remains pending.

The stock completion hook keeps existing configuration or ledger on failure, records the safe error for a failed run and forgets the terminal snapshot. The candidate must retain its snapshot while an issued effect still needs settlement. [Completion](../../../apps/gateway/extensions/vault/src/Domain/VaultOperationCompletion.php)

- Gateway-local Bitwarden session, encrypted snapshot custody, and durable per-cipher effect claims are required.
- A disposable Vaultwarden account, a published Database item and the pinned Bitwarden CLI are required for the paired proof.
