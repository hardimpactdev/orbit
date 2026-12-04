# Node role converge R2 review

Design only. The PHP comparison selects the local agent-role transition. The host-bearing role paths remain review dependencies. [Optimized chart](node-role-converge.mmd)

## Existing and source pins

The checkout resolves `origin/main` to `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table pins the migration baseline `f9f06d2cb1917ed750371897a5805e0af5b797fe`, which includes #4490. The six admission, workflow and projection paths were checked against both revisions.

| Source | Blob |
| --- | --- |
| [docs/cli/node/role-converge.mmd](../../../docs/cli/node/role-converge.mmd) | `4693275afa15864def1b1679a0e8ace2c2968cb2` |
| [docs/cli/node/role-add.mdx](../../../docs/cli/node/role-add.mdx) | `869c51d0316ff166fec49132f1c4b21d44a80315` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodeRolesController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeRolesController.php) | `576a1d87f38ae3a74578679938bd26737f6907ec` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeRoleOperationAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeRoleOperationAction.php) | `a0892c3cdc1d6b6a58556ea99729ed28528a0b4d` |
| [apps/gateway/app/Domain/Nodes/RoleRegistry.php](../../../apps/gateway/app/Domain/Nodes/RoleRegistry.php) | `9308dff97a1f4d8396370f2edb355e6b421cdd63` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [apps/gateway/app/Console/Commands/RoleAddCommand.php](../../../apps/gateway/app/Console/Commands/RoleAddCommand.php) | `880b6180173d7f9eca506257037d80a59a9f41b9` |
| [apps/gateway/app/Http/Requests/Nodes/AddNodeRoleRequest.php](../../../apps/gateway/app/Http/Requests/Nodes/AddNodeRoleRequest.php) | `f437735a71802f3533ea26ce2d198626e15fe544` |
| [apps/gateway/app/Actions/Nodes/RecordAgentClientsAction.php](../../../apps/gateway/app/Actions/Nodes/RecordAgentClientsAction.php) | `c0af3dbd43a0e150348e1516f59570a6e307718a` |
| [apps/gateway/app/Domain/Nodes/NativeNodeRoleAddInput.php](../../../apps/gateway/app/Domain/Nodes/NativeNodeRoleAddInput.php) | `514eb7aac66f93d45e6379b2c188b5e1e5deadc7` |
| [apps/gateway/app/Domain/Nodes/NodeRoleDirectProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeRoleDirectProjection.php) | `d018594c7f722c99b869accadfae59274dcd21d2` |
| [swamp/workflows/workflow-operation-node-role-add.yaml](../../../swamp/workflows/workflow-operation-node-role-add.yaml) | `3fb3f524c6d47eb573e52e9dc6f4b60a0c89fb2b` |

## Admission, execution and retirement

Resolve the public route in PHP and use the same domain admission for its local Artisan caller where applicable. Keep the node:<id> hold and exact assignment generation, record intent and terminal result in one record-only transaction and settle keyed replays before any effect. Existing Node lifecycle and assignments retain their ownership.

The pinned action refuses record-only convergence without explicit agent clients. Full carries through to the digest rules on real host roles. The observation agent, routed-client engine and Conn Server remain distinct owners. Node Converge embeds role work in its own root and must retain that owner.

Replace intent/private inputs with frozen role manifest, target-sealed material and private references. Keep phase comparison and Ubuntu predicate in Gateway. Decompose package and account setup per resource; the Swamp control Ansible installation and collection setup retire only once their remaining stock consumers are independent. Route Tool Manager planning to the shared owner. Decompose Apply the role and CI bridge into files, units and typed live queries; preserve Analytics storage policy, verified init/container health and cleanup, Swamp worker lifecycle, participant-bound CSR and Gateway CA signing. Route PHP pools/Caddy and DNS through their publication owners, owned firewall by rule and Metrics exporters/Prometheus to their held owners. Replace Check the role with the bound predicates and remove only owned staging material.

The selected comparison has zero distinct signed orders, read replies, durable receipts and Swamp runs on each owner. Host-work counts require a per-role frozen manifest. Count each account, package, file, unit, container, scoped certificate, exact rule and independent read, expanding every child and grouping only compatible resources. Use the baseline account/group and systemd manager contracts (#4453, #4451), pinned Docker image and gated container create plus named label/network reads (#4435, #4458), and per-resource Incus capabilities (#4443–#4450). These capabilities are inputs to a concrete manifest. The selected record-only transition uses none of them. Route publisher remains with the Route Caddy Converge owner at 87ab37ea09be705e00f0a7cdd9766e9787e81abc. Keep the package, role-specific and private-material gaps ineligible. Expiry, cancel, late results and private retirement follow the saved owner.

## Phase 1 contract

Omitted clients on record-only convergence returns validation.failed. Explicit [] clears the override and returns clients=[]. A non-active assignment is refused. The immediate result has node_id, role and clients, and no assignment replacement or NodeUpdated from this action.

Use `orbit_nats::machine` for signed orders, nonces and receipts, `orbit_nats::subjects` for canonical read, order, receipt and event names, and `orbit_nats::events` for committed record events. Preserve the PHP wire contract and the existing post-commit Reverb and NATS fanout for applicable record events. Admission and projection use the shared laravel-rust 0.1.2 runtime. Bind the execution owner before private material or effects. For queued work, use the saved owner for cancellation, budget expiry and late evidence even across route changes. Distinguish cancellation before dispatch from a request to stop work in flight. Expiry reports `operation.timed_out` and requests stop without treating an unobserved effect as complete. Retain the stock terminal projection, hold release and reconciliation rules.

## Planned comparison

role-converge-recorded-agent-clients. On equivalent already-provisioned disposable Nodes with an active agent role, pre-record different fixture client selections. Submit one keyed converge-existing POST per owner with the same explicit approved list. Replay and compare immediate result, saved selection, unchanged assignment identity and independent host observation. The next routed-client pass remains separate. Native comparison pending.
