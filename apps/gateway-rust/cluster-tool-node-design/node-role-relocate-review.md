# Node role relocation R2 review

Design only. Use a disposable dedicated Ingress move as the comparison. Node Switch, Metrics, WebSocket, Swamp self-move and production cutover retain their current owners and guards. [Optimized chart](node-role-relocate.mmd)

## Existing and source pins

The checkout resolves `origin/main` to `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table pins the migration baseline `f9f06d2cb1917ed750371897a5805e0af5b797fe`, which includes #4490. The six admission, workflow and projection paths were checked against both revisions.

| Source | Blob |
| --- | --- |
| [docs/cli/node/role-relocate.mmd](../../../docs/cli/node/role-relocate.mmd) | `5ffdbca86dab21fe758e1b3cad5e0f7601e365de` |
| [docs/cli/node/role-relocate.mdx](../../../docs/cli/node/role-relocate.mdx) | `71840f2b530dd448f8e678b4cb5bbb72a91d925c` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodeRolesController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeRolesController.php) | `576a1d87f38ae3a74578679938bd26737f6907ec` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeRoleOperationAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeRoleOperationAction.php) | `a0892c3cdc1d6b6a58556ea99729ed28528a0b4d` |
| [apps/gateway/app/Domain/Nodes/NodeRoleRelocateInput.php](../../../apps/gateway/app/Domain/Nodes/NodeRoleRelocateInput.php) | `c0ce02766ecc461ba9c2a00c2a05fee731f6290a` |
| [apps/gateway/app/Domain/Nodes/NativeNodeRoleRelocateInput.php](../../../apps/gateway/app/Domain/Nodes/NativeNodeRoleRelocateInput.php) | `087b7ce7669b1a2534c383aadf02e72948225947` |
| [apps/gateway/app/Domain/Nodes/NodeRoleRelocateProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeRoleRelocateProjection.php) | `f894db944fe22f4623c5f0c485ffe98b6d862c89` |
| [apps/gateway/app/Domain/Operations/RoutePublicationHolds.php](../../../apps/gateway/app/Domain/Operations/RoutePublicationHolds.php) | `e53a97c37c166d98e1d04f0334b72b8c4e18dbb8` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [swamp/workflows/workflow-operation-node-role-relocate.yaml](../../../swamp/workflows/workflow-operation-node-role-relocate.yaml) | `00bd58c504d1d77b42711a737c46671a82ee5e80` |
| [swamp/workflows/workflow-operation-node-role-add.yaml](../../../swamp/workflows/workflow-operation-node-role-add.yaml) | `3fb3f524c6d47eb573e52e9dc6f4b60a0c89fb2b` |
| [swamp/workflows/workflow-node-role-remove.yaml](../../../swamp/workflows/workflow-node-role-remove.yaml) | `ae397995032374e0125e5613e7d2159ffedae709` |

## Admission, execution and retirement

Preserve Gateway access, consent, singleton or same-Cluster scope, active managed Nodes, source consistency and Ingress upstream safety guards. Stock relocates the assignment and settings in the admission transaction before the worker acts, retains retry provenance and takes the run-level Route hold for Ingress. There is no explicit operation lock_key for the two Nodes. Candidate requires a mutually recognized src/dst and publisher fence before those effects. Use no new eligibility for the Swamp role. The live relocation decision remains with the existing owner.

Replace Apply the Metrics role as a separately owned Metrics composition and Apply the Ingress role with the resource-level target role manifest from ac4524b9f877b3cef7b6f6c440cd4f86df2f04e9, with route publication and secrets scoped to its role. Gateway private DNS drop-in uses file ensure, daemon reload and narrowly typed resolver updates with existing best-effort follow-up. WebSocket requires two directories, pinned repo fetch/checkout, user-bound Composer apply, protected env, unit write, guarded activation link, daemon reload, enable and restart, followed by one independent readiness probe. Those conditional branches remain stock.

Probe the Process backends maps to one typed HTTP read per admitted upstream. Publish the certificate maps to a Node-owned CSR, Gateway signing and exact trust/leaf artifact writes with independent verification. Open / close ports use one owned-rule action per tuple and one read per prefix. Publish Caddy sites uses the staged publisher at 87ab37ea09be705e00f0a7cdd9766e9787e81abc and adjacent Route Target Set at cdf48875bbe3b78cf920a070e5556b876df8ce60. The #4457 http.probe contract provides HEAD, explicit CA and resolve for Router hops. Preserve the stock public name check against target loopback, including the final non-5xx predicate and 300-second retry budget. Keep any retry policy that the scalar probe cannot express with the bound Gateway worker. Private DNS publish includes guarded before/after reads and config apply per owner, then the stock grace when emitted. Remove from source uses the exact Node-role withdrawal plan in bed53847ef25cf6c9b4de44d26e3b26b7b1dc52d, without new public admission. Confirm move is a Gateway predicate.

Exact selected-path count is P + T + H + C + 8D + S, where P is backend probes, T all target-role signed requests after recursively flattening approved phases, H Router-hop probes, C public hostname probes, D DNS publications with existing directory, and S signed source retire checks and mutations. Per DNS owner count two before reads, one guarded config apply, one listener ensure and four independent read-backs. Resolver wait and all Gateway ledger work add zero signed orders. There is no numeric T or S yet because neither host-bearing role manifest qualifies. Freeze a concrete per-step ledger before selecting runtime, distinguish read replies from durable mutation receipts and keep retries out of these counts. PHP baseline has zero signed executor orders.

Before cutover, a fresh Ingress move that fails one of the pinned preparation stages restores the source assignment; uncertain or attempted DNS and retries preserve target ownership. After selection, a failed source withdrawal leaves target serving and projects source_cleanup_failed. Other roles preserve their own projection failures and follow-ups. Participants and ownership govern copied settings, certificate transport, timeout and cancellation, cleanup and safe continuation. Keep the saved native owners available for legacy late results.

## Phase 1 contract

Stock moves the assignment to the target in admission while the source still serves. A fresh Ingress move cancelled before its run restores the source, as do the named preparation failures before DNS. A --from retry retains the target. Failure of Remove from the source records source_cleanup_failed and leaves target active. Preserve the distinct backend, Router-hop and public HTTPS checks and stock retry budget.

Use `orbit_nats::machine` for signed orders, nonces and receipts, `orbit_nats::subjects` for canonical read, order, receipt and event names, and `orbit_nats::events` for committed record events. Preserve the PHP wire contract and the existing post-commit Reverb and NATS fanout for applicable record events. Admission and projection use the shared laravel-rust 0.1.2 runtime. Bind the execution owner before private material or effects. For queued work, use the saved owner for cancellation, budget expiry and late evidence even across route changes. Distinguish cancellation before dispatch from a request to stop work in flight. Expiry reports `operation.timed_out` and requests stop without treating an unobserved effect as complete. Retain the stock terminal projection, hold release and reconciliation rules.

## Planned comparison

role-relocate-dedicated-ingress. Use equivalent already-provisioned disposable managed members with the dedicated Ingress ownership and a frozen source, target and DNS plan. Select a scoped private test route only if its actual public certificate/edge checks have a disposable fixture, otherwise prepare the empty-Route fixture and pin its lower resource list. Compare one ordinary confirmed keyed relocation per selected fixture, verify target readiness before DNS, source service until the bounded TTL and source cleanup before success. Independently verify final assignment, published config and listener, unaffected routes and proof of no secret spill. Expand every signed step in the admitted plan before running a candidate leg. Native comparison pending.
