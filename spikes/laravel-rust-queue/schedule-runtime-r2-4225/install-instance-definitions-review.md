# Install Instance Schedule definitions R2

[Canonical annotated chart](install-instance-definitions.mmd) · [Shared installer contract](runtime-design.md#the-registered-definition-installer)

Draft on Beast 4225. The driver reviewed R1. Select the actual registered `ScheduleInstanceOperation::execute` wrapper for a qualified internal lifecycle caller. The stock call-site audit found no ordinary caller of this method. The proof fixture must invoke this exact entry. Ordinary clone uses `capture` and `input` along with its own parent terminal fan-out. The wrapper's selection does not apply to clone. [Stock wrapper and projection](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/apps/gateway/app/Domain/Schedules/ScheduleInstanceOperation.php) · [Stock chart](https://github.com/hardimpactdev/orbit/blob/0517c52bf0120bfbaa7bc8259ae76aa00abf86a4/docs/cli/schedule/install-instance-definitions.mmd)

## Candidate lifecycle

- Preview the capture and all members under the admitted Instance lock. For the selected non-container AppProd host checkout, carry over the stock capture marker, source links, collision checks and disabled desire. Persist UUID order, exact Node/placement and per-member public unit digests in one parent. Empty eligible input settles record-only. Refuse an over-limit list before capture effects.
- For each retained member, guard and install the two named 0644 root-owned unit files, reload the system manager, converge loaded/inactive/disabled via strict ensure, clean the two obsolete files and verify exact files and final active/enabled readback. The landed host primitives need guarded absence and a manager reload capability. [Paths, typed steps and verification](runtime-design.md#host-unit-step-contract)
- Require matched receipts for every member before one parent success and the stock all-member projection. Hashed plan inputs, dependencies and retry state belong to that parent. One member failure applies the wrapper's terminal mapping, retaining effects that earlier receipts confirmed.
- The selected disabled host member never fires during installation. A later host timer activation or release is a separate lifecycle decision. Active disabled native cron copies take no host step. The live-release variant can stage a parent-keyed private plan whose shape the stock fixed child does not accept. Keep it outside selection and keep clone on its own owner. No candidate wrapper step calls Swamp.

## Planned comparison

Preserve **`install-one-retained-instance-definition`**. On a disposable eligible legacy AppProd host with an observed runtime account and no selected release, create a production systemd-calendar definition and invoke the real internal wrapper. Require one parent Operation, one linked disabled copied Schedule, terminal `ready=true`, canonical unit contents/mode/ownership, loaded inactive and disabled timer, absent obsolete paths, no private command in the units, no Schedule command vault copy and no automatic run. In PHP observe one Swamp root and one child with 11 expanded Node-facing tasks and zero signed orders. The candidate uses four pre-reads, two file ensures, one reload, one timer ensure, two guarded unlinks and five final reads per member, for 15 planned signed exchanges on the complete unbatched path. A loaded installed timer plus its on-disk files must verify before parent settlement. A wrapper invocation harness and exact eligible fixture remain required. The comparison remains planned.

## Chart validation

Scratch placement passed `bin/check-flows` and `bin/docs-flows`. The pinned Orbit renderer opened all 11 R2 step annotations and passed keyboard navigation.

## Review pins

R1 commit and exact R1 tip `9dae614fa17322b06c64690119ddbec17b376c39`, chart blob `847ae24d9c5dad284c808b76a99eb1366577acd2`, brief blob `859bad6e45e76f0780b9c193980e456800bd8322`. [R1 chart](https://github.com/hardimpactdev/orbit/blob/9dae614fa17322b06c64690119ddbec17b376c39/spikes/laravel-rust-queue/schedule-remaining/install-instance-definitions.mmd) · [R1 brief](https://github.com/hardimpactdev/orbit/blob/9dae614fa17322b06c64690119ddbec17b376c39/spikes/laravel-rust-queue/schedule-remaining/install-instance-definitions-review.md) · [Exact landed capability sources](runtime-design.md#capability-and-scope)
