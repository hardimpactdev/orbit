# instance.wake

Compare a frozen non-nested web container whose last sleep used managed Rust power, with no pending server switch. The corresponding stock owner is PHP `InstanceWake`/`ExecutorWake`. With a producing freeze present, `forInstance` follows its owner across a config change. Without one it uses the power flag. The older wake-only toggle can select an unmanaged executor wake when there is no frozen sleep. A deferred switch newer than the last successful wake/start precedes both.

For unsigned power, ContainerResume applies to a stopped-record non-nested frozen target with the helper available. It writes the Node-agent request, reads the outcome within six seconds and conditionally ends the queued wake. Failure selects `operation-instance-wake` on that same row. Its 15 s queued safety net handles a lost worker. The ordinary Swamp branch performs a bounded start/resume phase, including web settle and server check, then reads `wake/result`. A silent resumed web target may require stop/boot, with the nested fleet restriction. The signed stopped handoff instead queues the existing wake for native boot, with a freshly signed relay order where required. Stock and candidate retain the successful-boot evidence as well as that first stopped receipt. The source chart’s production visit is target design.

A Conn launch calls the keyed deferred admission with its parent, request, trigger and `conn-launch:<id>:wake:<initial or retry id>`. The state slot `launch_children.wake_operation_id` points to the actual wake or start. A joined row belongs to its original owner. Waking can trigger Conn renewals, revocation cleanup and server-version projection after commit. These conditional hooks do not establish another wake child. A Caddy visit is a separate caller through RuntimeActivationsController.

The candidate uses one authenticated PHP-to-Rust admission round trip. Commit the selected owner, target lock where applicable and versioned Operation before dispatch. The PHP durable subscriber forwards the start and each stored receipt to that owner before acknowledging delivery. Rust signs for the exact Node, target, action, step identity, nonce and expiry. The Node verifies the order on ORDERS and waits for RECEIPTS storage before acknowledging it. Correlate Node, Operation/step, action, target and outstanding attempt before accepting output once. Journalled resends keep the step identity and use a fresh nonce. A core NATS signed read has a correlated direct reply instead of a stored receipt. Ledgers below choose durable step orders unless a direct read is named. Distinguish the caller’s polls, Node-local syscalls and SSH invocations from either class.

For a managed power order, SQL records issuance before publication. A send error can still have delivered the order. The stock six-second completion deadline starts reconciliation, not a second power action. A matching journal result settles the fence. An open record needs another observation. Only proven absence beyond the Node expiry permits not-accepted/publish-failed and unlock. Unreadable state ends interrupted with executor.result_unknown and retains the lock until a matching late receipt or proven absence. Preserve this distinction across NATS redelivery and Gateway restarts.

**Call accounting.** Stock managed frozen web resume uses one signed WebSocket order and one result. Candidate uses one durable NATS order, one stored receipt and two private worker deliveries. All restore, thaw, cgroup and readiness calls are local to the power implementation. A direct agent resume has a request and bounded outcome reads; full Swamp and the stopped handoff have different counts. Count each conditional boot order, retry, journal lookup, hook and proof poll from its actual trace.

**Capability boundary.** The spike power crate implements `wake`, `power_check=no_web|resume` and bounded web readiness. Eligibility also needs the actual power family enabled on the owning Node. No extra primitive is required for the frozen fixture. A complete Rust port needs the same-row boot composition and guest server switch where owed. A generic power wake accepts neither a boot plan nor drop-in/import inputs. Main still lacks a guest-targeted systemd manager reload. Open [#4444](https://github.com/hardimpactdev/orbit/pull/4444/commits/50ea4732a11b59939c7c4262ef1b96334ba35e69) sets selected keys on one Incus instance and covers only that part of a boot guard.

## One proposed native comparison

Freeze a healthy, non-nested development web container with the managed sleep path first. Check stopped in the runtime, frozen in Incus, marker present, a fixture file with a known digest and no deferred switch. Submit one authorized wake; require its own succeeded Operation, running runtime and correlated successful wake receipt. Check the same init identity survived, the marker disappeared, opened swap limits returned to baseline and trusted HTTPS served the expected bytes. Record prepared restore disposition and the actual pages/timings the executor supplied.

Use one native Swamp workflow with paired disposable fixtures and the same source, inputs and executor build. Swamp may execute the stock PHP workflow. On the candidate leg it arranges, invokes and observes. Rust owns admission, execution decisions, order signing, receipt handling and final projection. Capture the ordinary public responses, actual handler and bound worker, Operation/version/parent IDs, native job/step IDs, Node capability report and binary digest. Record distinct signed steps and every delivery, receipt, direct reply, repeat, observation and poll separately. Time both legs from the same caller event to the first public terminal observation with one clock and cadence. A final job verifies fixture cleanup on either outcome. This case is proposed and unrun.

## Raw sources and history

[Optimized raw chart](wake.mmd). The following Existing sources are unmodified at PHP/docs commit `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

| Existing source | Status at pin | Git blob |
|---|---|---|
| [docs/cli/instance/wake.mmd](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/docs/cli/instance/wake.mmd) | draft | `8378639e77b9273a92b03fd8e6b26418e0603afd` |

Earlier source pins in the history of this flow

- [docs/cli/instance/wake.mmd](https://github.com/hardimpactdev/orbit/blob/94d3dce7bfbbb75903a2c26be06035d03bd47940/docs/cli/instance/wake.mmd) at `94d3dce7bfbbb75903a2c26be06035d03bd47940`, blob `f4c37b5328e854b6215ad06a0fecd1bd8201bd3b` (draft).
- [docs/cli/instance/wake.mmd](https://github.com/hardimpactdev/orbit/blob/30c38e9b58a318b872df87e63c13a2fd3bf4d404/docs/cli/instance/wake.mmd) at `30c38e9b58a318b872df87e63c13a2fd3bf4d404`, blob `a9c27f65666ee673d8436eee6fb497149c1d8855` (draft).
- [docs/cli/instance/wake.mmd](https://github.com/hardimpactdev/orbit/blob/d47350342fa9df6901f030b1fc4eb84b7820c180/docs/cli/instance/wake.mmd) at `d47350342fa9df6901f030b1fc4eb84b7820c180`, blob `53c00cb0f8565b595156cbeef8d65ee005a7ef08` (draft).

Neither the pinned public file nor its traced predecessors acquire a review decision from this draft. The common inventory is [instance-review.md](../instance-review.md) at `b18b3ea16b43c90e869173f6111710377258dc62`. The isolated Beast 4225 branch is `t3/080b4dca`. The capability baseline is `2a8fecfcc3090e996cd60df88af48b29e6522399`. Upstream comparisons below use [main at 3aba384349](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f) and the cited PR heads, independently of the older local origin/main `589776b56b5e5853f1667364c08dfb16febde56b`. A Node still has to report each needed action and optional input.

## Trace anchors

- [apps/gateway/routes/api/instance-power.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/routes/api/instance-power.php)
- [apps/gateway/app/Http/Controllers/Api/InstancePowerController.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Http/Controllers/Api/InstancePowerController.php)
- [apps/gateway/app/Domain/InstancePower/direct-operations.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/InstancePower/direct-operations.php)
- [apps/gateway/app/Domain/Instances/Power/InstancePower.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/InstancePower.php)
- [apps/gateway/app/Domain/Instances/Power/ExecutorPowerIntent.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ExecutorPowerIntent.php)
- [apps/gateway/app/Domain/Instances/Power/ExecutorWake.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ExecutorWake.php)
- [apps/gateway/app/Domain/Instances/Power/ExecutorFence.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ExecutorFence.php)
- [apps/gateway/app/Domain/Instances/Power/InstanceWake.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/InstanceWake.php)
- [apps/gateway/app/Domain/Instances/Power/ContainerResume.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/ContainerResume.php)
- [apps/gateway/app/Http/Controllers/Api/RuntimeActivationsController.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Http/Controllers/Api/RuntimeActivationsController.php)
- [apps/gateway/extensions/conn/src/Domain/ConnLaunchInstances.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/extensions/conn/src/Domain/ConnLaunchInstances.php)
- [swamp/workflows/workflow-operation-instance-wake.yaml](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/swamp/workflows/workflow-operation-instance-wake.yaml)
- [apps/agent/crates/power/src/wake.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/power/src/wake.rs)
- [apps/agent/crates/executor-core/src/action.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/executor-core/src/action.rs)
- [apps/agent/crates/executor/src/bus.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/executor/src/bus.rs)
- [apps/gateway/app/Actions/Operations/StartOperationAction.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Actions/Operations/StartOperationAction.php)
- [apps/gateway/app/Domain/Operations/OperationStore.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Operations/OperationStore.php)
- [apps/gateway/app/Domain/Engine/EngineKinds.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Engine/EngineKinds.php)
