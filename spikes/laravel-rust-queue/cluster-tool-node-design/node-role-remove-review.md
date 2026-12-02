# Node role remove R2 review

Design only. The PHP comparison selects the local agent-role transition. The host-bearing role paths remain review dependencies. [Optimized chart](node-role-remove.mmd)

## Existing and source pins

The checkout resolves `origin/main` to `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table pins the migration baseline `f9f06d2cb1917ed750371897a5805e0af5b797fe`, which includes #4490. The six admission, workflow and projection paths were checked against both revisions.

| Source | Blob |
| --- | --- |
| [docs/cli/node/role-remove.mmd](../../../docs/cli/node/role-remove.mmd) | `6f303e3fec4475da6fe90c1c04c5ec5f63fc74e6` |
| [docs/cli/node/role-remove.mdx](../../../docs/cli/node/role-remove.mdx) | `2936c22584e39bf3158b9d4fed3660346fba8778` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodeRolesController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeRolesController.php) | `576a1d87f38ae3a74578679938bd26737f6907ec` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeRoleOperationAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeRoleOperationAction.php) | `a0892c3cdc1d6b6a58556ea99729ed28528a0b4d` |
| [apps/gateway/app/Domain/Nodes/RoleRegistry.php](../../../apps/gateway/app/Domain/Nodes/RoleRegistry.php) | `9308dff97a1f4d8396370f2edb355e6b421cdd63` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [apps/gateway/app/Domain/Nodes/NativeNodeRoleRemovalInput.php](../../../apps/gateway/app/Domain/Nodes/NativeNodeRoleRemovalInput.php) | `30fe6d030435251df4e576c3a1458c7c90be2d49` |
| [apps/gateway/app/Domain/Nodes/NodeRoleRemovalProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeRoleRemovalProjection.php) | `d071dd7a810eebabae79f82197a97eec5dcd9c50` |
| [apps/gateway/app/Domain/Nodes/NodeRoleSettings.php](../../../apps/gateway/app/Domain/Nodes/NodeRoleSettings.php) | `2b98630c035b3ea9e040dd4327a02aa7986ca9cc` |
| [swamp/workflows/workflow-node-role-remove.yaml](../../../swamp/workflows/workflow-node-role-remove.yaml) | `ae397995032374e0125e5613e7d2159ffedae709` |

## Admission, execution and retirement

Resolve the public route in PHP and use the same domain admission for its local Artisan caller where applicable. Keep the node:<id> hold and exact assignment generation, record intent and terminal result in one record-only transaction and settle keyed replays before any effect. Existing Node lifecycle and assignments retain their ownership.

Record-only and neverTouchedNode submit no workflow. NeverTouchedNode is durable negative evidence and cannot be inferred merely from a failed assignment. Offline role removal is refused even when the record-only branch would otherwise apply. New removal attempts require the same consent and hold.

Map CI guest check to typed Incus instance inventory, SSH recovery to the current access owner plus independent probe, publication withdrawals to the shared PHP/Caddy/DNS owners, then seed stop, unit boot disable and activation stop to per-unit actions. Remove managed files/config and Docker/Incus resources by scalar resource. Perform daemon reload before exact firewall/certificate withdrawals and optional data purge. Verify each authorized absent leaf, folder and container before the Gateway final assertion. Never give reusable checkout/pool or data authority to a generic delete. Preserve no rollback, durable failure and a safe retry.

The selected comparison has zero distinct signed orders, read replies, durable receipts and Swamp runs on each owner. Host-work counts require a per-role frozen manifest. Count each account, package, file, unit, container, scoped certificate, exact rule and independent read, expanding every child and grouping only compatible resources. Use the baseline account/group and systemd manager contracts (#4453, #4451), pinned Docker image and gated container create plus named label/network reads (#4435, #4458), and per-resource Incus capabilities (#4443–#4450). These capabilities are inputs to a concrete manifest. The selected record-only transition uses none of them. Route publisher remains with the Route Caddy Converge owner at 87ab37ea09be705e00f0a7cdd9766e9787e81abc. Keep the package, role-specific and private-material gaps ineligible. Expiry, cancel, late results and private retirement follow the saved owner.

## Phase 1 contract

Return node_id, assignment_id, role, role_removed=true and offline=false. Record cleanup ignores purge_data on the record-only branch. Offline standalone role removal is rejected ahead of that branch. Preserve the distinct neverTouchedNode shortcut and the Cluster Router lock for stale Router cleanup.

Use `orbit_nats::machine` for signed orders, nonces and receipts, `orbit_nats::subjects` for canonical read, order, receipt and event names, and `orbit_nats::events` for committed record events. Preserve the PHP wire contract and the existing post-commit Reverb and NATS fanout for applicable record events. Admission and projection use the shared laravel-rust 0.1.2 runtime. Bind the execution owner before private material or effects. For queued work, use the saved owner for cancellation, budget expiry and late evidence even across route changes. Distinguish cancellation before dispatch from a request to stop work in flight. Expiry reports `operation.timed_out` and requests stop without treating an unobserved effect as complete. Retain the stock terminal projection, hold release and reconciliation rules.

## Planned comparison

role-remove-agent-membership. Use equivalent already-provisioned disposable active Nodes with an agent assignment, explicit client setting and fixture-owned primary-agent state. Submit one confirmed keyed DELETE and replay. Compare succeeded 202, deletion of the exact assignment and client setting, primary-agent cleared and independent host state unchanged. Native comparison pending.
