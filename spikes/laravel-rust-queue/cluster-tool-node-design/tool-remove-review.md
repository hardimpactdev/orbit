# Tool Remove R1 review

An owned unheld Debian package with no repository or reverse dependency. Preserve the synchronous record-only relinquish branch. Candidate selection remains closed pending the signed metadata and package capability prerequisites. [Optimized chart](tool-remove.mmd)

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/tool/remove.mmd](../../../docs/cli/tool/remove.mmd) | `5917a086d67c833a6c562c855a82df295c8fb872` |
| [docs/cli/tool/remove.mdx](../../../docs/cli/tool/remove.mdx) | `23e40669dcb1160fbf7e23e0461c59de975a0d7f` |
| [docs/reference/tools.md](../../../docs/reference/tools.md) | `93219ba9783118fb69748d8bb9fc2f3c6d0d4766` |
| [apps/gateway/routes/api/tool.php](../../../apps/gateway/routes/api/tool.php) | `89e3caba8ad20ab6f16b838ca182b57967da55cf` |
| [apps/gateway/app/Http/Controllers/Api/ToolsController.php](../../../apps/gateway/app/Http/Controllers/Api/ToolsController.php) | `c11e572e2903f0108213108b2a9bdf0d5945eee8` |
| [apps/gateway/app/Actions/Tools/RemoveToolAction.php](../../../apps/gateway/app/Actions/Tools/RemoveToolAction.php) | `98988aab2994c7e40193fe8c15a2663f79cadc02` |
| [apps/gateway/app/Actions/Tools/StartToolOperationAction.php](../../../apps/gateway/app/Actions/Tools/StartToolOperationAction.php) | `6134e746804f1b5a91c71518672f127dcce8701b` |
| [apps/gateway/app/Domain/Tools/ToolConvergeIntent.php](../../../apps/gateway/app/Domain/Tools/ToolConvergeIntent.php) | `62dc78dff4b6514553cc176e33d8fdf0120b8418` |
| [apps/gateway/app/Domain/Tools/ToolManagerName.php](../../../apps/gateway/app/Domain/Tools/ToolManagerName.php) | `3fb60f46778415dfd93274db0a20cd74fbed38e7` |
| [apps/gateway/app/Domain/Tools/ToolIntentProjection.php](../../../apps/gateway/app/Domain/Tools/ToolIntentProjection.php) | `68fe5728f943178a2b5de3f331848bbe208e11e0` |
| [apps/gateway/app/Domain/Tools/direct-operations.php](../../../apps/gateway/app/Domain/Tools/direct-operations.php) | `16a893fc411622f602da3086e9754a47a2048a85` |
| [swamp/workflows/workflow-operation-tool-remove-209.yaml](../../../swamp/workflows/workflow-operation-tool-remove-209.yaml) | `e1d2bfc77a701e04fafdab850b7a6c4ab2b17197` |

## Admission, execution and retirement

Resolve ToolOwning at the PHP front door. Admission locks the Node and relevant rows, checks ToolConvergeIntent::assertIdle, sets the manager-derived Tools scope lock, and freezes policy and admitted ownership. Keep keyed replay, late receipt generation precedence and the existing readmission of preceding-release PHP work on their owners. List, show, manager list, scan and adopt remain separate recorded-state surfaces.

The physical route preserves APT simulated-removal refusal, hold handling and dpkg remove without purge. Check package absence even after a known failed write where the stock workflow requests it. No repository preferences in this slice. Remaining-repository repin, non-APT removal, macOS reads and Homebrew prefix ACL remain stock. Use the existing Tool suspended/resumed ownership protocol for ambiguous or absent dispatch. A repository remains a separately owned resource.

Move Prepare package commands and Choose package action into the Gateway planner. Replace the manager-version probe, installed probe and candidate/removal-plan probe with separate typed reads. Replace Apply/Remove the package with one guarded package.ensure. Replace the final APT inventory with a new package.read, leaving Decode and Assert in the Gateway. The successful mutation is four signed read requests with four core replies and one signed mutation order with one durable receipt. A completed no-write decision uses three read requests and replies. The stock workflow dispatches no signed executor orders on this slice.

Package owner workspace executor-package-4403 provides exact primitive source a5dbda97eb0e2c3b606c238f2264e4b694de6aad and native evidence 756d327ac9d3b7181f615be811da06a1446e6015. It is a local branch contract, with tested isolated fixture predicates and optional receipt attestation. Its package.read covers installed versions and holds, not the manager-version, candidate or removal-plan observations. Those narrow typed reads and any action advertisement or signer deployment remain eligibility gaps. Never treat its synthetic-package proof as public Tool parity. Retire only after the remaining manager/source/ownership branches and old-writer retirement are proved.

## Planned comparison

apt-tool-remove-single-coordinate. Use equivalent already-provisioned disposable Linux hosts with active APT records, identical trusted default-style fixture indexes, an Orbit-owned installed package with no reverse dependency and a retained conffile. Independently record package status, hold, neighbor package and membership. Submit one ordinary keyed request per owner and replay the key. Compare 202, the final Tool decision and resource evidence, then independently check the dpkg database, unchanged neighbor and any conffile behavior. Compare zero signed stock exchanges to the five candidate exchanges, recording four read replies separately from the durable receipt and retry traffic. Purge only fixture artifacts in cleanup. Native comparison pending.
