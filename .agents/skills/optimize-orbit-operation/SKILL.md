---
name: optimize-orbit-operation
description: Use when asked to reduce or reassess end-to-end latency of a public Orbit Operation, including a new Operation before release. Compare verified outcomes on isolated fleets and retain only reproducible improvements.
---

# Optimize one Orbit Operation

Start at the repository root with `AGENTS.orbit.md` and the Hard Invariants in `docs/design/architecture-charter.md`. Find previous trials by command, Operation kind and shared code path in Git history and linked evidence. Reuse a hypothesis only where its dependencies still match. For a new Operation, first establish a working, proven implementation as the control.

## Establish the contract and freeze the workload

1. Map the caller's HTTP method and route in `docs/openapi.json` or public MCP tool to its handler, Operation kind, Gateway job and agent action. Search with `rg -F '<kind>' crates docs/flows swamp/proof`. One command can start several kinds. Select the exact request within a named case and variant in `swamp/proof/<family>/<command>.cases.yaml`. Follow its `chart:` to `docs/flows/<chart>.mmd`. Distinguish prerequisite state from the target under test, such as a ready default Instance as setup and a fresh sleeping feature Instance as the target.
2. Derive expected effects from the contract independently of the implementation. For each affected branch, map chart steps to actual assertions, including what must remain unchanged. Check terminal result, durable state and live effects through a separate observation that would catch a false success. Assert stored state before any live read that can reconcile it. Probe the actual effect independently where feasible. Inspect failure, contention, retry and recovery paths. Case names, `covers` and route counts alone establish none of this. Challenge even a passing reference against the contract.
3. Resolve discrepancies before timing. Follow Orbit's discussion and chart-first stages for behavior changes. Fill gaps with permanent Swamp assertions and focused fault tests. Show that the same assertion rejects a plausible wrong result and accepts a valid control. Where order matters, put a disqualifying result after an apparent success. Run `python3 swamp/proof/runner/runner.py validate` and the full command via [proof-verify](../../../swamp/workflows/workflow-proof-verify.yaml) on a fan-out clone. Check for guarded setup steps first (see below). Require a passing control.
4. Pin the control SHA, case file digest, expanded inputs, setup, assertions, runner and observation method for both arms. Never weaken or edit the frozen workload to favor a candidate. If coverage changes, reprove and restart both arms.

## Choose the proof path

Use the [fan-out guide](../../../dev/fanout/README.md) on an authorized host. Verify exclusive disposable clone identity, inner targets and health before mutation. Never target the serving fleet, shared base or host firewall.

- **Reset-backed proof.** Keep `no_reset=false`. The [runner](../../../swamp/proof/runner/runner.py) restores the fixed `base` snapshot of inner guests and attached Instance pools before each batch. Cases within a batch can share state. After every restore, compare the running Gateway and agent executable hashes (`/proc/<pid>/exe` for current service PIDs) with the intended artifacts. Bind mounts can survive a restore or expose a different inode than the running process. Stop on mismatch, failed reset or uncertain isolation.
- **Diagnostic only.** `--no-reset` skips restores. Setup and mutations still run and history carries over. Verify starting state, cleanup and absence of pending work between batches. Disclose carryover and keep these results separate from reset-backed proof.
- **Prepared prerequisites.** For repeated isolated measurements with identical inputs, `runner.py job --snapshot <name>` can restore a prepared prerequisite. Skip reuse when testing its creation. `proof-verify` and `slice5` use `base`. Prepared runs cannot replace full proof. Restore guests and attached pool volumes together. Verify the seed, active roles and running hashes, check that prior effects are absent and create a fresh target each time. Plan cleanup for both arms before freezing. In a reused Project, remove only what the case created and preserve the Project and its prerequisite. [`project_fixture`](../../../swamp/proof/runner/steps.py) registers whole-Project cleanup only on creation (HTTP 201). Include preparation, verification and cleanup in any net savings.
- **Check what ran.** Record the actual case and batch file paths and digests (`--file`, `--batches` when supplied) and expanded inputs. A clean checkout can hide an untracked fixture with the same case ID. Compare the verdict's `file`, `snapshot` and `scope` with the intended run. Match selected cases and variants to executed `cases`, receipt `steps` and observations on the named target. Report setup failures (`unrun`) as unverified and executed assertion failures (`failed`, cause `assertion`) separately. A focused pass covers only what ran.
- **Guarded setup.** Ordinary `proof-verify` invokes `job`, which cannot authorize [`firewall_drift`](../../../swamp/proof/runner/step_ops/slice5.py) even on an `orbit-s5-proof-*` clone. Follow the [Slice 5 runbook](../../../swamp/proof/README.md#sharded-multi-host-runs-slice5). Resolve assignments with `slice5 --host <host> --plan`, then use the documented disposable clone and wrapper on the assigned host. Use `--suite family:command` only for a focused rerun. Never bypass guards. Preserve both verdicts and receipts. Report a guard refusal as blocked infrastructure, separate from an executed assertion failure. Neither counts as a pass.

## Trace and compare

- For independent timing samples, restore and replay setup or demonstrate equivalent starting state. Compare actual stored and live fixtures across arms, including rule contents, order, drift state and pending work. Discard mismatched pairs.
- Treat wall time after a recorded timestamp as an interval that can include scheduling, persistence and observation delays. Attribute cost only with correlated monotonic spans around the stage itself.
- Match build profile, toolchain, resources, topology, caller, data volume, concurrency, cache policy, warmups and instrumentation. Separate cold, warm, changed, repeat and failure distributions. Use fresh idempotency keys for independent starts where supported. Reserve key reuse for replay tests.
- Time with a monotonic clock from public submission through verified completion. Correlate by Operation ID. Record acceptance, terminal outcome and required independent verification separately. Separate operation latency from proof preparation and reset, readiness, observation and cleanup costs. Follow `docs/guides/follow-an-operation.mdx` for client polling. Bound observer lag with a deadline and short fallback interval for missed events. Measure actual lag and verification overhead separately. Treat differences within observation noise as unresolved. Use correlated internal spans to diagnose smaller differences. Never claim a win from earlier 202, deferred work or faster polling.
- Overlay each branch's trace on the Mermaid sequence diagram. Mark dispatch, queue waits, locks, durable writes, receipts, readbacks and joins. Check which outputs each successor consumes. Compare observed order and overlap with arrows and `par` branches using causal IDs and local durations across hosts. Investigate unexpected serialization and missing barriers. Count overlapping time once on the longest dependent path. `docs/flows/check.py` checks structure and generated data only. It cannot establish runtime ordering.
- Change one measured bottleneck at a time. Before changing ordering, correct the chart, run `python3 docs/flows/build.py && python3 docs/flows/check.py` and agree the dependencies. Parallelize only independent effects with explicit failure handling and a join before dependent work. Preserve admission, per-target exclusion, atomicity, error codes, durable recovery and deduplication after lost replies or redelivery. Check same-key replay and changed-input conflict against `crates/gateway/src/api/idempotency.rs`.

## Check the diff

Always scope checks with `python3 monorepo/check.py plan --worktree`. For changes to `docs/flows/*.mmd`, run:

```sh
python3 docs/flows/build.py
python3 docs/flows/check.py
python3 -m unittest discover -s docs/flows
node --test docs/flows/render_test.mjs tools/sequence-diagram/test/conn-site.test.mjs
python3 swamp/proof/runner/runner.py validate
```

Use `CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0` on 12 GiB feature instances. Run multi-test `orbit-gateway` suites with `RUST_TEST_THREADS=2`. Four unrelated `linux_placement::*` tests stalled at default concurrency. If `schedules/tests.rs` fails in the full `orbit-agent` binary suite on a feature instance, reproduce in a clean login shell first. Profiles can prepend Cargo or Orbit paths to `PATH`.

## Decide and hand back

Set the primary metric, minimum useful gain, tail and error limits, sample and time budget, and consecutive inconclusive trials that end the search before testing. Estimate noise with interleaved control/control runs. Alternate matched control/candidate pairs in balanced AB/BA order. Keep raw durations, order, errors and timeouts. Report counts, p50, p95 and paired differences with uncertainty per case. Treat sparse tails or gains within noise as inconclusive. Confirm a winner with a fresh run against the original control.

Reject correctness failures and regressions. A better median cannot override a breached tail limit. Revert only the trial's changes, restore the last proven binaries and fixture, and verify recovery. Stop at budget or plateau even without a winner. Before landing, compare current main with the pinned base for changes to code, proofs, chart, dependencies and fleet. On relevant drift, repeat coverage review, proofs and paired measurements against the updated control. Never pool revisions.

Ship winning code with focused tests, permanent proofs, accurate chart and generated data, corresponding docs and sanitized reproducible evidence. Coordinate Mintlify edits with the docs owner. Run targeted `dev/cargo.sh` checks per Orbit instructions and repeat full `proof-verify`. Record revisions, fixture, commands, trace comparison, distributions, proof results and rollback. Keep secrets out of arguments and artifacts.

For wins and rejected trials, link evidence to the mechanism, affected path, conditions, counterexample or cost, and what would justify retesting. Treat a result on one fleet or branch as a scoped hypothesis elsewhere.

After each merged optimization PR or completed measurement cycle, update the matching report in Orbit Documents under `reports/` before starting the next cycle. Update this skill at the same time only if a durable lesson or rule changed.

## Operation baseline and results · Orbit reports 03–05

Compare a fresh post-change sample with the 200 operations from 2026-12-17 10:22–15:33 UTC. Of 10,591 s spent on successful operations, `instance.deploy` accounted for 57.6%, `instance.replica` 23.0%, `node.converge` 8.0%, `instance.create` 2.9% and `instance.destroy` 2.0%.

Live results after merge (2026-12-17 20:11–22:23 UTC and 2026-12-18 00:18 UTC):

- **`instance.deploy`** — Median fell from 374.4 s to 36.4 s (about 10× faster). After #380 and `Main deploy ready`, 100% reported `"from": "published"`.
- **`instance.replica`** — Failures fell from 32.4% to 0% after #388. Live `phases` (#397) put 90–92% of wall time in `root_pull` (19.8–41.9 s) and `inner_pull` (35.4–65.0 s). `verify` took 0.4–0.5 s.

Find reports 03–05 in Orbit Documents under `reports/`. See the relevant operation notes below.

- **03 (doc 337)** — Nested fleet readiness and drift recovery.
- **04 (doc 338)** — Deploy gate, converge canary and NATS startup retry.
- **05 (doc 339)** — `instance.replica` coalescing and macOS VMPal `phases`.

## Firewall allow pilot · Orbit report 257

For `firewall-rule:create` diagnostics, verify enrollment and empty rule lists first. Setup includes offline recovery. The related list and destroy suites use guarded `firewall_drift` setup.

Use the case inputs in `swamp/proof/firewall-rule/create.cases.yaml`. Keep harnesses, logs, raw evidence and rejected patches private outside Git. Compare zero and 48 extra scoped TCP rules. Warm up each arm once per block, then retain four samples across each of six alternating AB/BA block pairs. Keep setup and deletes outside timing.

- **Fresh** — In `new-restricted-allow`, finish the broad deny first. Time the keyed allow POST through verified `applied`. Check the narrow exception precedes the deny.
- **Repeat** — Keep the deny. On another port precreate an allow, then change its label with a new key as in `repeat-allow-reuses-rule-and-updates-label`. Expect a new Operation, same rule ID, updated label and `rule_exists`.
- **Replay** — After verification, resend the identical key and payload. Expect the original Operation. Changed input under that key must conflict.

Check normalized input and terminal result, then GET stored rules without `live`. Require fresh drift timestamps and active, `in_sync` rules before the live list can repair drift via `read_and_record`. Separately probe peer TCP access before, during and after the exception (blocked, allowed, blocked). Distinguish mandatory agent table verification and atomic save from the Gateway's best-effort drift refresh.

The pilot rejected skipping identical rules file replacements. Repeat latency improved at the median but regressed in the tail, and equivalent durability remained unproven. Keep the required save.

## Firewall drift · Orbit report 259

Measure matching separately from persistence. For fresh allows at 500 total rules, indexed matching took 0.46 ms versus 1.11 ms for a scan (medians). The control spent a median of 101.48 ms awaiting drift updates. Verified p95 rose from 470.74 to 525.98 ms, exceeding the preset 10% limit. Reject the index for this trial. Noisy control/control runs preclude attributing the increase to indexing.

Before batching drift writes, check timestamp semantics, partial failures and how long other writers queue. When the second write failed, the first stayed committed and later timestamps stayed unchanged. The caller succeeded while the new rule’s drift status remained unverifiable.

## Nested fleet readiness and drift recovery · Orbit report 337

Inspect the wait trigger with timestamped journals before tuning pollers. In nested `instance.create` runs on `main`, a bimodal 5 s versus 25 s stall inside `fleet::converge` came from `crates/agent/src/observer/state.rs` skipping re-observation when watched file ctimes stayed unchanged during `KEEPALIVE` (25 s). On a traced boot, `orbit-proxy.service` came up 392 ms after the first observation, yet `drifted` stayed cached for 25.01 s because service startup did not touch watched ctimes. Tuning only `fleet.rs` backoff left the median at 32.53 s (`F` arm, 4 runs).

Pair capped source-side re-observation (`DriftBackoff`: 250 ms, 500 ms, 1 s, 2 s, 4 s, 8 s; 6 probes over 15.75 s) with consumer backoff (`ProbeBackoff`: 250 ms to 5 s, keeping exact 60 s Gateway and 175 s node-health cumulative sleep budgets and the 1 s `create.mmd` settling loop). Together they cut pooled `fleet::converge` median from 27.77 s to 4.01 s (−85.55%, p95 35.66 s to 5.08 s, 12/12 paired wins); an `observer/state.rs`-only arm was not benchmarked separately. Stop re-observing once the 6 probes finish so healthy and permanently drifted nodes keep steady-state 5 s stamp checks and 25 s keepalive unless the drift signature changes or a new order notifies `changed`. Keeping the sleep budget fixed increases read counts (17 vs 7 Gateway reads, 40 vs 36 node reads) if the inner Gateway hangs rather than refuses connections; `Budget` still bounds the phase.

On Shark offline CoW copies (`opt-fleet-ctrl` and `opt-fleet-cand`, matched 1-boot snapshots, strictly one active at a time), use separate ZFS clones instead of rolling back past a newer snapshot. Enforce `cpu_psi10` strictly pre-trial; do not fail post-trial on `cpu_psi10`, because fast finishes sit inside their own container boot's 10 s `avg10` window (check post-trial only for external contention such as active build processes or `load5`). Capture negative-check journals with `journalctl -b -o short-precise` instead of `-o cat` so pre-existing pre-NATS initial boot exits can be separated from new failures.

## Deploy gate, converge canary and NATS startup retry · Orbit report 338

Before investigating assets or pagination, check which runs `checks.rs` matches. Earlier `pull_request` or `merge_group` runs can share the push SHA. Give the push to `main` a distinct check name (`Main deploy ready` versus `Deployment gate inactive`) so skipped checks cannot match.

Before suspecting a lookup bug in `published.rs`, check the `builds-main` assets. `runtime.rs` already searches up to 200 first-parent commits newest first for each binary. Even with `Main deploy ready`, a single `"from": "build"` can occur when a newer push skips a binary its parent is still uploading.

In `roles/instances.rs`, `hold_preserving_activity` waits on `instance_lock::hold` across `instance.deploy`. Remeasure overlapping `node.converge` stalls after deploy gate changes before narrowing the lock scope.

Walk `Error::source()` before adding retries. `async-nats 0.53.0` wraps TLS handshake errors other than hostname errors as `ConnectErrorKind::Io`. Retry only transient causes such as `TimedOut` and `ConnectionRefused`.

## Replica coalescing and macOS VMPal phases · Orbit report 339

Check `phases` on Linux and macOS before changing code. Separate lock contention from container or VM work. Since #387 merged, VMPal emits `{state, seconds}` entries including `lock_wait` and omits skipped `home`, `checkout` and `project` phases.

Look for existing Gateway desired state such as `instances.seed_revision` before adding columns, queues or RPCs. In `db.rs` post-commit hooks, `locks.release(id)` releases `Holder::Operation` holds before follow-ups spawn. A `Holder::Claim` drops with the runner guard. Test both commit orders for the revision update and transfer completion. Check for lost wakeups and retry loops at equal revisions.

### Incus 7.0.2 ZFS/Btrfs replication rules

- Use local loopback `type: "migration", mode: "push", refresh: true` over the Unix socket. Repeated restore/prune cycles transferred about 2.6% of full-copy wire bytes. Local `type: "copy", refresh: true` rejects modified Btrfs-on-ZFS stages (`modified since most recent snapshot`) and erases ancestry on snapshot clones.
- Clone only named snapshots (`<base>/<snap>`, `volume_only: true`). Cloning the tip leaves `@copy-<uuid>` and blocks future refreshes. Never mount or read a Btrfs refresh base directly (`btrfs rescue zero-log`, `dataset is busy`).
- Native ZFS roots flush in the kernel on snapshot. Btrfs zvols with `zfs.block_mode=true` do not. Run `sync -f <mount>` inside the running container first. Since #407 merged, Orbit runs `sync -f /srv/inner-pool` before nested seed snapshots.
- For two-hop incremental ZFS refresh of nested `inner` volumes (merged #416), keep the current and previous paired `seed-*` snapshots by creation time. Source and staging need a common ZFS ancestor across deploys.
- Select persistent stages for cleanup with `NOT EXISTS (... enabled = 1 ...)`. Testing `enabled = 0` leaks stages after node deletion cascades or default instance swaps.
