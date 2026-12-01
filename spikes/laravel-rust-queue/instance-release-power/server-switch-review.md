# instance.server_switch

The ordinary switch changes the server for one running T3 container while preserving its threads. `InstanceServerSwitchController` returns 202 for both a live switch and an immediately successful deferred one. A stopped runtime at admission needs no Node work; a runtime observed Running at admission but Stopped at execution gets the file through the stopped Incus file API, then reports deferred. A newer deferred switch forces a full wake to apply the drop-in and restart/import before the usual server check.

Stock uses `operation-instance-server-switch`, a single Ansible switch phase and `switch/result` selector. The phase reads the actual container, evaluates `templates/t3-service-processes.j2`, probes the binary as agent, installs the file, daemon-reloads, restarts and reads the descriptor. Failure after writing follows the observed unit configuration and records conn. No reverse conn-to-t3 path is admitted.

The candidate uses one authenticated PHP-to-Rust admission round trip. Commit the selected owner, target lock where applicable and versioned Operation before dispatch. The PHP durable subscriber forwards the start and each stored receipt to that owner before acknowledging delivery. Rust signs for the exact Node, target, action, step identity, nonce and expiry. The Node verifies the order on ORDERS and waits for RECEIPTS storage before acknowledging it. Correlate Node, Operation/step, action, target and outstanding attempt before accepting output once. Journalled resends keep the step identity and use a fresh nonce. A core NATS signed read has a correlated direct reply instead of a stored receipt. Ledgers below choose durable step orders unless a direct read is named. Distinguish the caller’s polls, Node-local syscalls and SSH invocations from either class.

**Call accounting.** Stock has one placed switch phase, run-folder input/result/cleanup and zero signed orders. For the proposed running case with the drop-in directory already present and descriptor ready at the first probe: one container state read, one guest process inventory, one contract version read, one drop-in file write, one guest manager reload, one guest restart (including its internal run-identity reads) and one HTTP probe. Seven candidate orders/receipts, plus one start and seven receipt forwards. Count directory ensure if needed, further descriptor reads and redeliveries separately. PHP’s agent activity preflight can make its own requests. Deferred-at-admission has zero worker deliveries or orders; late Stopped requires state and actual file work.

**Capability boundary.** Spike has guest `file.ensure`, `systemd.unit.read_at`, `systemd.unit.restart_at` and `http.probe.at`/`http.probe.body`. The missing inputs are a guest service process-tree observation with MainPID, terminal and command classification, a bounded pinned-program contract-version read as agent, and a guest manager reload. The Process installer’s manager gap applies here with the additional guest selector. Main now implements `systemd.manager.ensure_files`, but `ManagerInput` in host/src/unit.rs has reloaded, budget_ms and optional files, with no at. Open [#4459](https://github.com/hardimpactdev/orbit/pull/4459/commits/bc6cf57f8c37146f4e4491931ffc15fb4b4fc6e1) proposes cgroup.busy.read, tcp.listen.read and user.tty.read. Its cgroup member boolean cannot classify the regular T3 server process versus an active turn/terminal inside this guest. The separate Process restart parity input expect_invocation cannot be combined with at in unit_once.rs. Use the plain guest restart with its own attempt journal and bind the import deadline independently of each HTTP attempt.

## One proposed native comparison

Prepare a running T3 container with a known idle thread, a readable agent source, no held work and the pinned Conn binary available. Record thread identity, T3 runtime and initial descriptor. Call the ordinary server-switch route once. Require succeeded, `switch=switched`, `container_server=conn` and the matching nonempty version. Independently inspect the guest drop-in owner/mode/content, active t3.service, the served descriptor and imported original thread identity. Check the runtime and projected Conn version agree without creating another switch.

Use one native Swamp workflow with paired disposable fixtures and the same source, inputs and executor build. Swamp may execute the stock PHP workflow. On the candidate leg it arranges, invokes and observes. Rust owns admission, execution decisions, order signing, receipt handling and final projection. Capture the ordinary public responses, actual handler and bound worker, Operation/version/parent IDs, native job/step IDs, Node capability report and binary digest. Record distinct signed steps and every delivery, receipt, direct reply, repeat, observation and poll separately. Time both legs from the same caller event to the first public terminal observation with one clock and cadence. A final job verifies fixture cleanup on either outcome. This case is proposed and unrun.

## Raw sources and history

[Optimized raw chart](server-switch.mmd). The following Existing sources are unmodified at PHP/docs commit `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

| Existing source | Status at pin | Git blob |
|---|---|---|
| [docs/cli/instance/server-switch.mmd](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/docs/cli/instance/server-switch.mmd) | draft | `19774b9a7d137cccd791abab8960b72802ad8e02` |

Earlier source pins in the history of this flow

- [docs/cli/instance/server-switch.mmd](https://github.com/hardimpactdev/orbit/blob/500076ddaed6aca868cecb72bb7fe316c69e976b/docs/cli/instance/server-switch.mmd) at `500076ddaed6aca868cecb72bb7fe316c69e976b`, blob `19774b9a7d137cccd791abab8960b72802ad8e02` (draft).

Neither the pinned public file nor its traced predecessors acquire a review decision from this draft. The common inventory is [instance-review.md](../instance-review.md) at `b18b3ea16b43c90e869173f6111710377258dc62`. The isolated Beast 4225 branch is `t3/080b4dca`. The capability baseline is `2a8fecfcc3090e996cd60df88af48b29e6522399`. Upstream comparisons below use [main at 3aba384349](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f) and the cited PR heads, independently of the older local origin/main `589776b56b5e5853f1667364c08dfb16febde56b`. A Node still has to report each needed action and optional input.

## Trace anchors

- [apps/gateway/routes/api/instance-power.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/routes/api/instance-power.php)
- [apps/gateway/app/Http/Controllers/Api/InstanceServerSwitchController.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Http/Controllers/Api/InstanceServerSwitchController.php)
- [apps/gateway/app/Domain/InstancePower/direct-operations.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/InstancePower/direct-operations.php)
- [apps/gateway/app/Domain/Instances/InstanceServerSwitch.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/InstanceServerSwitch.php)
- [apps/gateway/app/Domain/Instances/ContainerServer.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/ContainerServer.php)
- [apps/gateway/app/Domain/Instances/Power/InstanceWake.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Instances/Power/InstanceWake.php)
- [swamp/workflows/workflow-operation-instance-server-switch.yaml](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/swamp/workflows/workflow-operation-instance-server-switch.yaml)
- [swamp/ansible/instance-server-switch.yml](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/swamp/ansible/instance-server-switch.yml)
- [swamp/ansible/templates/t3-service-processes.j2](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/swamp/ansible/templates/t3-service-processes.j2)
- [apps/agent/crates/host/src/file.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/host/src/file.rs)
- [apps/agent/crates/host/src/unit.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/host/src/unit.rs)
- [apps/agent/crates/host/src/probe.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/host/src/probe.rs)
- [apps/agent/crates/executor-core/src/action.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/executor-core/src/action.rs)
- [apps/agent/crates/executor/src/bus.rs](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/agent/crates/executor/src/bus.rs)
- [apps/gateway/app/Actions/Operations/StartOperationAction.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Actions/Operations/StartOperationAction.php)
- [apps/gateway/app/Domain/Operations/OperationStore.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Operations/OperationStore.php)
- [apps/gateway/app/Domain/Engine/EngineKinds.php](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Engine/EngineKinds.php)
