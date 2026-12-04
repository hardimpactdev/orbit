# Cluster Router Unset R1 review

The independently useful path is the existing record-only clear for a dormant, Route-free Cluster with an empty withdrawal plan. The native withdrawal branch remains an explicit review boundary. [Optimized chart](cluster-router-unset.mmd)

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/cluster/router-unset.mmd](../../../docs/cli/cluster/router-unset.mmd) | `6c7737606e966283f1f1efeedaacae9721a836b5` |
| [docs/cli/cluster/router-unset.mdx](../../../docs/cli/cluster/router-unset.mdx) | `6faa5c0fd3463b5f8d11d353a8a9f6e05b3867e6` |
| [apps/gateway/routes/api/cluster.php](../../../apps/gateway/routes/api/cluster.php) | `1bed2a64fe5b9a203cbbe98913f9034397366a06` |
| [apps/gateway/app/Http/Controllers/Api/ClusterRouterController.php](../../../apps/gateway/app/Http/Controllers/Api/ClusterRouterController.php) | `c6f28433886a6455622b79146c864f73048fa07b` |
| [apps/gateway/app/Actions/Routes/AdmitClusterRouterOperationAction.php](../../../apps/gateway/app/Actions/Routes/AdmitClusterRouterOperationAction.php) | `9a22d75234715c9cf6fa00a3924953970659f86a` |
| [apps/gateway/app/Domain/Routes/RouteRemovalGuard.php](../../../apps/gateway/app/Domain/Routes/RouteRemovalGuard.php) | `bbb843b40396d2ab2980b8fc41f644bd87d2f9d5` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterSteps.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterSteps.php) | `6dedb2dbb4b41f3d10a9d27c1809a26d9cd55fa1` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterPublicationInput.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterPublicationInput.php) | `55a4dcd26678de94d428bf8d9d9025a25dc58176` |
| [apps/gateway/app/Domain/Routes/NativeClusterRouterProjection.php](../../../apps/gateway/app/Domain/Routes/NativeClusterRouterProjection.php) | `2951def1093c04f6c34bd27b4308c3f5926c4239` |
| [apps/gateway/app/Infrastructure/Clusters/NativeClusterRouterOperationLock.php](../../../apps/gateway/app/Infrastructure/Clusters/NativeClusterRouterOperationLock.php) | `3343c1f66cf43e7e7ba6b13d2af0a0d7842b5d87` |
| [apps/gateway/app/Domain/Operations/RoutePublicationHolds.php](../../../apps/gateway/app/Domain/Operations/RoutePublicationHolds.php) | `e53a97c37c166d98e1d04f0334b72b8c4e18dbb8` |
| [apps/gateway/app/Domain/Clusters/direct-operations.php](../../../apps/gateway/app/Domain/Clusters/direct-operations.php) | `ecf64c1b5ad37523e8b8c8678738f36abc0a55eb` |
| [swamp/workflows/workflow-operation-cluster-router-unset.yaml](../../../swamp/workflows/workflow-operation-cluster-router-unset.yaml) | `86067846e4fc03b6aac5271c96ed22b00bebdcc6` |
| [swamp/workflows/workflow-route-target-retire.yaml](../../../swamp/workflows/workflow-route-target-retire.yaml) | `328855691710990ca0ac3f7d1497f2a866ef77f9` |
| [swamp/workflows/workflow-route-remove-firewall.yaml](../../../swamp/workflows/workflow-route-remove-firewall.yaml) | `0755fa2f1dbd8ecd77851f7e521e617092b07972` |
| [swamp/workflows/workflow-route-remove-check.yaml](../../../swamp/workflows/workflow-route-remove-check.yaml) | `6e3e6c83550ec50ae9399a3f0be22f1daf3eb266` |

## Admission, execution and retirement

The stock action holds the Cluster file lock, verifies stale-router and Route guards, checks lifecycle/TLD and row-locks assignments. It derives a root Node from assignments, DNS participants or the first stored Cluster member. The empty check_nodes branch records a succeeded Operation and projects exact assignment deletion inside the transaction. Candidate must additionally prove that no remaining captured side effects are masked by an empty check set. Stock starts no Swamp run on this case.

The machine branch maps native hold/release callbacks to Gateway-owned fencing. Withdraw the Router sites orders one config.apply per changed Caddyfile, with a preceding file read for the whole-file guard and a final independent read. A scope costs one scoped account.read per distinct account and two file.ensure absences per scope. The native checker proves the Caddy-side scope absence once per scope; the candidate can also verify the account-side scope with one extra read. Remove the LAN rules maps to one action per admitted rule; verify exact absence using one ufw.rule.list per affected Node and admitted ownership prefix. General count is 3C + A + 4S + F + U for C Caddyfiles, A distinct accounts, S scopes, F rule writes and U independent rule-list groups. Stock uses zero signed calls.

Reuse landed config/file behavior at 589776b56b5e5853f1667364c08dfb16febde56b and comment-owned UFW at cbb5b01ecc277f6987c73097002a362630b4652d. Route Destroy's catalogue composition is e2fd3de60390133342a878305f8fb0945a8e965a and Route Update is efa0f765b64d9c897d6b345574721e1d0b1baf95. Shared staged publisher authority remains with the Route Caddy Converge owner at 87ab37ea09be705e00f0a7cdd9766e9787e81abc. Its active sibling Target Set chart is cdf48875bbe3b78cf920a070e5556b876df8ce60.

Inspect the raw PHP intent before crediting substantive withdrawal. Publication capture includes old Router tuples in the desired union, while it separately computes old_nodes firewall; NativeClusterRouterSteps constructs lan_remove from forward.retire_lan. An old tuple absent from that delta could survive a stock record-only clear. Exact field flow and independently observed absence need review. The selected case has no eligible LAN tuple or stored residue. Keep shared Caddy, LAN and removal authorization with their owners and retire the old path only after these gaps and active runs settle.

## Planned comparison

cluster-router-unset-no-residue. Use equivalent already-provisioned disposable dormant, no-TLD, Route-free Clusters each with an admitted assignment and empty withdrawal plan, no stale remove, no eligible LAN tuple and independently clean managed resources. Submit one ordinary confirmed keyed DELETE per owner and replay the key. Compare immediate succeeded 202 data, exact assignment deletion and unchanged neighboring resources. Verify both legs have zero signed orders and no workflow, retaining source and response pins. Native comparison pending.
