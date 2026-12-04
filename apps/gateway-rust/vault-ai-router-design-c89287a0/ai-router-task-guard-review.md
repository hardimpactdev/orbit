# AI Router Task Guard R1

Selected path is an operator apply on a configured router with no active forwarders. The chart also shows guarded removal. The Gateway release follow-up is audited separately below. [Optimized chart](ai-router-task-guard.mmd) · [Shared custody, executor and recovery contracts](README.md)

## Stock reference

| Source at `e41b21770bcdcebab1299b8476b61246484a48c5` | Git blob |
| --- | --- |
| [Existing chart](../../../docs/cli/ai-router/task-guard.mmd) | `7d80cdcb17fc0011d40de75f4b286da1ca72ab9e` |
| [Command page](../../../docs/cli/ai-router/task-guard.mdx) | `25f9b790ed9ab94cc312e0ca03bc8853a86f3388` |
| [AI router reference](../../../docs/reference/ai-router.md) | `936d850993db2611d2a98699548cbead2d475501` |
| [PHP admission](../../../apps/gateway/extensions/ai-router/src/Actions/AdmitAiRouterTaskGuardAction.php) | `6a9c137def2d6a2a36eb6b2225d35ba0119be048` |
| [Swamp workflow](../../../swamp/workflows/workflow-operation-ai-router-task-guard.yaml) | `d4dfda4f75d779f3ca51fc99684588f3faf85af5` |
| [Ansible guard](../../../swamp/ansible/ai-router-task-guard.yml) | `64a6c41df2e6365f34fd62d1a4aa0ad4aca408b9` |

Public POST uses the active WireGuard peer, Gateway grant and enabled extension. MCP runs that route. The operator CLI follows the 202 Operation. The Gateway-local command prints its ID. Stock apply asserts AI router state; remove bypasses that assertion but still requires the configured Node and builds the intent. The direct operation takes `ai_router_guard:<router ID>` with the render based on succeeded guard and forwarder history. PHP obtains the two long-lived secret settings and makes per-router Swamp copies before the operator writer transaction, including removal and direct replays that reach the action. The guard digest covers public intent and the exact guard playbook dependencies. It identifies what release follow-up observes. [Route](../../../apps/gateway/extensions/ai-router/routes/api.php) · [Console](../../../apps/gateway/extensions/ai-router/src/Console/AiRouterTaskGuardCommand.php) · [Guard render and digest](../../../apps/gateway/extensions/ai-router/src/Domain/AiRouterTaskGuard.php)

The Swamp control worker writes private execution input and ships the phase assets, expands both descriptors through `vault.get`, runs the fixed apply/remove tags with the pinned SSH target and worker identity, and removes the run directory. The apply phase writes two root-only files, validates the Caddyfile, installs the DynamicUser unit with `LoadCredential`, activates or restarts on changed resources, waits for the listener, orders UFW, and uses the local task key to verify 403 from outside the sources. A second check from the Swamp worker requires port 22 reachable and 8318 denied, including removal. Stock terminal selector is `guard / Apply the guard` from native history. The projector returns the admitted origin on success or the safe error code on failure. No worker callback or child Operation is declared. [SSH binding](../../../apps/gateway/app/Infrastructure/Swamp/SwampSshExecutionInput.php) · [Projection](../../../apps/gateway/extensions/ai-router/src/Domain/AiRouterTaskGuardProjection.php)

## Optimized steps

1. Steps 1–4 preserve the three entry points, HTTP response and shared router fence. Bind `GuardPlan { router, state, origin, source_set, credential_epochs, resource_digests, probe_node }` before any external copy or mutation. Render within the same writer transaction and check enrolled executor, host capabilities, probe-source identity, exact root-owned slots and fixed router placement. Signed orders replace Swamp dispatch, SSH identity, and Ansible scratch. The two sealed slots replace copies only for the router.
2. Steps 5–7 use independent signed slots and validated config/unit actions. Add `systemd.manager.reload` for newly promoted unit metadata, and `systemd.unit.activate-generation { unit, installed_generation, observed_invocation, enabled }` to start or restart the fixed unit after each admitted dependency is verified. That typed unit action journals the chosen attempt and reads back the new bound invocation. Before the listener is available, establish a deny above WireGuard trust with all admitted allows ordered above the deny. Refresh only changed resources while preserving Caddy's original URI checks, exact methods and queries, key substitution and status behavior. Local credential-bearing readback uses the fixed task slot and reports 403 only. Keep plaintext out of all executor results.
3. Step 8 removes only the owned rule slice, unit, file and credential resources. Stop the listener before opening the firewall boundary or removing its files. Require loaded-unit disable/stop confirmation, daemon reload, file/slot absence, and no socket. Step 9 uses an independently pinned observer under the same source identity and transport semantics as stock, with 22 reachable and 8318 denied. There is no Swamp process dependency in the observation contract. Qualification is open until an equivalent no-key vantage has been shown.
4. Steps 10–13 assemble receipts into `GuardVerified { state, origin, guard_digest, router_node, witness_node }` or a safe failure. Commit once under the guard fence. Preserve the prior succeeded Operation as the policy source on failure. Do not equate cancel or a timed-out order with atomic rollback. Reconcile issued host stages under the bound owner and release only on authoritative evidence.

Existing has 7 rows, 6 on success. Optimized has 13 rows, 11 on ordinary apply success. The extra rows expose admission, witness ownership and receipts. Groups represent multiple signed orders and backend actions. Existing dispatch also has two admission copy attempts subject to digest caching and one native workflow run. Latency and exact candidate order counts are unmeasured.

### Existing primitive claim

For installed active-unit properties only, `systemd.unit.read` with a plain fixed service, a bounded budget and no guest target matches the pinned contract. Require the advertised action and all four returned fields. A fresh terminal read uses its own stage identity. A typed `unit.missing` is insufficient evidence of withdrawal. File absence, port absence and UFW order require their own observations. No generic file write, individual UFW ensure, systemd restart or HTTP probe is credited for sealed custody, exact service generation, ordered UFW and end-to-end witness parity. [Executor catalog blob aec3d59b7150ed5d7ed63412c2cccde20aa4f755](../../../apps/agent/crates/executor-core/src/action.rs) · [Read contract blob 934d3790cdb8f60084172cef67b30bee979c4cc0](../../../apps/agent/crates/host/src/unit_parity.rs)

### Release follow-up

`AiRouterTaskGuardRelease` is an existing caller, with `disabled`, `absent`, `current`, or an observed pending Operation. It ignores removed guards, bounds contention to 30 minutes and maps a failed child to the release phase. The console/operator slice does not migrate that release admission. If later selected, the release coordinator calls typed `ReconcileAppliedGuard { release_commit, router_id, expected_applied_digest }` into the same local owner. Compare under the shared fence and reuse the exact stock digest semantic while old and new producers share history; a versioning decision is needed before changing digest inputs. Its reply is `Absent | Current | Pending { operation_id, digest } | Failed { code }`. The coordinator observes the stored ID. No extra callback is required. The native release itself is outside this scope. [Release follow-up](../../../apps/gateway/extensions/ai-router/src/Infrastructure/AiRouterTaskGuardRelease.php) · [Firewall catalog consumer](../../../apps/gateway/extensions/ai-router/src/Infrastructure/AiRouterTaskGuardFirewall.php)

## Planned ordinary comparison

`apply-task-guard-without-forwarders` uses equivalent already-provisioned disposable routers and an outside source per leg. Require configured router, no succeeded guard, no listener, no guard UFW slice, and a synthetic local upstream that can prove whether it received the anchor without emitting it. Send one ordinary authorized POST through stock PHP and then the candidate. Verify 202 and success, matching normalized origin, root-only credential modes, active unit, exact UFW ordering, local 403, outside port refusal with reachability and a permitted synthetic task request with correct header substitution. Record the owner, source/Operation IDs, backend order counts, response-to-terminal time and safe result assertions. Execution status is planned.

## Phase 1 chart review

Reviewed against upstream main `f9f06d2cb1917ed750371897a5805e0af5b797fe`. Public and console apply and removal for one configured router with an outside observer. Host execution remains pending.

- Durable multi-node stages and matching receipt settlement are required.
- Guard key custody and local credential-backed HTTP readback require executor contracts.
