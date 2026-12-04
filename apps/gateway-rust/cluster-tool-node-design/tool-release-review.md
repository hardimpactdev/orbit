# Release Tool lifecycle R2 review

The selected path is a first install of a pinned single-binary release archive on Linux x86_64 with established managed parents. Update, removal and protected client rollouts retain their existing owners. [Optimized chart](tool-release.mmd)

## Existing and source pins

PHP and docs use source `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table records the exact blobs.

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

Replace Swamp input staging and SSH prep with a bounded fetch and a verified CONTENT blob. Verify the approved recipe checksum first, then use SHA-256 for transport and extraction. Admit only artifacts within the Gateway's CONTENT message limit (1 MiB stream cap, subject to transport overhead). Larger release artifacts need a bounded transfer and local assembly contract before they qualify. Stage the archive with `file.ensure` under an established managed parent. `archive.unpack` (#4438) takes the local archive, SHA-256, destination and format. It creates the bounded version tree itself and reads it back, removing the separate version-directory ensure. Limit approval to a layout and executable mode the landed primitive preserves. Validate the admitted regular executable and write both root-owned 0644 markers before publishing.

Use `file.read` with the advertised `file.read_entries` feature (#4456, hardened in #4461) for the link observation and exact target read-back. The landed `file.ensure` link write can replace an intervening destination. Require atomic publish-if-absent with an idempotent retry for the already published target. Keep state, marker policy, and rollback decisions in the Gateway. A fresh success uses three signed reads and six durable mutations including archive staging and removal. Stock uses zero signed executor exchanges. Count blob traffic and any recovery orders separately.

Project stock fields `outcome`, `installed_version` and `error_code`. Map fetch, checksum, layout and link failures to the stock release errors, and preserve failed Tool state and verb so converge can retry. Cancellation or timeout stops new effects and retains the hold until published writes settle. For a first-install failure after publication, keep a version tree still reached by the link, as the playbook does when it has no predecessor. Retire only proved-unreachable version trees and owned archive paths. A failed archive cleanup can fail the stock phase even if the link is live. Preserve that failure and track cleanup for reconciliation. Update and removal keep the PHP ownership/marker checks, predecessor restoration and bounded retirement. Existing release artifacts outside the transfer bound remain on PHP.

Use ADR 0275 and #4490 from the migration base `f9f06d2cb1`. Sign shared `orbit_nats::machine::OrderPayload` with `orbit_nats::crypto::OrderSigner`. Use `orbit_nats::subjects::node_reads` for signed core request/reply and `node_orders` / `node_receipts` for durable orders and receipts. Check reported capabilities before admission. Keep the Operation, steps, retry and expiry policy on their saved worker owner. Use `orbit_nats::subjects::CONTENT` and `node_content_key` for artifact delivery.

## Planned comparison

release-tool-fresh-pinned-archive. Use independently prepared equivalent disposable Linux x86_64 hosts and an approved pinned tar.gz within the CONTENT limit, already offered by the fixture recipe. Record absent executable and neighboring paths, submit one ordinary keyed Tool install per owner, poll the returned tool.release ID, and independently compare version, marker, executable digest and exact symlink target. Check the Tool and manager result and no staging residue. Compare zero signed stock requests to nine candidate exchanges, with controlled cleanup after either leg. Native comparison pending.
