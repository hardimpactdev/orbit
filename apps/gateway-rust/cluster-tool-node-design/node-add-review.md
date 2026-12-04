# Node enrollment R2 review

Design only. The first path is existing WireGuard macOS enrollment with the same already-authorized managed account and no roles. Linux bootstrap and container placement remain dependent designs. [Optimized chart](node-add.mmd)

## Existing and source pins

The checkout resolves `origin/main` to `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table pins the migration baseline `f9f06d2cb1917ed750371897a5805e0af5b797fe`, which includes #4490. The six admission, workflow and projection paths were checked against both revisions.

| Source | Blob |
| --- | --- |
| [docs/cli/node/add.mmd](../../../docs/cli/node/add.mmd) | `1c979824a9c5e2e3f6059f72bd5b2924efd37e4b` |
| [docs/cli/node/add.mdx](../../../docs/cli/node/add.mdx) | `3bb3cdd6aa14809d193c61bbee775ea99eda9316` |
| [docs/reference/node-provisioning.md](../../../docs/reference/node-provisioning.md) | `0fd273d54e0523cd8d7457ccca6699926af37857` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodesController.php](../../../apps/gateway/app/Http/Controllers/Api/NodesController.php) | `1719fa4b3b1ff61d270a7e27cece53ef64fb6f59` |
| [apps/gateway/app/Console/Commands/NodeAddCommand.php](../../../apps/gateway/app/Console/Commands/NodeAddCommand.php) | `6732840ca5a8c6e2ed343a27603da89556a388c9` |
| [apps/gateway/app/Console/Commands/ProvisionNodeCommand.php](../../../apps/gateway/app/Console/Commands/ProvisionNodeCommand.php) | `383ba3c48391470c2b844e0045ea50a2baf7a4dc` |
| [apps/gateway/app/Actions/Nodes/ProvisionNodeAction.php](../../../apps/gateway/app/Actions/Nodes/ProvisionNodeAction.php) | `f1dd20ff56d1f0a911edbc5bda5f1bb93e7a0399` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeEnrollmentOperationAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeEnrollmentOperationAction.php) | `3a2797a0f7b2916ce5575cfd088bdbf656638491` |
| [apps/gateway/app/Domain/Nodes/NodeEnrollmentPolicy.php](../../../apps/gateway/app/Domain/Nodes/NodeEnrollmentPolicy.php) | `2901bfa2b77892e84e91e4620d0beda4827a4e83` |
| [apps/gateway/app/Domain/Nodes/NativeNodeEnrollmentInput.php](../../../apps/gateway/app/Domain/Nodes/NativeNodeEnrollmentInput.php) | `39dcf4658a72d18bac8eadff390635174482d5ac` |
| [apps/gateway/app/Domain/Nodes/NativeNodeEnrollmentProjection.php](../../../apps/gateway/app/Domain/Nodes/NativeNodeEnrollmentProjection.php) | `6248e228b493f86841ccb8b1dc5fedba9de91300` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [swamp/workflows/workflow-operation-node-add.yaml](../../../swamp/workflows/workflow-operation-node-add.yaml) | `6c74373fd319659d8e768336cc7804c99f63a128` |
| [swamp/ansible/operation-node-add.yml](../../../swamp/ansible/operation-node-add.yml) | `bd1761bc774fb5d28236e80ab26f01967e95e335` |

## Admission, execution and retirement

The public and local Artisan queued entry use ProvisionNodeAction::start and AdmitNodeEnrollmentOperationAction. The separate synchronous ProvisionNodeCommand uses execute and keeps that authority. Match stored host-key rules, roleless Mac input checks, address ownership, existing Instance refusal, and the protection around Nodes needed by the executor. Capability selection occurs before prospective writes, private copies or transport requests.

Mac maps Read the host key to one bounded scanner result, approval to local fingerprint comparison, Read the platform to one pinned SSH uname, Bind the Node identity to a Gateway predicate, and Verify managed access plus Inspect the Mac tunnel to two pinned WireGuard SSH reads. Check the Node combines all bound evidence. Bootstrap-account, staged input, baseline, tunnel/key, hub, agent, CLI, role and DNS phases are guard-disabled or empty for that plan, as are Linux state and cleanup. Candidate requires a narrow read adapter at the current Swamp identity owner. Both paths use zero executor orders.

For Linux, split Baseline under the existing bootstrap identity. After a compatible executor is reachable, landed account.ensure and group.ensure support explicit IDs (#4453), config.apply can validate a named sudoers candidate (#4452, #4467), and package.ensure rejects APT transactions that change a different package (#4475). Qualify the package plan against that refusal. Tunnel and its public key separate host-private key custody, guarded interface config, Hub peers and observed connectivity. Install the agent with target-private transfer, pinned artifact, independent file/unit reads; best-effort CLI remains separately owned. Use the role plans in the root, never launch an unrelated public role request. Private DNS backend, listener and records retain their current owners and independent checks. Final Linux check covers observed identity, live tunnel, expected files and agent. Expand each manifest before eligibility and keep Linux / nested containers stock until those contracts close.

Native projection can trigger node.worker_known_hosts via Node save; count it as a distinct automatic Operation at 1e686ee7a7d535fdac3fbd9e67094e3f6dddd6c8. Its own releases and receipt do not decide the root's success. Guard against duplicate public pin updates. Keep old bound runtimes, private-copy retirement, cancellation and reconciliation separate from new ownership.

## Phase 1 contract

On failed identity or connectivity proof, project the safe enrollment phase and error. The failed new Node remains recorded. Failed re-enrollment preserves the prior identity. The result uses id and enrolled, with failed_step on failure. The Node record carries the observed architecture.

Use `orbit_nats::machine` for signed orders, nonces and receipts, `orbit_nats::subjects` for canonical read, order, receipt and event names, and `orbit_nats::events` for committed record events. Preserve the PHP wire contract and the existing post-commit Reverb and NATS fanout for applicable record events. Admission and projection use the shared laravel-rust 0.1.2 runtime. Bind the execution owner before private material or effects. For queued work, use the saved owner for cancellation, budget expiry and late evidence even across route changes. Distinguish cancellation before dispatch from a request to stop work in flight. Expiry reports `operation.timed_out` and requests stop without treating an unobserved effect as complete. Retain the stock terminal projection, hold release and reconciliation rules.

## Planned comparison

node-add-existing-mac-peer-read-only. Use equivalent already-provisioned disposable Mac peers on the admitted WireGuard addresses with both required existing public keys. Compare ordinary keyed enrollment, exact observed architecture and host pin, then independently verify account, tunnel and key bytes did not change. Compare four proposed non-executor reads and zero signed calls on both legs, and record the automatic publication separately. No fixture provisioning occurs as part of this design. Native comparison pending.
