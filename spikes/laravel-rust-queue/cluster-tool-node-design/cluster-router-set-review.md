# Cluster Router Set R1 review

First Router on an otherwise empty managed Cluster. The draft keeps the full replacement ordering visible as a dependent slice and preserves external Route publication, CA and DNS owners. [Optimized chart](cluster-router-set.mmd)

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/cluster/router-set.mmd](../../../docs/cli/cluster/router-set.mmd) | `c9b6320b83b05bbe245c95004aec0e6767bd03a7` |
| [docs/cli/cluster/router-set.mdx](../../../docs/cli/cluster/router-set.mdx) | `ebabe59c8f0c356659b9ee1c98da08a67eeb1221` |
| [apps/gateway/routes/api/cluster.php](../../../apps/gateway/routes/api/cluster.php) | `1bed2a64fe5b9a203cbbe98913f9034397366a06` |
| [apps/gateway/app/Http/Controllers/Api/ClusterRouterController.php](../../../apps/gateway/app/Http/Controllers/Api/ClusterRouterController.php) | `c6f28433886a6455622b79146c864f73048fa07b` |
| [apps/gateway/app/Actions/Routes/AdmitClusterRouterOperationAction.php](../../../apps/gateway/app/Actions/Routes/AdmitClusterRouterOperationAction.php) | `9a22d75234715c9cf6fa00a3924953970659f86a` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterIntent.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterIntent.php) | `4ed9cef6d15f655dda24e6bbece9c8c3467b8ed8` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterPublicationInput.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterPublicationInput.php) | `55a4dcd26678de94d428bf8d9d9025a25dc58176` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterSteps.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterSteps.php) | `6dedb2dbb4b41f3d10a9d27c1809a26d9cd55fa1` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterProjection.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterProjection.php) | `2951def1093c04f6c34bd27b4308c3f5926c4239` |
| [apps/gateway/app/Domain/Operations/RoutePublicationHolds.php](../../../apps/gateway/app/Domain/Operations/RoutePublicationHolds.php) | `e53a97c37c166d98e1d04f0334b72b8c4e18dbb8` |
| [apps/gateway/app/Infrastructure/Nodes/NodeBootstrapPackageCatalog.php](../../../apps/gateway/app/Infrastructure/Nodes/NodeBootstrapPackageCatalog.php) | `3e6cc1e1121de893ea4a99df95fd39dade6c30c3` |
| [apps/gateway/app/Domain/Clusters/direct-operations.php](../../../apps/gateway/app/Domain/Clusters/direct-operations.php) | `ecf64c1b5ad37523e8b8c8678738f36abc0a55eb` |
| [swamp/workflows/workflow-operation-cluster-router.yaml](../../../swamp/workflows/workflow-operation-cluster-router.yaml) | `2543a2e299f97c8f9f380de73821acb1d8390eb9` |
| [swamp/workflows/workflow-cluster-router-prepare.yaml](../../../swamp/workflows/workflow-cluster-router-prepare.yaml) | `ba1c5435eda3286aac5f3e15ce1f264fae2a2adf` |
| [swamp/workflows/workflow-node-caddy-package.yaml](../../../swamp/workflows/workflow-node-caddy-package.yaml) | `4ede6e716e5501a2704aea421ab5f71f7c3e279d` |
| [swamp/workflows/workflow-cluster-router-select.yaml](../../../swamp/workflows/workflow-cluster-router-select.yaml) | `f91fceadb8db33540eb16199460e71a45f0c2c04` |
| [swamp/workflows/workflow-cluster-router-revert.yaml](../../../swamp/workflows/workflow-cluster-router-revert.yaml) | `c1819a2ec9a26691ed82b5c3d63e9ad67a12aed1` |

## Admission, execution and retirement

Preserve the exact active candidate and Cluster lock, stale-router, Route and replacement guards. Stock set creates or updates the candidate inside the transaction, captures render and participant inputs and records a direct Operation without explicit lock_key. The candidate needs a durable Cluster generation/owner and late Route publisher exclusion before admission effects. Cluster family CRUD/attach reads and synchronous record paths stay with their existing owners.

The selected preparation has two initial reads, one scoped APT refresh, two exact guarded package actions, two independent package read-backs, one digest-verified Caddy cache file write and two firewall observations with an empty tuple set. Count ten signed exchanges, comprising six read replies and four durable receipts. The stock workflow has zero signed executor orders. The stock APT phase can install dependencies and delivers a pinned DEB even when the version floor permits skip; qualify only when equivalent already installed package revisions make the wider transaction unnecessary. The local package owner pin is a5dbda97eb0e2c3b606c238f2264e4b694de6aad, proof 756d327ac9d3b7181f615be811da06a1446e6015. Refresh, artifact transport and preselection of exact package revisions are prerequisites.

Resource mapping for dependent replacement is one tls.ensure_csr per planned leaf plus Gateway-local signing; one guarded firewall order per concrete authorized tuple plus independent lists; shared Caddy publisher count per staged plan including file guards; one SNI/TLS read per admitted candidate-to-workload edge; one config publication and independent check per DNS plan; then guarded retirement per file, scope and tuple. The captured arrays must be expanded to steps before effects, including restore Caddy/LAN/DNS steps. No full replacement count is claimed before its external publisher contract is pinned to a concrete render set. Scope remains closed to those branches.

Reuse landed Route Update engine efa0f765b64d9c897d6b345574721e1d0b1baf95 and owned UFW cbb5b01ecc277f6987c73097002a362630b4652d only for matching contracts. Shared staged publisher authority stays with Route Caddy Converge owner at 87ab37ea09be705e00f0a7cdd9766e9787e81abc and Target Set authority at cdf48875bbe3b78cf920a070e5556b876df8ce60. Native Swamp hold/release and certificate-sign participant callbacks remain valid for old owners. A bound Rust owner stores verified phases and handles late receipts, cancellation and scoped recovery without redispatch on Swamp.

## Planned comparison

cluster-router-set-first-empty-cluster. Use equivalent already-provisioned disposable active Linux members in empty no-TLD Clusters, with no eligible LAN sources, approved APT indexes and caddy/openssl already at eligible current coordinates, Caddy at the floor and no older Router. Submit the same authorized keyed PUT per owner and poll. Independently check assignment, package state, artifact digest and unchanged firewall/Caddy/DNS. Compare ten proposed signed exchanges with zero stock, and verify no later publication or retirement phase was emitted. Cleanup owns only the fixture. Native comparison pending.
