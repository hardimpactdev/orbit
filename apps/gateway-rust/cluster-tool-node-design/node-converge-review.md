# Node convergence R1 review

Design the already-converged manual base scope first. It retains the platform and independent end checks even when the saved phase digests skip every mutation. [Optimized chart](node-converge.mmd)

## Phase 1 source review

Stock reference is `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The transport contract is ADR 0275 and #4490 at `f9f06d2cb1917ed750371897a5805e0af5b797fe` on the migration base. The earlier pins below identify the historical design and fixture.

Host file.read entries can return stored symlink text without following it (#4456/#4461). It does not bind that link to a second file read. The candidate needs a bounded same-resolution link/digest contract (or an equivalent proven resource fence) and typed OS/architecture evidence. Keep phase decisions in Gateway.

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/node/converge.mmd](../../../docs/cli/node/converge.mmd) | `9f7631d9577822b44c64a192a986801811305cec` |
| [docs/cli/node/converge.mdx](../../../docs/cli/node/converge.mdx) | `86a315f79e1151538177d50a7808274f422b1308` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodeFootprintsController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeFootprintsController.php) | `57b471d951948d951870630e0af354b1f7c113e0` |
| [apps/gateway/app/Console/Commands/NodeConvergeCommand.php](../../../apps/gateway/app/Console/Commands/NodeConvergeCommand.php) | `fbbcacd6fbb5259159d35783a0799b7bb402c3f1` |
| [apps/gateway/app/Actions/Nodes/StartNodeConvergeAction.php](../../../apps/gateway/app/Actions/Nodes/StartNodeConvergeAction.php) | `79a9c9b8b065394b1a5231f4182f56d2a08c4c6e` |
| [apps/gateway/app/Actions/Fleet/ContinueReleaseFleetAction.php](../../../apps/gateway/app/Actions/Fleet/ContinueReleaseFleetAction.php) | `748f8a40cb9c317487ac428805aeba7855d3649e` |
| [apps/gateway/app/Domain/Nodes/NodeConvergeScope.php](../../../apps/gateway/app/Domain/Nodes/NodeConvergeScope.php) | `36bc126de2ae9f2b3b56e55c66568e3002b46f47` |
| [apps/gateway/app/Domain/Nodes/NodeDesiredConvergeInput.php](../../../apps/gateway/app/Domain/Nodes/NodeDesiredConvergeInput.php) | `d58889b7ebac953c829a3ab3d3d4b474f5a464c7` |
| [apps/gateway/app/Domain/Nodes/NodeConvergePhaseDigest.php](../../../apps/gateway/app/Domain/Nodes/NodeConvergePhaseDigest.php) | `5819d3a135868e544078ac7aa94095416a4bd74a` |
| [apps/gateway/app/Domain/Nodes/NodeConvergeProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeConvergeProjection.php) | `1b6c3dc844ab4d1df5826d03fbd69e55bcb59b35` |
| [swamp/workflows/workflow-operation-node-converge-direct.yaml](../../../swamp/workflows/workflow-operation-node-converge-direct.yaml) | `1e612e07e0041430dfdc85ce5dd62c9d19502dca` |
| [swamp/ansible/operation-node-converge.yml](../../../swamp/ansible/operation-node-converge.yml) | `be8d0b0dfdec9a8c94036e68a1c6d4b0a5a2f1f1` |

## Admission, execution and retirement

Explicit base, explicit role subset and default-all have different effects. Public validation excludes contradictory scopes and record-only roles. StartNodeConvergeAction can allocate an Instance bridge before capture, write desired Tool settings, claim repositories and stage verifier and runtime copies. Compute eligibility with a pure plan and pin it atomically before those writes. Keep automatic/release NodeWorkAdmission and its held existing Instance work, per-role digest and later fleet effects with their current owner.

Replace Write the intent, all private-input steps, Prepare private input and Converge input with immutable typed plan, local phase-digest evaluation and target platform read. Converge agent maps to pinned artifact, fixed private file and unit resources with independent binary and active checks. Software maps to recipe-scoped pin/install and CLI resource publication. Roles map to existing role-specific runtime material, Instance container names and per-resource checks subject to their own current owner. Tools uses the inner plan from 7c7cdce900e508ede00ca3adee15ed0ccf5d01d9, with separately owned repository work. Network preserves Hub-first peer ownership and later independent public peer/handshake reads. Report Node converge validates checks, phase digest state, cleanup and safe partial observations.

The manual-base unchanged case still runs input and check in PHP. Require a live approved CLI artifact so the unpinned CLI cleanup/discovery check is outside this slice. Pinned file.read and systemd.unit.read at 589776b56b5e5853f1667364c08dfb16febde56b cover plain file and unit evidence. The typed combined platform assertion and race-safe CLI link/target read remain gaps. A finite follow-up may bind a stable link target using one read and one read with predecessor identity guard; the count is exactly five on that planned contract. Stock signed count is zero. No scope activates or creates role/Instance assignments.

Retain stock on full or changed phases, forced and automatic roles, CI seed catch-up, nested host/name effects, network and local DNS work until their plans qualify. The CI projection may admit a seed copy after a passing role phase. Preserve the same owner through cancellation and late Tool receipts and retain only valid prior digests. Cleanup and watchdog recovery never turn unread reports into success.

## Planned comparison

node-converge-base-digests-unchanged. On equivalent already-provisioned disposable managed Linux executor targets, use an existing stable digest record and a known active agent and valid CLI pin. Submit one ordinary keyed base POST per owner with no full flag and poll. Compare unchanged phases, correct held digests and safe result, independently verify active binary, unit and CLI plus absence of changes to neighbors. Match each of the five proposed read replies to its check and separately record native stock steps. Native comparison pending.
