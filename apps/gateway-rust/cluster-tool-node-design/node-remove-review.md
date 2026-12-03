# Node removal R2 review

The first removal trace is explicit offline retirement of a roleless, unpinned peer with one active Hub that also owns DNS. Online removal, role shedding and container lifecycle stay on their owners. [Optimized chart](node-remove.mmd)

## Existing and source pins

The checkout resolves `origin/main` to `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table pins the migration baseline `f9f06d2cb1917ed750371897a5805e0af5b797fe`, which includes #4490. The six admission, workflow and projection paths were checked against both revisions.

| Source | Blob |
| --- | --- |
| [docs/cli/node/remove.mmd](../../../docs/cli/node/remove.mmd) | `507654ac6b48f1c42377f582e57128201269c878` |
| [docs/cli/node/remove.mdx](../../../docs/cli/node/remove.mdx) | `e8f9bebffa63a55f4be145cf6100a2f402eaa060` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodesController.php](../../../apps/gateway/app/Http/Controllers/Api/NodesController.php) | `1719fa4b3b1ff61d270a7e27cece53ef64fb6f59` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeRemovalOperationAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeRemovalOperationAction.php) | `52010099bbd8dcd54c6281f1e6b03a82df3d64ce` |
| [apps/gateway/app/Domain/Nodes/NodeRemovalPolicy.php](../../../apps/gateway/app/Domain/Nodes/NodeRemovalPolicy.php) | `5e137ceb567f3c8e0b847cacd32c276617c4a435` |
| [apps/gateway/app/Domain/Nodes/NodeRemovalPlan.php](../../../apps/gateway/app/Domain/Nodes/NodeRemovalPlan.php) | `9abefc19ab4e03e249f178e1e58a553069877259` |
| [apps/gateway/app/Domain/Nodes/NodeRemovalInput.php](../../../apps/gateway/app/Domain/Nodes/NodeRemovalInput.php) | `91b876ab269dace0e648a84dffdfc46aa99e5e4a` |
| [apps/gateway/app/Domain/Nodes/NodeRemovalRecords.php](../../../apps/gateway/app/Domain/Nodes/NodeRemovalRecords.php) | `7ea593a853cb6b91e517652e184caec6b1d1a791` |
| [apps/gateway/app/Domain/Nodes/NodeRemovalProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeRemovalProjection.php) | `6d4ffd77e140a93753cdaeb506ce00f64a1101e5` |
| [apps/gateway/app/Domain/Nodes/NodeWireGuardHubInput.php](../../../apps/gateway/app/Domain/Nodes/NodeWireGuardHubInput.php) | `8976974ca50bdf97ef19d54d3f77c104887d23bd` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [swamp/workflows/workflow-operation-node-remove.yaml](../../../swamp/workflows/workflow-operation-node-remove.yaml) | `3e2e3ff0402b897e412a9ef2344585dc9107afb4` |
| [swamp/workflows/workflow-node-network-hub.yaml](../../../swamp/workflows/workflow-node-network-hub.yaml) | `ef04797e44e6da9bfcb2be1922ac5ddb7eba20b9` |
| [swamp/workflows/workflow-route-dns-publish.yaml](../../../swamp/workflows/workflow-route-dns-publish.yaml) | `005926a2fe1da45c796ddc49705e3ed5d08e1425` |

## Admission, execution and retirement

The stock public path sets target snapshot for replay, checks consent, locks the row, fences Processes and builds complete intent. NodeRemovalInput claims roles and NodeRemovalRecords::begin marks removing during capture. Candidate uses a dry manifest before those effects and the persisted cross-owner Node/Hub/DNS fence. Direct deleted-machine removal is refused; external container machine deletion keeps its own native parent.

Offline unpinned roleless intent has no target SSH. Replace initial login/consent with recorded absence of a supported target pin and explicit caller consent. Metric membership files and reload, each node-role-remove child, public SSH recovery, task-host input, unit/activation/file/container cleanup and catalogue/rule changes are empty or guard-disabled for the selected case. Online mapping is pinned SSH login, resource-owner Metrics and role paths, exact owned firewall and managed-key primitives, per-unit state and daemon reload, per-file/directory deletion, owned container removal and independent proof before withdrawing the final key.

The worker reads the enabled Hub service, public identity from the key file, link settings, complete peer set and both Hub file revisions. Before either file changes, it verifies the guarded peer order fits the signed envelope. It guards the Hub configuration by digest and the single peer-file deletion by digest, owner and mode. The live update checks the admitted peers and preserves the Hub key. Separate reads verify the service, link settings, remaining peers and file absence.

The signed admission reads qualify the live DNS catalog, authoritative neighbor answer and departing NXDOMAIN. The worker rechecks both files and answers before the first Hub mutation. It applies the guarded DNS configuration with validation, enables the listener and reads back both files, listener state and both answers. The roleless departure removes the requester's catalog entry and preserves the published records.

Project exact Node deletion and record cleanups once only after the terminal check. Preserve offline residue and retained account, packages, data, volumes and host-side WireGuard. On timeout, fail visibly without saying any unknown effects completed and retain the bound worker until reconciliation. Do not retire stock offline, online or role-shedding runs by switching their owner.

## Phase 1 contract

Preserve node.confirmation_required, node.removal_busy and node.removal_owner_required. On expiry, NodeRemovalProjection::timedOut marks the Node and any claimed roles failed. Continue settling the bound run and project the exact cleanup only from authoritative evidence.

Use `orbit_nats::machine` for signed orders, nonces and receipts, `orbit_nats::subjects` for canonical read, order, receipt and event names, and `orbit_nats::events` for committed record events. Preserve the PHP wire contract and the existing post-commit Reverb and NATS fanout for applicable record events. Admission and projection use the shared laravel-rust 0.1.2 runtime. Bind the execution owner before private material or effects. For queued work, use the saved owner for cancellation, budget expiry and late evidence even across route changes. Distinguish cancellation before dispatch from a request to stop work in flight. Expiry reports `operation.timed_out` and requests stop without treating an unobserved effect as complete. Retain the stock terminal projection, hold release and reconciliation rules.

## Planned comparison

node-remove-offline-roleless-peer. On equivalent already-provisioned disposable fleets, require an unpinned roleless member, explicit offline consent, one active independent Hub/DNS owner with its key already configured, and no Metrics, router or extra DNS participant work. Independently capture the peer, routes and DNS. Submit an ordinary keyed DELETE per owner, replay during settlement, and poll the Operation. After target deletion the same active caller and exact key and intent replay the saved receipt. Assert stock-equivalent offline result, only the Node row and allowed live/disk peer identity removed, verified DNS and unrelated neighbors, and no attempted access to the departing machine. Compare three signed admission reads, nineteen signed worker reads and five durable receipts to zero signed stock exchanges.
