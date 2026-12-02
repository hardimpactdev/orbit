# Schedule Run R2

[Canonical annotated chart](run.mmd) · [Shared runtime contract](runtime-design.md#run-a-private-command-on-one-host)

Draft on Beast 4225. The driver reviewed R1. The candidate selects an ordinary Node-owned Linux host and an active app-dev retained host checkout with certified non-root account and execution capability. A native candidate due fire uses the same execution and settlement. The stock authenticated POST is shared with CLI, MCP and the retained timer. [Stock Run admission](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Actions/Schedules/RunScheduleAction.php) · [Stock chart](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/docs/cli/schedule/run.mmd)

## Candidate lifecycle

- Persist one Rust Operation and fire. The host invocation ID uses ordinary keyed replay. The cron owner claims one automatic fire by UUID, epoch and UTC slot. Manual calls without a key each own a separate fire.
- Freeze placement and private command digest, recheck at execution, and send an authenticated Node-bound sealed stdin reference. Launch the fixed non-root Schedule service profile under systemd in the exact working directory, with stock login, timeout and journal attribution. The host handles one transient service. [Private input and typed executor steps](runtime-design.md#start-observe-and-settle)
- Match durable start and terminal evidence, preserve one public result and update the surviving Schedule. Lost receipts, cancellation and deadline use the same owner and exact invocation. The start plus final read has at least two signed order/receipt exchanges and zero runtime Swamp calls. Polling, recovery and retirement add exchanges.
- A persistent systemd timer can catch up on enable or boot. Its admission service reaches the same route with a new invocation ID. The candidate retained-enable claim depends on that path. [Persistent catch-up](runtime-design.md#persistent-timers-and-deferred-migration)
- A live migration with the stock owner binds the stock waiting flow first. The proposed Rust waiting seam pins the parent, skips on container cutover, re-admits the same fire on rollback and handles invalid final placement. Candidate waiting requires the typed terminal seam. Legacy AppProd helper, live-release and guest Run remain stock-selected.

## Planned comparison

Preserve **`run-from-retained-host-timer`**. On matched disposable Linux hosts and the selected app-dev checkout, install the exact stock Gateway-calling service and timer for the retained UUID. Use real systemd activation and actual `/run` admission with the invocation ID. Correlate that key, 202 Operation, one bounded command's journal marker and account/cwd/shell, terminal `ready=true`, latest-run success, unchanged desire and absence of the private test sentinel from transport history. Re-observe the same key and verify one execution. Observe either a controlled regular activation or a persistent catch-up with the same checks, and record which occurred. The current `/bin/true` fixture cannot establish the chain. PHP source counts include a vault put, workflow start, worker vault read and one SSH execution plus terminal notifications and history, with zero signed orders. Candidate capabilities and a correlation harness are required. The comparison remains planned.

## Chart validation

Scratch placement passed `bin/check-flows` and `bin/docs-flows`. The pinned Orbit renderer opened all 11 R2 step annotations and passed keyboard navigation.

## Review pins

R1 commit `c290a07a300a71b14efa264e2f8d97d2bc9ff80b`, chart blob `2796fc47f8f5aaf9b09b4f97d0bbf6d8f2b9774a`, brief blob `7fc6fb8333575fb8d832a5d959fc79b13a35ee92`, present at the exact R1 tip `9dae614fa17322b06c64690119ddbec17b376c39`. [R1 chart](https://github.com/hardimpactdev/orbit/blob/9dae614fa17322b06c64690119ddbec17b376c39/spikes/laravel-rust-queue/schedule-remaining/run.mmd) · [R1 brief](https://github.com/hardimpactdev/orbit/blob/9dae614fa17322b06c64690119ddbec17b376c39/spikes/laravel-rust-queue/schedule-remaining/run-review.md) · [Exact landed capability sources](runtime-design.md#capability-and-scope)
