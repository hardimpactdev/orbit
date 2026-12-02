# Tool convergence R2 review

Converge an already registered set of ordinary pinned APT Tools on one managed Linux Node, including an independently verified compliant Tool and a repair. Keep current release and named repository ownership. [Optimized chart](tool-converge.mmd)

## Existing and source pins

PHP and docs use source `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/tool/converge.mmd](../../../docs/cli/tool/converge.mmd) | `4b35ca1c10726c06cafa4307863f84817ee9736e` |
| [docs/cli/tool/converge.mdx](../../../docs/cli/tool/converge.mdx) | `a85c64727896fcdfa0d4a4c9adb8010d11436608` |
| [docs/reference/tools.md](../../../docs/reference/tools.md) | `93219ba9783118fb69748d8bb9fc2f3c6d0d4766` |
| [apps/gateway/routes/api/tool.php](../../../apps/gateway/routes/api/tool.php) | `89e3caba8ad20ab6f16b838ca182b57967da55cf` |
| [apps/gateway/app/Http/Controllers/Api/ToolsController.php](../../../apps/gateway/app/Http/Controllers/Api/ToolsController.php) | `c11e572e2903f0108213108b2a9bdf0d5945eee8` |
| [apps/gateway/app/Actions/Tools/StartToolConvergeAction.php](../../../apps/gateway/app/Actions/Tools/StartToolConvergeAction.php) | `d70c5bd73293a3847e7ceb2048d5ef8685d3f395` |
| [apps/gateway/app/Domain/Tools/ToolConvergeIntent.php](../../../apps/gateway/app/Domain/Tools/ToolConvergeIntent.php) | `62dc78dff4b6514553cc176e33d8fdf0120b8418` |
| [apps/gateway/app/Domain/Tools/ToolConvergeProjection.php](../../../apps/gateway/app/Domain/Tools/ToolConvergeProjection.php) | `ae0979fa8eb1e46115499d52eec578e927708240` |
| [apps/gateway/app/Domain/Tools/ToolConvergeObservations.php](../../../apps/gateway/app/Domain/Tools/ToolConvergeObservations.php) | `d0f8fd28062f85a6af8062b3047f72b4b61f5fc1` |
| [swamp/workflows/workflow-operation-tool-converge.yaml](../../../swamp/workflows/workflow-operation-tool-converge.yaml) | `760fc382219436d5241ede43b59b2e6610096584` |
| [swamp/ansible/operation-tool-converge.yml](../../../swamp/ansible/operation-tool-converge.yml) | `808ff6f9bcb57f40c59a1bbee986ccba78c81005` |
| [swamp/ansible/tasks/node-converge-tools.yml](../../../swamp/ansible/tasks/node-converge-tools.yml) | `fa6a61ab7ae8f112f71d0df4ffdb3dcd2ab27329` |
| [swamp/ansible/tasks/node-converge-tool.yml](../../../swamp/ansible/tasks/node-converge-tool.yml) | `9b9bcd9ebf7c94dbfaff5eeccbdac259c2bb1d04` |

## Admission, execution and retirement

Stock capture filters withdrawn, protected, role-owned, release and Conn Server memberships and rejects invalid explicit selections. A release-only or empty shared selection produces a record-only receipt with any separately admitted release IDs. A busy release waits for the next converge. Catalog capture can create a repository row, and release retry admission can create separate Operations before the shared start. Qualify through a pure plan first, then use the common Node row and Tool manager hold. Keep external Conn Server rollout, role package protection and Node Converge Tools phase on their owners.

Replace Write the intent and Prepare pinned SSH input with the durable frozen plan. Replace the Deno helper health/setup and candidate/verify decisions with the pinned semantic planner in the worker. Map the APT phase to per-member manager and installed reads, conditional source refresh, candidate read and exact single-package write, independent post-read and bounded checkpoint as charted. Report Tool converge validates checkpoints and records cleanup. A complete report with member failures yields `tool.converge_failed`. Incomplete final report or cleanup yields `operation.native_failed`. Preserve the stock handling of usable partial and late reports. The Homebrew readability pass and named repositories, non-APT managers and release work remain on stock for this slice.

Landed `package.ensure` (#4429, hardened by #4475) reads installed state internally, checks exact availability with madison, simulates and rejects transactions naming another package, then applies and reads back. Its simulation and live install are separate commands. Require the exact single-package and expected installed-state guard to hold through the live transaction under APT serialization. The internal probes are part of the mutation, and the catalogue exposes no `package.read`, manager-version or candidate/plan read. Verify stock conffile behavior and error mapping on the paired proof before enabling the slice. A bounded default-source APT index refresh is also missing. Keep one refresh per repaired member, matching stock, and read the manager version for each member so a failed probe is attributed to that member. The PHP playbook checks the Linux Homebrew prefix at the end of the phase. The earlier `file.read` prerequisite applies only where the prefix can be kept absent through the run. Stock native signed count is zero.

Use ADR 0275 and #4490 from the migration base `f9f06d2cb1`. Sign shared `orbit_nats::machine::OrderPayload` with `orbit_nats::crypto::OrderSigner`. Use `orbit_nats::subjects::node_reads` for signed core request/reply and `node_orders` / `node_receipts` for durable orders and receipts. Check reported capabilities before admission. Keep the Operation, steps, retry and expiry policy on their saved worker owner.

## Planned comparison

tool-converge-two-pins-one-repair. Use equivalent already-provisioned disposable hosts with no Homebrew directory, active standard manager, one matching exact Tool and one selected owned drifted Tool. Independently query both versions, held neighbors and catalog. Submit ordinary keyed converge with those IDs per owner. Assert stock-equivalent per-member results, changed count, cleanup and no release Operations. Independently query both final versions and the neighbor. Compare ten candidate exchanges for N=2 and D=1 against zero signed stock requests. Native comparison pending.

## Default APT source in the paired fixture

The candidate qualifies a private fixture with one regular `/etc/apt/sources.list`, an absent source-parts directory and an absent Linux Homebrew prefix. Each repaired member refreshes that source before checking the resolver plan again. The fixture keeps both paths stable for the run. [APT resolver reply limit](tool-install-review.md#apt-resolver-reply-limit)
