# instance.sleep

## Phase 2 integration at 86b4fb28ed

The manually admitted Sleep worker is registered for `instance.sleep`. Admission requires PHP to retain the manual power guards, call `/api/v1/private/instance-power/sleep/admit` over a private socket, and atomically bind the versioned Operation, `instance:<id>` hold, `input.rust_sleep`, and one pending `sleep` engine step. The Gateway must publish the start after commit and recover a lost publication for the same row. The stock `InstanceSleep::admit` still binds and dispatches through `ExecutorWake`.

The PHP durable consumer must preserve the authenticated `Nats-Msg-Id` separately from the line. The shared Rust worker must resolve the kind from the line's Operation identity and pass Sleep a `{message_id, line}` envelope. A correlated terminal line with a missing header leaves the delivery unsettled. The merged consumer passes only the line and node.

The checked journal lookup must read the issued `<id>:sleep` attempt, the Node clock and retention evidence. Before it delivers the deadline, PHP can record the answer in `state.engine.sleep_journal` under the Operation writer, with the issued `nonce`, the current step `due_ms`, and `state` set to `open`, `absent`, `unknown`, or `receipt` with its `line`. A stale or missing observation leaves an interrupted Operation holding the fence for another lookup. The merged deadline handler forwards only the Operation ID and subject.

The existing isolated stock proof exercises the public PHP admission on its pinned revision. The paired run also needs those Gateway hooks and a private NATS executor in the same fixture. Keep the paired verdict pending until both legs settle from their own signed receipts and the observer verifies the same host effects and teardown.

## Phase 1 audit at f9f06d2cb1 (#4490)

Delegated scope is manual managed signed Sleep on one running routed AppDev guest. Fleet cancellation and pre-lock Conn activity remain PHP admission behavior. The archived PHP/Reverb versus Rust/NATS run is historical evidence for this scope. The pinned PHP completion treats a success without a Sleep outcome as executor.sleep_receipt_missing and records Stopped for an incomplete freeze even when the Operation fails.

For the proposed Rust leg use ADR 0275 and the typed `orbit_nats::machine` and `orbit_nats::subjects` APIs. Durable orders and receipts use ORDERS and RECEIPTS; signed reads with direct replies have their own correlation and no stored execution receipt. PHP keeps its wire and projection contract at this pin. Historical links and counts below describe their named baselines.

The ordinary case freezes a running development container on its owning app-dev Node. A published Route already recognizes the asleep marker. The signed power family is enabled. Stock PHP registers `operation-instance-sleep` and also implements managed direct sleep. With signed power disabled the worker runs one Ansible `prepared_sleep` phase, reads `sleep/result` and cleans its run folder. The source chart’s planned AppProd sleep is outside the PHP development admission.

A manual call, the hibernator’s `ContainerIdleSweep` (idle window, no wake/deploy/HTTP or agent activity), and Conn cancellation have different authority. Conn’s restoration calls `ConnLaunchInstances::restoreWake` under the launch parent and `conn-launch:<id>:restore-wake:<previous sleep id or initial>`. Under the Instance lock it rechecks the cancelled but open launch, Node, Project, matching owned and unshared wake, previous restoration, other launch use and continuing idleness. The manual case has no parent or child. `t3_turn` is no_server, idle for a sweep with a server, or not_checked for a manual call with a server.

The candidate uses one authenticated PHP-to-Rust admission round trip. Commit the selected owner, target lock where applicable and versioned Operation before dispatch. The PHP durable subscriber forwards the start and each stored receipt to that owner before acknowledging delivery. Rust signs for the exact Node, target, action, step identity, nonce and expiry. The Node verifies the order on ORDERS and waits for RECEIPTS storage before acknowledging it. Correlate Node, Operation/step, action, target and outstanding attempt before accepting output once. Journalled resends keep the step identity and use a fresh nonce. A core NATS signed read has a correlated direct reply instead of a stored receipt. Ledgers below choose durable step orders unless a direct read is named. Distinguish the caller’s polls, Node-local syscalls and SSH invocations from either class.

For a managed power order, SQL records issuance before publication. A send error can still have delivered the order. The stock six-second completion deadline starts reconciliation, not a second power action. A matching journal result settles the fence. An open record needs another observation. Only proven absence beyond the Node expiry permits not-accepted/publish-failed and unlock. Unreadable state ends interrupted with executor.result_unknown and retains the lock until a matching late receipt or proven absence. Preserve this distinction across NATS redelivery and Gateway restarts.

**Call accounting.** Stock managed happy path sends one signed WebSocket order and receives one executor result. Candidate sends one durable NATS sleep order and receives one correlated stored result, with one private start and one private receipt delivery. Caddy check, marker, capture, reclaim and residual reads are executor-local in both. The independent proof reads, public polls, optional thread index and exceptional journal reads have separate counters. The unsigned stock workflow instead has one placed sleep phase and zero signed orders.

**Capability boundary.** Spike `power/src/lib.rs::{require_sleep_route,capture_sleep,swap_full}` and the power dispatch in executor implement the route gate, 32 MiB threshold and nested exception. The receiver reports `sleep` under the enabled power family, with no separate prepared-sleep feature. No new host action is needed for the selected branch. Rust ingress, issuer, durable fence reconciliation and projection still need integration. Upstream main retains the power contract. Open [#4459](https://github.com/hardimpactdev/orbit/pull/4459/commits/bc6cf57f8c37146f4e4491931ffc15fb4b4fc6e1) proposes a cgroup-member observation. It neither hibernates the Instance nor supplies its measured outcome.

## One proposed native comparison

Start each isolated fixture running with a small resident working set, available swap, an already-published gated site, a readable T3 server, and no active task or Process Operation. Record the running PID/start identity and absent marker. Submit one ordinary sleep and await its own success. Require `sleep=frozen`, runtime stopped, `t3_turn=not_checked`, the reported plan status and a matching executor receipt. Read Incus Frozen and the same init identity, the marker on the Node and the residual bound independently. Inspect the loaded Caddy matcher without visiting the sleeping site. A visit would initiate a wake.

Use one native Swamp workflow with paired disposable fixtures and the same source, inputs and executor build. Swamp may execute the stock PHP workflow. On the candidate leg it arranges, invokes and observes. Rust owns admission, execution decisions, order signing, receipt handling and final projection. Capture the ordinary public responses, actual handler and bound worker, Operation/version/parent IDs, native job/step IDs, Node capability report and binary digest. Record distinct signed steps and every delivery, receipt, direct reply, repeat, observation and poll separately. Time both legs from the same caller event to the first public terminal observation with one clock and cadence. A final job verifies fixture cleanup on either outcome. This case is proposed and unrun.

## Raw sources and history

[Optimized raw chart](sleep.mmd). The following Existing sources are unmodified at PHP/docs commit `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

| Existing source | Status at pin | Git blob |
|---|---|---|
| [docs/cli/instance/sleep.mmd](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/docs/cli/instance/sleep.mmd) | draft | `dfcca8c6be983e8dcf881a67e4cce3a0bdd5e3ad` |

Earlier source pins in the history of this flow

- [docs/cli/instance/sleep.mmd](https://github.com/hardimpactdev/orbit/blob/94d3dce7bfbbb75903a2c26be06035d03bd47940/docs/cli/instance/sleep.mmd) at `94d3dce7bfbbb75903a2c26be06035d03bd47940`, blob `2171994877dd3deb486136739374f2c6d66fd836` (draft).
- [docs/cli/instance/sleep.mmd](https://github.com/hardimpactdev/orbit/blob/73abbbf3d4e9991619846d8cbb5bcbb7da55a7cd/docs/cli/instance/sleep.mmd) at `73abbbf3d4e9991619846d8cbb5bcbb7da55a7cd`, blob `15dcbfe8acaf507534adacede079c076b407056a` (draft).
- [docs/cli/instance/sleep.mmd](https://github.com/hardimpactdev/orbit/blob/30c38e9b58a318b872df87e63c13a2fd3bf4d404/docs/cli/instance/sleep.mmd) at `30c38e9b58a318b872df87e63c13a2fd3bf4d404`, blob `ae2ec3a6889f712f940a233f8b1cea345fa49771` (draft).

Neither the pinned public file nor its traced predecessors acquire a review decision from this draft. The common inventory is [instance-review.md](../instance-review.md) at `b18b3ea16b43c90e869173f6111710377258dc62`. The isolated Beast 4225 branch is `t3/080b4dca`. The capability baseline is `2a8fecfcc3090e996cd60df88af48b29e6522399`. Upstream comparisons below use [main at 3aba384349](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f) and the cited PR heads, independently of the older local origin/main `589776b56b5e5853f1667364c08dfb16febde56b`. A Node still has to report each needed action and optional input.

## Trace anchors

- [apps/gateway/routes/api/instance-power.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/routes/api/instance-power.php)
- [apps/gateway/app/Http/Controllers/Api/InstancePowerController.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Http/Controllers/Api/InstancePowerController.php)
- [apps/gateway/app/Domain/InstancePower/direct-operations.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/InstancePower/direct-operations.php)
- [apps/gateway/app/Domain/Instances/Power/InstancePower.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/InstancePower.php)
- [apps/gateway/app/Domain/Instances/Power/ExecutorPowerIntent.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ExecutorPowerIntent.php)
- [apps/gateway/app/Domain/Instances/Power/ExecutorWake.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ExecutorWake.php)
- [apps/gateway/app/Domain/Instances/Power/ExecutorFence.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ExecutorFence.php)
- [apps/gateway/app/Domain/Instances/Power/InstanceSleep.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/InstanceSleep.php)
- [apps/gateway/app/Domain/Instances/Power/ContainerIdleSweep.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ContainerIdleSweep.php)
- [apps/gateway/extensions/conn/src/Domain/ConnLaunchInstances.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/extensions/conn/src/Domain/ConnLaunchInstances.php)
- [swamp/workflows/workflow-operation-instance-sleep.yaml](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/swamp/workflows/workflow-operation-instance-sleep.yaml)
- [apps/agent/crates/power/src/lib.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/power/src/lib.rs)
- [apps/agent/crates/executor-core/src/action.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/executor-core/src/action.rs)
- [apps/agent/crates/executor/src/bus.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/executor/src/bus.rs)
- [apps/gateway/app/Actions/Operations/StartOperationAction.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Actions/Operations/StartOperationAction.php)
- [apps/gateway/app/Domain/Operations/OperationStore.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Operations/OperationStore.php)
- [apps/gateway/app/Domain/Engine/EngineKinds.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Engine/EngineKinds.php)
