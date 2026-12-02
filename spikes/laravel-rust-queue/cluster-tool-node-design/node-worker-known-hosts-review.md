# Worker known-hosts publication R1 review

Move the steady-state publication of one complete managed worker SSH pin file. Provisioning and worker-role placement stay with their existing owners. [Optimized chart](node-worker-known-hosts.mmd)

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The pin source is documented under Publish worker known-hosts. The Existing chart is absent and flows-pending.txt tracks the kind.

| Source | Blob |
| --- | --- |
| [docs/cli/flows-pending.txt](../../../docs/cli/flows-pending.txt) | `44b54afcbcec14b02aa3574ef016bea9a712bc9e` |
| [docs/reference/node-bootstrap-native.md](../../../docs/reference/node-bootstrap-native.md) | `3887034a908e31b11c262d89af5a07e93f577a07` |
| [apps/gateway/app/Providers/Domains/NodesServiceProvider.php](../../../apps/gateway/app/Providers/Domains/NodesServiceProvider.php) | `32addc07732bf936249648ee3e385111dd86e003` |
| [apps/gateway/app/Http/Controllers/Api/NodeSshHostKeysController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeSshHostKeysController.php) | `69b8e7453c67c3950b3584a7b760d68067b0ad03` |
| [apps/gateway/app/Actions/Nodes/RecordNodeSshHostKeyAction.php](../../../apps/gateway/app/Actions/Nodes/RecordNodeSshHostKeyAction.php) | `d6c56207a08ed169cc825102eef941b57e34051c` |
| [apps/gateway/app/Actions/Nodes/AdmitWorkerKnownHostsAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitWorkerKnownHostsAction.php) | `a75b9fed0ac6d54f548574cf69c16a41d7f497c0` |
| [apps/gateway/app/Domain/Nodes/SwampRoleUnits.php](../../../apps/gateway/app/Domain/Nodes/SwampRoleUnits.php) | `2885e6b68c132dfac6417fffecc92f9b26887535` |
| [apps/gateway/app/Domain/Nodes/WorkerKnownHostsProjection.php](../../../apps/gateway/app/Domain/Nodes/WorkerKnownHostsProjection.php) | `b5af0cb989d86faa688aeea13745dce5da628970` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [apps/gateway/app/Infrastructure/Swamp/SwampWorkerKnownHostsInput.php](../../../apps/gateway/app/Infrastructure/Swamp/SwampWorkerKnownHostsInput.php) | `0343bed4344cf936170b513319b2cadd6712d60c` |
| [swamp/workflows/workflow-operation-node-worker-known-hosts.yaml](../../../swamp/workflows/workflow-operation-node-worker-known-hosts.yaml) | `38f64b439402c4ec6a4c4d0c00ead1d7410e3f41` |

## Admission, execution and retirement

The first-record POST is active-peer and directed target grant protected. It accepts a key for the recorded WireGuard host, replays an identical stored pin and refuses a different or incomplete stored pin. Model hooks also cover enrolled Node writes and peer-address edits. Their internal Operation has triggered_by=node-pins and a fresh idempotency scope. The Gateway-local gateway:known-hosts:sync command writes a different trust store through KnownHostsStore and keeps that ownership.

The stock writer uses one local command/shell step on the Swamp role Node and writes the complete file through install -D under the worker's USER and umask. The selected scoped replacement requires the parent to be established by the current role lifecycle. Preserve the actual passwd home and worker account despite the unit's private HOME. A content order and a dependent metadata order reuse host file.ensure and file.read at landed pin 589776b56b5e5853f1667364c08dfb16febde56b. Stock dispatch makes zero signed executor orders.

The stock admission passes no persistent lock_key. One fence must serialize this resource across publisher owners and Swamp-role moves. Validate the role generation, manage old queued writers and check whether any other role setup touches this path before allowing selection. Bridge pattern 093accd6eedc07bcfdb96ca63c2159851449d9c9 plus 277d766d19c37c4e5ff51cd1bb1f6bdce34c636f binds start, receipts, reconciliation, cancellation and timeout to the saved owner. Projection reports only known_hosts_ready and the frozen digest or the safe failure code. The Node pin remains recorded even when a later asynchronous publication fails. Retire the Swamp writer after bootstrap, missing parent and role handoff are covered and old publications have settled.

## Planned comparison

worker-known-hosts-ordered-snapshot. On equivalent disposable, already-provisioned control workers with existing managed .ssh directories, capture the full stock input from authorized fixture pin rows. Record one fixture Node's first host pin through the normal API, retain its 200 and find the automatic Operation. Poll to terminal and assert an independent read of known_hosts has the complete exact bytes, mode and owner and the Operation reports that digest. Verify the pinned SSH session independently and retain both generations' order if another fixture pin arrives during the queued interval. Compare one local PHP workflow step with two distinct signed Rust orders and receipts, capturing duplicate delivery separately. Restore the fixture pins and file ownership in the cleanup job. Native comparison pending.
