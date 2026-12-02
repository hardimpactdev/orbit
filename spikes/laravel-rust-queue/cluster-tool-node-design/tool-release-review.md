# Release Tool lifecycle R1 review

The selected path is a first install of a pinned single-binary release archive on Linux x86_64 with established managed parents. Update, removal and protected client rollouts retain their existing owners. [Optimized chart](tool-release.mmd)

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/tool/release.mmd](../../../docs/cli/tool/release.mmd) | `1df527a8e31828bd3d216f856a992b1c42e3b512` |
| [docs/cli/tool/install.mdx](../../../docs/cli/tool/install.mdx) | `734e8a5cc7a2e895259810013c6ab6cba291431f` |
| [docs/reference/tools.md](../../../docs/reference/tools.md) | `93219ba9783118fb69748d8bb9fc2f3c6d0d4766` |
| [docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md](../../../docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md) | `f905f208a25f25977fef664ebaee18827c45ee2d` |
| [apps/gateway/app/Infrastructure/Tools/ReleaseToolManager.php](../../../apps/gateway/app/Infrastructure/Tools/ReleaseToolManager.php) | `ce33744db78c8a72b2c2bfe7512c9b66def115d3` |
| [apps/gateway/app/Actions/Tools/StartToolOperationAction.php](../../../apps/gateway/app/Actions/Tools/StartToolOperationAction.php) | `6134e746804f1b5a91c71518672f127dcce8701b` |
| [apps/gateway/app/Actions/Tools/StartToolConvergeAction.php](../../../apps/gateway/app/Actions/Tools/StartToolConvergeAction.php) | `d70c5bd73293a3847e7ceb2048d5ef8685d3f395` |
| [apps/gateway/app/Domain/Tools/ReleaseToolProjection.php](../../../apps/gateway/app/Domain/Tools/ReleaseToolProjection.php) | `aff37b22aac143a2061e5c35c99cf49d0e9ec219` |
| [apps/gateway/app/Domain/Tools/direct-operations.php](../../../apps/gateway/app/Domain/Tools/direct-operations.php) | `16a893fc411622f602da3086e9754a47a2048a85` |
| [swamp/workflows/workflow-operation-tool-release.yaml](../../../swamp/workflows/workflow-operation-tool-release.yaml) | `cf1e7bed95d5eb8896fdd316fb0b16a3781c673d` |
| [swamp/ansible/tool-release.yml](../../../swamp/ansible/tool-release.yml) | `30cf16fd3be0569e438e7edcb6c89c6d152bd776` |

## Admission, execution and retirement

StartToolOperationAction routes all three public verbs to a release Operation under request-kind aliasing. StartToolConvergeAction can send failed install/update and mismatched installed releases independently with its HTTP idempotency suspended. Existing role provisioning, Conn Server rollout and any Node Converge Tool phase are separate owners. Bind the release manager scope and exact path against those writers before effects.

Replace Swamp input staging and SSH prep with admitted plan/protected artifact transfer. The host apply becomes link inspection, version directory ensure, archive extraction, binary read, two marker writes, guarded link switch and link read back. Replace result and cleanup with terminal projection and artifact retirement. Fresh success is three signed read replies and five signed mutation results, of which the mutations use durable receipts. The stock run has zero signed executor requests.

Pin host file.ensure and file.read to 589776b56b5e5853f1667364c08dfb16febde56b. The landed link write lacks the required predecessor guard. The landed file read must demonstrate target disclosure, and bounded tar extraction is a capability gap at this pin. File bytes do not establish link ownership. The steady-state update needs two prior marker reads, conditional old-link restoration and proof of new link target. Removal must discover only marked owned version directories, remove the link before retiring owned versions and preserve unmanaged content. Leave both on stock until their plans and counts are pinned.

Before first release retire old executions through their saved owner. Restore or remove a link only when it still carries this Operation's target. Keep the new directory whenever reachability is uncertain. An unstarted operation can discard its own transfer. Do not mask an unverified cleanup with success.

## Planned comparison

release-tool-fresh-pinned-archive. Use independently prepared equivalent disposable Linux x86_64 hosts and an approved pinned release archive already offered by the fixture recipe. Record absent executable and neighboring paths, submit one ordinary keyed Tool install per owner, poll the returned tool.release ID, and independently compare version, marker, executable digest and exact symlink target. Check the Tool and manager result and no staging residue. Compare zero signed stock requests to eight candidate exchanges, with controlled cleanup after either leg. Native comparison pending.
