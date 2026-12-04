# Fleet reboot assessment

## Stock path

Manual Gateway-access POST may name Nodes and ignores the overnight window. The nightly job enforces 03:00–06:00 Europe/Amsterdam. Config, serving Node, membership and mutual exclusion with active release, rollout/automatic converge and reboot are checked before admission. Under the serving Node row and fleet_reboot:<serving Node> lock, PHP captures participant IDs, pinned SSH, hold, risk group, service responsibilities, drain budget and CI repositories. Visit managed Linux in risk/ID order, followed by the control path and the Swamp role. Stock root runs on Swamp; serial fleet-reboot-node children use drain, reboot and check plus optional CI recovery and unconditional Node reporting. Persist an attempted row before first SSH and retry only the initial reads. An unreachable held Node still fails.

The due marker has priority over hold: absent means not_due, with observed kernel. A due hold records the pre-boot ID, kernel, failed units and marker time, then defers for operator_hold. Outside-window deferral applies after hold. Unheld due Nodes may drain CI runners or Gateway scheduler/Horizon, mark drain_started before stops, and compensate only after that mark. Operations on affected task hosts can be refused, parked or deferred by the stock admission/drain policy. Ordinary reboot is a one-shot destructive transition; final readbacks require a new boot ID, expected kernel, cleared marker, no newly failed units, and role-specific active services. The Swamp Node instead installs the post-run reboot trigger and reports scheduled; the Gateway later tests the observer's uptime and alerts at 30 minutes if unconfirmed.

CI recovery runs only after a verified boot with stopped-runner evidence. The mint child copies scoped GitHub Actions write tokens to the per-Operation vault slot. The rerun stage limits recovery to failed, unchanged attempts active at freeze and records outcomes without failing the Node for API errors. Token expiry/revocation and the CI impact remain their existing owners' responsibility. Failure halts later host reads. The root projection distinguishes failed or unknown from a recorded halt, synthesizes missing rows in admission order, preserves the admitted hold, and raises reboot_halted and reboot_overdue after commit.

## Replacement and owners

Select only a manual explicit set of already-held enrolled ordinary Linux Nodes, excluding CI, task and control-path roles. Frozen holds make the complete selected root read-only even when a Node is due. PHP applies the same membership, ordering, replay, participant gate and maintenance lock. Bind owner and per-ordinal Node identity. Rust Gateway advances a durable serial child cursor, with no power, stop, SSH fallback or vault action. The next Node begins after the prior row commits, and failed/unknown handling follows the stock projection.

Use distinct signed reads only. Stock file.read can check marker presence only where its path contract admits the canonical file and returns the metadata needed. The host owner must supply a bounded marker stat with UTC mtime and authoritative absence, a kernel identity read for boot ID and running kernel, and a typed systemd failed-unit list. Send explicit paths/resources, budget and stable keys. Bind rows to the same live boot ID by reading it around the composite observation and retry only safe reads within a deadline. Match authenticated Node, action and step. Preserve exhausted/unreadable and unknown distinctions. A restart of the Gateway worker resumes the same owner without a new pass. Fleet owns classification and alerts. Host/systemd owns the primitives. Power, CI, Gateway Release and Swamp service owners retain the due/unheld drain, one-shot boot journal, external API and delayed confirmation paths. The selected owner cannot dispatch those steps.

## Phase 1 audit

Reviewed PHP, workflow and executor contracts at `f9f06d2cb1917ed750371897a5805e0af5b797fe`. ADR 0275 assigns signed orders, receipts, nonces and subject builders to `orbit-nats`. Stock PHP retains its wire-compatible engine bus and each selected root retains its bound owner through terminal settlement.

Use `machine.boot.read` for the boot ID and `machine.kernel.read` for the running release. Use `file.stat` for authoritative marker absence and UTC mtime, and `systemd.unit.failed_list` for a bounded set of failed units. #4473 fences a reboot by stable step reference across renewed deliveries; the approved held assessment issues no reboot or drain. Stop later reads on timeout/cancel and preserve stock unknown versus recorded halt reporting.

## Planned comparison · held-boot-assessment

Use equivalent disposable enrolled ordinary Linux fixtures with explicit administrative holds. Verify one known-present marker and one absent marker, initial boot IDs, kernel and unit invocation IDs. Make one explicit manual POST per owner with the same logical order, then poll both Operations. Assert deferred/operator_hold and not_due rows, marker-derived due time, public order, unchanged boot/unit identities and no drain/reboot orders. Compare native stock observations with candidate signed receipts. Always restore or remove case-owned state and independently confirm cleanup. The worker, public admission, and fixture driver remain pending. The live comparison is unrun.

## Source pin

Stock commit 0517c52bf0120bfbaa7bc8259ae76aa00abf86a4. See [Pins](pins.md) for admission, workflow, projection and reboot decisions.
