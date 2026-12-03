# Tool Install R1 review

An absent package at one explicit Debian coordinate, using the active standard APT manager and no named repository. Candidate selection remains closed pending the signed metadata and package capability prerequisites. [Optimized chart](tool-install.mmd)

## Existing and source pins

PHP and docs use source `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/tool/install.mmd](../../../docs/cli/tool/install.mmd) | `dcb4bcc1e6169967196d7e0625e395abdc1803fa` |
| [docs/cli/tool/install.mdx](../../../docs/cli/tool/install.mdx) | `734e8a5cc7a2e895259810013c6ab6cba291431f` |
| [docs/reference/tools.md](../../../docs/reference/tools.md) | `93219ba9783118fb69748d8bb9fc2f3c6d0d4766` |
| [apps/gateway/routes/api/tool.php](../../../apps/gateway/routes/api/tool.php) | `89e3caba8ad20ab6f16b838ca182b57967da55cf` |
| [apps/gateway/app/Http/Controllers/Api/ToolsController.php](../../../apps/gateway/app/Http/Controllers/Api/ToolsController.php) | `c11e572e2903f0108213108b2a9bdf0d5945eee8` |
| [apps/gateway/app/Actions/Tools/InstallToolAction.php](../../../apps/gateway/app/Actions/Tools/InstallToolAction.php) | `d6cbd11c4ee4912a2a9d76ad69c7d4601e1b75b7` |
| [apps/gateway/app/Actions/Tools/StartToolOperationAction.php](../../../apps/gateway/app/Actions/Tools/StartToolOperationAction.php) | `6134e746804f1b5a91c71518672f127dcce8701b` |
| [apps/gateway/app/Domain/Tools/ToolConvergeIntent.php](../../../apps/gateway/app/Domain/Tools/ToolConvergeIntent.php) | `62dc78dff4b6514553cc176e33d8fdf0120b8418` |
| [apps/gateway/app/Domain/Tools/ToolManagerName.php](../../../apps/gateway/app/Domain/Tools/ToolManagerName.php) | `3fb60f46778415dfd93274db0a20cd74fbed38e7` |
| [apps/gateway/app/Domain/Tools/ToolIntentProjection.php](../../../apps/gateway/app/Domain/Tools/ToolIntentProjection.php) | `68fe5728f943178a2b5de3f331848bbe208e11e0` |
| [apps/gateway/app/Domain/Tools/direct-operations.php](../../../apps/gateway/app/Domain/Tools/direct-operations.php) | `16a893fc411622f602da3086e9754a47a2048a85` |
| [swamp/workflows/workflow-operation-tool-write-209.yaml](../../../swamp/workflows/workflow-operation-tool-write-209.yaml) | `26176d94e2b068cd770b40b3980c605b013fb7d0` |

## Admission, execution and retirement

Resolve ToolOwning at the PHP front door. Admission locks the Node and relevant rows, checks ToolConvergeIntent::assertIdle, sets the manager-derived Tools scope lock, and freezes policy and admitted ownership. Keep keyed replay, late receipt generation precedence and the existing readmission of preceding-release PHP work on their owners. List, show, manager list, scan and adopt remain separate recorded-state surfaces.

The install-first manager subworkflow, Linux/macOS Homebrew setup and readable-prefix ACL, cask metadata, named APT source pins and refresh, non-APT package read/write, and post-verification repository preference are all stock-only branches at this pin. Setup skip requires an already active manager. First-admission writes the installing row only after selection.

Move Prepare package commands and Choose package action into the Gateway planner. Replace the manager-version probe, installed probe and candidate/removal-plan probe with separate typed reads. Replace Apply/Remove the package with one guarded package.ensure. Replace the final APT inventory with a new package.read, leaving Decode and Assert in the Gateway. The successful mutation is four signed read requests with four core replies and one signed mutation order with one durable receipt. A completed no-write decision uses three read requests and replies. The stock workflow dispatches no signed executor orders on this slice.

The landed `package.ensure` (#4429, hardened by #4475) accepts only a Debian package and exact version or absence. It reads installed state and holds internally. Install checks the pin and simulates the exact apt arguments before refusing neighbor changes. Removal checks holds and uses `dpkg --remove`, which preserves conffiles. The action exposes no separate read reply, expected prior revision, or shared lock spanning planner reads and mutation. Independent metadata reads and stock decision mapping remain prerequisites.

## Planned comparison

apt-tool-install-single-coordinate. Use equivalent already-provisioned disposable Linux hosts with active APT records, identical trusted default-style fixture indexes, a package absent on both hosts and an explicit available coordinate. Independently record package status, hold, neighbor package and membership. Submit one ordinary keyed request per owner and replay the key. Compare 202, the final Tool decision and resource evidence, then independently check the dpkg database, unchanged neighbor and any conffile behavior. Compare zero signed stock exchanges to the five candidate exchanges, recording four read replies separately from the durable receipt and retry traffic. Purge only fixture artifacts in cleanup. Native comparison pending.

## Phase 1 source review

Keep the projections for already installed, held and invalid or unavailable coordinates. For a known failing write, preserve the workflow’s reported package evidence and code. Cancellation or timeout after dispatch keeps the bound generation until stock reconciliation can distinguish a late result from no dispatch.

The PHP reference is `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. #4474 updates the Gateway Composer lock (Laravel framework 13.45.0, Laravel AI 1.4.3 and Symfony YAML 8.2.0) without changing these application routes or projections. The migration base `f9f06d2cb1` adds #4490 over the shared bus contracts in ADR 0275. Candidate machine orders, receipts and subject builders use `orbit_nats::machine` and `orbit_nats::subjects`. Keep existing PHP Operation notices and Activity on their stock surfaces. [ADR 0275](../../../docs/decisions/0275-share-nats-types-and-events-in-orbit-nats.md)

## APT resolver reply limit

Rust admission requires a complete signed `apt.plan` reply before selecting the worker for a mutation. `apt.plan_too_large` means the executor could not fit the complete resolver reply into its wire limit. Stock has no corresponding public error. Admission uses the stock workflow for the original request in this case, preserving its authorization, idempotency key and scope hold. Stock applies its existing candidate and removal policy to its own resolver output. The same selection rule covers update, removal and the whole explicit convergence selection. After Rust admission, a changed or unreadable resolver reply stops the corresponding mutation under the persisted Rust owner.
