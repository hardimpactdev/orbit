# Node SSH access convergence R1 review

Design only. Add precisely one managed public key to a steady-state managed Linux account and prove a new pinned SSH session from the existing identity holder. [Optimized chart](node-ssh-access-converge.mmd)

## Phase 1 source review

Stock reference is `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The transport contract is ADR 0275 and #4490 at `f9f06d2cb1917ed750371897a5805e0af5b797fe` on the migration base. The earlier pins below identify the historical design and fixture.

Stock consults only the latest queued, running or succeeded Operation for the intent digest. Succeeded reuse requires ssh_access_ready=true. Generic whole-line ensure and #4455/#4465 guest line edits do not implement public-key type/body equivalence for one host authorized_keys entry. The fresh login is an authenticated control-holder capability. The footprint digest is internal.

## Existing and source pins

PHP and docs use source `e41b21770bcdcebab1299b8476b61246484a48c5`. The reviewed Existing chart and pinned PHP differ on successful digest reuse. Preserve PHP's current replay behavior for the comparison.

| Source | Blob |
| --- | --- |
| [docs/cli/node/ssh-access-converge.mmd](../../../docs/cli/node/ssh-access-converge.mmd) | `3a2f68811843cb5ed381ef26a006545da1944488` |
| [docs/reference/node-bootstrap-native.md](../../../docs/reference/node-bootstrap-native.md) | `3887034a908e31b11c262d89af5a07e93f577a07` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodeFootprintsController.php](../../../apps/gateway/app/Http/Controllers/Api/NodeFootprintsController.php) | `57b471d951948d951870630e0af354b1f7c113e0` |
| [apps/gateway/app/Actions/Nodes/AdmitNodeSshAccessAction.php](../../../apps/gateway/app/Actions/Nodes/AdmitNodeSshAccessAction.php) | `54e9803e892aebaf27cc36fcaa3be11c7ced948a` |
| [apps/gateway/app/Infrastructure/Swamp/SwampSshExecutionInput.php](../../../apps/gateway/app/Infrastructure/Swamp/SwampSshExecutionInput.php) | `1c4d220183d8175dce0ebcf66b42ebab28d72261` |
| [apps/gateway/app/Domain/Nodes/NodeSshAccessProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeSshAccessProjection.php) | `1c431fb71836c6e697c2ada545c7b06415e5cda2` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [swamp/workflows/workflow-operation-node-ssh-access-converge.yaml](../../../swamp/workflows/workflow-operation-node-ssh-access-converge.yaml) | `5118948daee4111e66aae3c27bc329597178fd89` |

## Admission, execution and retirement

The stock action row-locks the Node during intent and matching digest lookup, then admits with no explicit lock_key. The chart introduces a cross-owner account-file hold as an eligibility prerequisite. Protect it against role changes and other authorized_keys writers. Do not recast enrollment's initial trust as convergence. The pinned action reuses completed success only with ssh_access_ready=true. Its public result is that boolean, while the digest resides in NodeFootprint.

Generic file.line.ensure is a landed whole-line/marker contract at 7f8e4326fc. Key type/body equivalence and exact append semantics with preserved unmanaged bytes require a dedicated resource primitive or proved equivalent. No admitted action at PHP source e41b21770b covers both that write and a fresh authenticated SSH check. Keep the existing identity with the Swamp role owner and use a narrow authenticated control request for login. Runtime selection remains disabled until both gaps are resolved.

The PHP Linux write performs one cfgmgmt authorized_key action per key and a new SSH exec after it. macOS uses the dscl path and has no candidate proof. The selected cardinality is one key, one signed order/receipt plus one non-executor login. Preserve Swamp-owned queued, failed, cancelled and reconciled runs through retirement. Publication readiness requires returned login evidence even for a no-change append.

## Planned comparison

ssh-access-preserves-operator-line. On equivalent already-provisioned disposable non-root Linux accounts with pinned control login, retain an unmanaged fixture line and the stock single recorded role key. Take an independent bytes and mode snapshot and verify pinned login. Submit a fresh authorized empty POST per owner, poll, and compare the public ready result, footprint digest, full unmanaged bytes and a new independent identity-only connection. Plan one native write plus login versus one signed order/receipt plus login. Remove fixture-only material in cleanup. Native comparison pending.
