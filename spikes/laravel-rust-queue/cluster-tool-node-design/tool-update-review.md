# Tool Update R2 review

An owned installed Debian package moving to one higher explicitly admitted coordinate within the recorded constraint. Candidate selection requires the signed metadata reads and guarded APT write. [Optimized chart](tool-update.mmd)

## Existing and source pins

PHP and docs use source `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/tool/update.mmd](../../../docs/cli/tool/update.mmd) | `df9aed82afd65f76c6670b4ce39e7416f6183e29` |
| [docs/cli/tool/update.mdx](../../../docs/cli/tool/update.mdx) | `94ee8da37ef8c95c17582368d21f20f057001381` |
| [docs/reference/tools.md](../../../docs/reference/tools.md) | `93219ba9783118fb69748d8bb9fc2f3c6d0d4766` |
| [apps/gateway/routes/api/tool.php](../../../apps/gateway/routes/api/tool.php) | `89e3caba8ad20ab6f16b838ca182b57967da55cf` |
| [apps/gateway/app/Http/Controllers/Api/ToolsController.php](../../../apps/gateway/app/Http/Controllers/Api/ToolsController.php) | `c11e572e2903f0108213108b2a9bdf0d5945eee8` |
| [apps/gateway/app/Actions/Tools/UpdateToolAction.php](../../../apps/gateway/app/Actions/Tools/UpdateToolAction.php) | `783e6fa7b342a3d121a41e791418c73a17bd48c2` |
| [apps/gateway/app/Actions/Tools/StartToolOperationAction.php](../../../apps/gateway/app/Actions/Tools/StartToolOperationAction.php) | `6134e746804f1b5a91c71518672f127dcce8701b` |
| [apps/gateway/app/Domain/Tools/ToolConvergeIntent.php](../../../apps/gateway/app/Domain/Tools/ToolConvergeIntent.php) | `62dc78dff4b6514553cc176e33d8fdf0120b8418` |
| [apps/gateway/app/Domain/Tools/ToolManagerName.php](../../../apps/gateway/app/Domain/Tools/ToolManagerName.php) | `3fb60f46778415dfd93274db0a20cd74fbed38e7` |
| [apps/gateway/app/Domain/Tools/ToolIntentProjection.php](../../../apps/gateway/app/Domain/Tools/ToolIntentProjection.php) | `68fe5728f943178a2b5de3f331848bbe208e11e0` |
| [apps/gateway/app/Domain/Tools/direct-operations.php](../../../apps/gateway/app/Domain/Tools/direct-operations.php) | `16a893fc411622f602da3086e9754a47a2048a85` |
| [swamp/workflows/workflow-operation-tool-write-209.yaml](../../../swamp/workflows/workflow-operation-tool-write-209.yaml) | `26176d94e2b068cd770b40b3980c605b013fb7d0` |

## Admission, execution and retirement

At the PHP front door, `POST /api/v1/tools/{tool}/update` resolves ToolOwning and accepts an optional repository and desired version. Admission locks the Node and relevant rows, checks ToolConvergeIntent::assertIdle, sets the manager-derived Tools scope lock, and freezes policy and admitted ownership. Keep keyed replay, late receipt generation precedence and the existing readmission of preceding-release PHP work on their owners. List, show, manager list, scan and adopt remain separate recorded-state surfaces.

Manager setup is skipped for update. Named-source hold preferences, source refresh and repinning, Homebrew readability, cask metadata and non-APT action selection remain stock. Keep external Conn Server authority and the release recipe branch. An exact owned match or held mismatch preserves its stock decision before any write.

Move Prepare package commands and Choose package action into the Gateway planner. Replace the manager-version probe, installed probe and exact candidate probe plus transaction prequalification with separate typed reads. Replace Apply/Remove the package with one guarded `package.ensure`. Replace the final APT inventory with a new package.read, leaving Decode and Assert in the Gateway. The successful mutation is four signed read requests with four core replies and one signed mutation order with one durable receipt. A completed no-write decision uses three read requests and replies. The stock workflow dispatches no signed executor orders on this slice.

Landed `package.ensure` (#4429, hardened by #4475) reads installed state internally, checks exact availability with madison, simulates and rejects transactions naming another package, then applies and reads back. Its simulation and live install are separate commands. Require the exact single-package and expected installed-state guard to hold through the live transaction under APT serialization. The internal probes are part of the mutation, and the catalogue exposes no `package.read`, manager-version or candidate/plan read. Verify stock conffile behavior and error mapping on the paired proof before enabling the slice. The stock decision uses `tool.version_probe_failed` for an absent update and `tool.package_held` for a held mismatch. Preserve `unchanged` for a compliant exact match and `blocked_by_constraint` when the stock candidate decision permits a constraint skip. Exact pin selection uses madison. Leave unpinned policy selection, other managers, named repositories, non-higher transitions and package takeovers outside this approval.

Use ADR 0275 and #4490 from the migration base `f9f06d2cb1`. Sign shared `orbit_nats::machine::OrderPayload` with `orbit_nats::crypto::OrderSigner`. Use `orbit_nats::subjects::node_reads` for signed core request/reply and `node_orders` / `node_receipts` for durable orders and receipts. Check reported capabilities before admission. Keep the Operation, steps, retry and expiry policy on their saved worker owner.

## Planned comparison

apt-tool-update-single-coordinate. Use equivalent already-provisioned disposable Linux hosts with active APT records, identical trusted default-style fixture indexes, an Orbit-owned installed package and a higher explicit available coordinate within its constraint. Independently record package status, hold, neighbor package and membership. Submit one ordinary keyed request per owner and replay the key. Compare 202, the final Tool decision and resource evidence, then independently check the dpkg database, unchanged neighbor and any conffile behavior. Compare zero signed stock exchanges to the five candidate exchanges, recording four read replies separately from the durable receipt and retry traffic. Purge only fixture artifacts in cleanup. Native comparison pending.
