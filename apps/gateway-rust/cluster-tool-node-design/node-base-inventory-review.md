# Node base inventory R1 review

Design one read-only inventory slice for the admitted services profile. Carry the fixed collector across at its source pin through the existing SSH identity owner. An executor-wide inventory action would duplicate the Operation. [Optimized chart](node-base-inventory.mmd)

## Phase 1 source review

Stock reference is `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The transport contract is ADR 0275 and #4490 at `f9f06d2cb1917ed750371897a5805e0af5b797fe` on the migration base. The earlier pins below identify the historical design and fixture.

Stock maps IDs 4, 17 and 209 to router, services and swamp before replay. The services candidate covers ID 17 only. Docker labels/networks (#4458), nft counters (#4460) and listener/session/cgroup reads (#4459) cover individual observations. The fixed collector still needs its authenticated control-holder transport. No aggregate inventory executor action is proposed.

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/node/base-inventory.mmd](../../../docs/cli/node/base-inventory.mmd) | `e724f7cbf9f4f3e0df1ea744dc66271aa6f36ed5` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodeBaseInventoryController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeBaseInventoryController.php) | `b134619706947fbeffa1e168621b56b1b7687920` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeBaseInventoryAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeBaseInventoryAction.php) | `908e4280a4a9787dff904ab3b55c1d9315ce77e4` |
| [apps/gateway/app/Domain/Nodes/NodeBaseInventoryProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeBaseInventoryProjection.php) | `b850b2a54a5882b8c4fdfbbb77a4991fa1de9c07` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [swamp/workflows/workflow-operation-node-base-inventory.yaml](../../../swamp/workflows/workflow-operation-node-base-inventory.yaml) | `baaa9b233b37c15a17ade3b8c2e3ed9b169a029f` |
| [swamp/extensions/behaviors/operations/ansible-input/write.ts](../../../swamp/extensions/behaviors/operations/ansible-input/write.ts) | `3437a1e7adade805e836441afed916b9f8297503` |
| [swamp/extensions/behaviors/operations/node-base-inventory/collect.py](../../../swamp/extensions/behaviors/operations/node-base-inventory/collect.py) | `c5b096a02a993ad1461c269c739be4ce38b4665e` |
| [swamp/extensions/behaviors/operations/node-base-inventory/receipt.ts](../../../swamp/extensions/behaviors/operations/node-base-inventory/receipt.ts) | `6ae7232132447368957169b7a79483f56c810fc3` |

## Admission, execution and retirement

Admission only selects the three literal PHP profile IDs and eligible managed hosts at this pin. The proposed services path preserves that mapping rather than adding a profile flag. Material includes expected file digests, the configured WebSocket port and database/analytics backing container names, then the private verifier. No rekey or observation write may be triggered by the read. The Node and control participant identities remain visible at admission.

The single control-holder adapter is proposed and is the unresolved eligibility prerequisite. It retains the same pinned SSH principal and typed request for only this existing collector. If the operation instead composes per-resource reads, existing file.read, systemd.unit.read and docker.container.read lack complete equivalents for live executable digest, allowlisted discovery, secret match, worker pool, normalized nft/WireGuard and role-specific metadata. The separate package spike a5dbda97eb0e2c3b606c238f2264e4b694de6aad does not return the full pinned dpkg state shape. Keep selection closed until the existing collector transport or complete equivalent is proven.

PHP uses four Swamp steps, one target SSH collection and zero signed executor calls. Candidate uses the same fixed read once and adds a typed dispatch from its owner to the identity holder. Read cancellation and timeout retire the request without claiming results, with no side effects to unwind. Finish stock runs and private copies before retiring their workflow. Router and Swamp profiles remain subject to their own parity review.

## Planned comparison

base-inventory-services-bounded-observation. Use an already-admitted disposable services-profile fixture that satisfies the reference allowlist and holds an approved known host pin. Submit one ordinary empty scoped POST per owner. Compare profile, files and permission fields, units, live digests, known containers and WebSocket evidence after normalizing capture times. Compare independently read fixture metadata and observer Doctor timestamps, assert no secret hash or value appears and no fixture target changes. Record zero signed executor exchanges for both legs and identify the one authenticated collector request. Native comparison pending.
