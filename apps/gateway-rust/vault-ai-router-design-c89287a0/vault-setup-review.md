# Vault Setup R1

Selected path is initial setup of an enabled Vault extension with an empty ledger and one private writable collection. The design includes the same-scope reconfiguration gate. [Optimized chart](vault-setup.mmd) · [Shared custody and recovery contract](README.md)

## Stock reference

| Source at `e41b21770bcdcebab1299b8476b61246484a48c5` | Git blob |
| --- | --- |
| [Existing chart](../../../docs/cli/vault/setup.mmd) | `76cf81bafe35a6ea65f2f5b49c58eb8ff5aec6d9` |
| [Command page](../../../docs/cli/vault/setup.mdx) | `c4c34b82439bfbb8b82cddda354c0269892d1d36` |
| [Vaultwarden reference](../../../docs/reference/vaultwarden.md) | `246b2887b56137a1c45c3e7708e75ce354a85585` |
| [PHP action](../../../apps/gateway/extensions/vault/src/Actions/SetupVaultAction.php) | `b51624879280f033605001e0f678a366abc7bf1c` |
| [Starter](../../../apps/gateway/extensions/vault/src/Actions/StartVaultOperationAction.php) | `d91afb8f773e9dae0d855787b110b3a91944501e` |
| [Stock workflow](../../../swamp/workflows/workflow-operation-vault-setup.yaml) | `286fd3702110cab883e2d49a5741992b88a75021` |

CLI file options feed sensitive operands into the authenticated PUT. The form request enforces the Orbit URL and field rules. The controller declares two secret inputs so operation identity and activity handling know their disposition. PHP freezes previous resolved IDs, publication fact and device identity, takes the Vault fence and stores a setup-only encrypted `vault.operation.<id>` snapshot for projection. It also writes an authenticated, UUID-scoped Swamp execution copy after commit. Native prepare validates scope against the copy, uses sensitive fields and temporary files for login and unlock, and puts the CLI session under native vault custody. [Request](../../../apps/gateway/extensions/vault/src/Http/Requests/SetupVaultRequest.php) · [Controller](../../../apps/gateway/extensions/vault/src/Http/Controllers/VaultController.php) · [Settings](../../../apps/gateway/extensions/vault/src/Domain/VaultSettings.php)

Native work reads account status/KDF, organizations and collections, checks prior published scope, creates a harmless probe, captures the identity, deletes that probe, logs out, removes scratch and ends with `Confirm the setup`. The Gateway reads the matching terminal run with `setup / Verify the account` and checks bounded metadata before completion persists encrypted configuration. Setup completion resets verification. The minute scheduler can later admit the first `vault.sync`. Completion has no immediate child admission or family result callback. [Shapers](../../../swamp/extensions/behaviors/operations/vault-sync/cli-data.ts) · [Setup projector](../../../apps/gateway/extensions/vault/src/Domain/VaultSetupResultProjection.php) · [Completion](../../../apps/gateway/extensions/vault/src/Domain/VaultOperationCompletion.php) · [Scheduler](../../../apps/gateway/extensions/vault/src/Actions/SyncVaultAction.php)

## Optimized steps

1. Steps 1–4 preserve the public API, fence and safe input, then use an immutable local `VaultCredentialHandle` for both worker hydration and terminal configuration commit. This replaces Swamp credential transfers, run start, placement and CLI session references. The current setup and ledger remain usable through verification.
2. Steps 5–7 use `SetupScope { origin, prior_ids, published, requested_org, requested_collection }` and a private `SetupProbeIntent { effect_id, organization_id, collection_id }`. Gate the first effect on valid TLS, a usable login, PBKDF2-SHA256 at most 2,000,000 iterations, exact resolved scope and no prohibited scope switch. Probe contents are harmless. Journal the identity before create and verify the returned ID belongs to the intended collection.
3. Steps 8–10 require confirmed probe deletion and private session cleanup before emitting `SetupVerified { email, organization_id, organization_name, collection_id, collection_name }`. Recovery searches for the operation-specific marker after a lost create response. Ambiguous identity, incorrect scope or failed cleanup blocks success. Terminal projection takes scope and credentials from the same immutable snapshot, writes encrypted configuration and releases the fence atomically. Use stock safe refusal mapping including login, collection read-only, scope change and KDF refusal.
4. Steps 11–12 preserve polling and the terminal Operation display. The CLI uses the shared Operation follower. Vault status is a separate read. Queued cancellation invokes neither Vaultwarden nor Swamp. Running cancellation or expiry authorizes only reconciliation and cleanup of an issued probe, with the old configuration retained. The next sync belongs to its own scheduler-selected Operation. It remains stock unless independently qualified by the Sync chart.

Existing has 32 numbered rows, 29 on success including the poll pair. Optimized has 12 numbered rows, 11 on success. Its groups retain the underlying checks, mutation and cleanup while adding exact probe absence readback. Neither path uses signed Node orders.

## Planned ordinary comparison

`verify-and-store-vault-account` uses equivalent already-provisioned disposable Gateways and private fixture collections. Before each leg, independently observe absent configuration and an empty collection. Send one ordinary authorized setup PUT with fixture-only protected inputs, select stock PHP first, then use the candidate on the other fixture. Require 202, then success, the safe expected collection/account metadata, configured status, and a fresh collection read confirming zero probes. Observe the minute trigger at its own boundary and attribute any separate sync to its own ID. Record all backend commands, latency and redaction assertions without storing credentials. Execution status is planned.

## Phase 1 chart review

Reviewed against upstream main `f9f06d2cb1917ed750371897a5805e0af5b797fe`. First-time setup in a private collection, including KDF and scope refusals, probe settlement and old configuration retention. Remote execution remains pending.

The stock completion hook keeps existing configuration or ledger on failure, records the safe error for a failed run and forgets the terminal snapshot. The candidate must retain its snapshot while an issued effect still needs settlement. [Completion](../../../apps/gateway/extensions/vault/src/Domain/VaultOperationCompletion.php)

- Gateway-local Bitwarden session, encrypted snapshot custody, and durable per-cipher effect claims are required.
- A disposable Vaultwarden account and the pinned Bitwarden CLI are required for the paired proof.
