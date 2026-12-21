---
name: optimize-orbit-operation
description: Use when asked to reduce or reassess end-to-end latency of a public Orbit operation, including a new operation before release. Compare verified outcomes on isolated fleets and retain only reproducible improvements.
---

# Optimize one Orbit operation

Start at the repository root with `AGENTS.orbit.md` and the Hard Invariants in `docs/design/architecture-charter.md`. Find previous trials by command, operation kind and shared code path in Git history and linked evidence. Reuse a hypothesis only where its dependencies still match. For a new operation, first establish a working, proven implementation as the control.

## Establish the contract and freeze the workload

1. Map the caller's HTTP endpoint (method and route) in `docs/openapi.json` or public MCP tool to its handler, operation kind, Gateway job and agent action. Search with `rg -F '<kind>' crates docs/flows swamp/proof`. One command can start several kinds. Select the exact request within a named case and variant in `swamp/proof/<family>/<command>.cases.yaml`. Follow its `chart:` to `docs/flows/<chart>.mmd`. Distinguish prerequisite state from the target under test, such as a ready default instance as setup and a fresh sleeping feature instance as the target.
2. Derive expected effects from the contract independently of the implementation. For each affected branch, map chart steps to actual assertions, including what must remain unchanged. Check terminal result, durable state and live effects through a separate observation that would catch a false success. Assert stored state before any live read that can reconcile it. Probe the actual effect independently where feasible. Inspect failure, contention, retry and recovery paths. Case names, `covers` and route counts alone establish none of this. Challenge even a passing reference against the contract.
3. Resolve discrepancies before timing. Follow Orbit's discussion and chart-first stages for behavior changes. Fill gaps with permanent Swamp assertions and focused fault tests. Show that the same assertion rejects a plausible wrong result and accepts a valid control. Where order matters, put a disqualifying result after an apparent success. Run `python3 swamp/proof/runner/runner.py validate` and the full command via [proof-verify](../../../swamp/workflows/workflow-proof-verify.yaml) on a fan-out clone. Check for guarded setup steps first (see below). Require a passing control.
4. Pin the control SHA, case file digest, expanded inputs, setup, assertions, runner and observation method for both arms. Never weaken or edit the frozen workload to favor a candidate. If coverage changes, reprove and restart both arms.

## Choose the proof path

Use the [fan-out guide](../../../dev/fanout/README.md) on an authorized host. Verify exclusive disposable clone identity, inner targets and health before mutation. Never target the serving fleet, shared base or host firewall.

- **Reset-backed proof.** Keep `no_reset=false`. The [runner](../../../swamp/proof/runner/runner.py) restores the fixed `base` snapshot of inner guests and attached instance pools before each batch. Cases within a batch can share state. After every restore, compare the running Gateway and agent executable hashes (`/proc/<pid>/exe` for current service PIDs) with the intended artifacts. Bind mounts can survive a restore or expose a different inode than the running process. Stop on mismatch, failed reset or uncertain isolation.
- **Diagnostic only.** `--no-reset` skips restores. Setup and mutations still run and history carries over. Verify starting state, cleanup and absence of pending work between batches. Disclose carryover and keep these results separate from reset-backed proof.
- **Prepared prerequisites.** For repeated isolated measurements with identical inputs, `runner.py job --snapshot <name>` can restore a prepared prerequisite. Skip reuse when testing its creation. `proof-verify` and `slice5` use `base`. Prepared runs cannot replace full proof. Restore guests and attached pool volumes together. Verify the seed, active roles and running hashes, check that prior effects are absent and create a fresh target each time. Plan cleanup for both arms before freezing. In a reused Project, remove only what the case created and preserve the Project and its prerequisite. [`project_fixture`](../../../swamp/proof/runner/steps.py) registers whole-Project cleanup only on creation (HTTP 201). Include preparation, verification and cleanup in any net savings.
- **Check what ran.** Record the actual case and batch file paths and digests (`--file`, `--batches` when supplied) and expanded inputs. A clean checkout can hide an untracked fixture with the same case ID. Compare the verdict's `file`, `snapshot` and `scope` with the intended run. Match selected cases and variants to executed `cases`, receipt `steps` and observations on the named target. Report setup failures (`unrun`) as unverified and executed assertion failures (`failed`, cause `assertion`) separately. A focused pass covers only what ran.
- **Guarded setup.** Ordinary `proof-verify` invokes `job`, which cannot authorize [`firewall_drift`](../../../swamp/proof/runner/step_ops/slice5.py) even on an `orbit-s5-proof-*` clone. Follow the [Slice 5 runbook](../../../swamp/proof/README.md#sharded-multi-host-runs-slice5). Resolve assignments with `slice5 --host <host> --plan`, then use the documented disposable clone and wrapper on the assigned host. Use `--suite family:command` only for a focused rerun. Never bypass guards. Preserve both verdicts and receipts. Report a guard refusal as blocked infrastructure, separate from an executed assertion failure. Neither counts as a pass.

## Trace and compare

- For independent timing samples, restore and replay setup or demonstrate equivalent starting state. Compare actual stored and live fixtures across arms, including rule contents, order, drift state and pending work. Discard mismatched pairs.
- Treat wall time after a recorded timestamp as an interval that can include scheduling, persistence and observation delays. Attribute cost only with correlated monotonic spans around the stage itself.
- For live attribution, emit concise `tracing::info!` summaries or structured receipt `phases`. Production `orbit-agent` defaults to `INFO` with `RUST_LOG` unset (`beast`, `shark`, `nick`, 19 Dec 2026). `tracing::debug!` is invisible there.
- Match build profile, toolchain, resources, topology, caller, data volume, concurrency, cache policy, warmups and instrumentation. Separate cold, warm, changed, repeat and failure distributions. Use fresh idempotency keys for independent starts where supported. Reserve key reuse for replay tests.
- Time with a monotonic clock from public submission through verified completion. Correlate by operation ID. Record acceptance, terminal outcome and required independent verification separately. Separate operation latency from proof preparation and reset, readiness, observation and cleanup costs. Follow `docs/guides/follow-an-operation.mdx` for client polling. Bound observer lag with a deadline and short fallback interval for missed events. Measure actual lag and verification overhead separately. Treat differences within observation noise as unresolved. Use correlated internal spans to diagnose smaller differences. Never claim a win from earlier 202, deferred work or faster polling.
- Overlay each branch's trace on the Mermaid sequence diagram. Mark dispatch, queue waits, locks, durable writes, receipts, readbacks and joins. Check which outputs each successor consumes. Compare observed order and overlap with arrows and `par` branches using causal IDs and local durations across hosts. Investigate unexpected serialization and missing barriers. Count overlapping time once on the longest dependent path. `docs/flows/check.py` checks structure and generated data only. It cannot establish runtime ordering.
- Change one measured bottleneck at a time. Before changing ordering, correct the chart, run `python3 docs/flows/build.py && python3 docs/flows/check.py` and agree the dependencies. Parallelize only independent effects with explicit failure handling and a join before dependent work. Preserve admission, per-target exclusion, atomicity, error codes, durable recovery and deduplication after lost replies or redelivery. Check same-key replay and changed-input conflict against `crates/gateway/src/api/idempotency.rs`.

## Check the diff

Always scope checks with `python3 monorepo/check.py plan --worktree`. Never edit `tools/ci-plan/surfaces.py` or `monorepo/test_check.py` unless explicitly in scope. For changes to `docs/flows/*.mmd`, run:

```sh
python3 docs/flows/build.py
python3 docs/flows/check.py
python3 -m unittest discover -s docs/flows
node --test docs/flows/render_test.mjs tools/sequence-diagram/test/conn-site.test.mjs
python3 swamp/proof/runner/runner.py validate
```

Run Rust benchmarks on Shark with `CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0`. Use `CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0` on 12 GiB feature instances. Run multi-test `orbit-gateway` suites with `RUST_TEST_THREADS=2`. Four unrelated `linux_placement::*` tests stalled at default concurrency. If `schedules/tests.rs` fails in the full `orbit-agent` binary suite on a feature instance, reproduce in a clean login shell first. Profiles can prepend Cargo or Orbit paths to `PATH`.

## Decide and hand back

Set the primary metric, minimum useful gain, tail and error limits, sample and time budget, and consecutive inconclusive trials that end the search before testing. Estimate noise with interleaved control/control runs. Alternate matched control/candidate pairs in balanced AB/BA order. Keep raw durations, order, errors and timeouts. Report counts, p50, p95 and paired differences with uncertainty per case. Treat sparse tails or gains within noise as inconclusive. Confirm a winner with a fresh run against the original control.

Reject correctness failures and regressions. A better median cannot override a breached tail limit. Revert only the trial's changes, restore the last proven binaries and fixture, and verify recovery. Stop at budget or plateau even without a winner. Before landing, compare current main with the pinned base for changes to code, proofs, chart, dependencies and fleet. On relevant drift, repeat coverage review, proofs and paired measurements against the updated control. Never pool revisions.

Ship winning code with focused tests, permanent proofs, accurate chart and generated data, corresponding docs and sanitized reproducible evidence. Coordinate Mintlify edits with the docs owner. Run targeted `dev/cargo.sh` checks per Orbit instructions and repeat full `proof-verify`. Record revisions, fixture, commands, trace comparison, distributions, proof results and rollback. Keep secrets out of arguments and artifacts.

For wins and rejected trials, link evidence to the mechanism, affected path, conditions, counterexample or cost, and what would justify retesting. Treat a result on one fleet or branch as a scoped hypothesis elsewhere.

After each merged optimization PR or completed measurement cycle, update the matching report in Orbit Documents under `reports/` before starting the next cycle. Update this skill at the same time only if a durable lesson or rule changed.

## Live baselines and practical floors · 21 Dec 2026

The 52 prior PRs include 49 optimization and reliability PRs across four waves and 3 skill syncs (#645, #731, #773).

- **Wave 1** — 25 through #600 (Orbit report 339).
- **Wave 2** — 6 (#651, #652, #667, #668, #725, #726).
- **Wave 3** — 7 (#741, #742, #749, #751, #752, #761, #764).
- **Wave 4** — 11 shipped or green (#775, #778, #779, #780, #781, #782, #783, #785, #786, #790, #793).

Remeasure on the target fleet.

- **Core Rust `tasks.check`** (live task 793 after #761) — 850–882 s → 141.0 s. `orbit / test` 572.6 s → 90.7 s, live NATS 219.9 s → 5.3 s, `gateway-inventory` 41.4 s → 28.0 s.
- **Fleet `node.converge`** — Median ~10 s, full 8-node agent upgrade 64.4 s. 100% `ok` after 6/6 `tool.agent_update_busy` failures.

Revisit these practical floors only if policy or hardware changes.

| Operation | Wall time | Dominant work or constraint |
| --- | --- | --- |
| `instance.create` | Linux ~14–18 s, macOS ~36 s | Incus copy and systemd on Linux. VM start and guest checkout on macOS. |
| `instance.destroy` | 0.4–5.6 s | — |
| `instance.replica` | ~31–33 s | Root and inner pulls |
| `instance.deploy` | ~13–23 s | Nested fleet and seed |
| `cluster.*` active DNS transitions that require grace | ~31.7 s | `DNS_TTL + 1` (31 s) and 0.7 s of work |
| `gateway.release` | ~17–23 s | Backup, swap and 3 s proof |
| `macos.app_sign` | ~4.5–22 s | Apple codesign and verification |
| `macos.polar_release` | ~37 s | iPhone delivery |

## Wave 4 lessons

Fable 5.2 and Astra 6.3 audited the first 40 PRs (Waves 1–3 plus #645 and #731). The floor audit also covered less frequent operations.

- **Deploy gate** (PR #775) — Match `runtime.rs` in `tools/main_deploy_ready.py`. Check planner support before passing `--releases-only` to skip cold `cargo metadata` on cacheless CI runners. Check the 900 s deadline inside the loop and bound each subprocess by the remaining time.
- **Pending wakes** (PR #778) — In `ext-tasks` (`merged.rs`, `wake.rs`), coalesce duplicate automatic `tasks.complete` operations under the task lock while a safety wake is pending. This eliminated the 0.8 s burst of `tasks.instance_waking` failures (38/54 live operations). Keep the manual 409 and unsaved-work guard.
- **Guest deadlines** (PR #779) — On `conn.session_hold` failure, report the redacted subcommand and exit code or signal. Share one 25 s deadline across CLI and revocation HTTP calls in `macos/vmpal/guest.rs` and `conn_guest.rs` to fit 30 s redelivery and the Gateway’s 60 s timeout.
- **Planner tests** (PR #780) — In `tools/ci-plan/test_*.py`, cache parsed workflow YAML and compiled GitHub expressions. Deep-copy workflows per test. Shark ran the same suite in 25.31 s, down from 48.37 s (1.91× faster, 373 passed, 75 skipped).
- **Package selection** (PR #781) — In `monorepo/check.py`, pass `CONN_SERVER_PACKAGES` from `sel.conn_jobs()` to `conn/apps/server/tools/check.sh --group rust`. A warm single-crate check on Shark fell from 160.99 to 43.32 s (73.1% faster). Keep the default profile. `CARGO_PROFILE_DEV_DEBUG=0` raised fresh-target time from 204.28 to 211.61 s.
- **Task publication** (PR #782) — In `gateway-projects/src/github/git_push.rs`, fetch the pinned base with `--depth=1`. If staging or `git push --dry-run` fails, retry once with full history before the single push. Across 12 matched pairs on Orbit’s 3,755-commit history, median local Git time fell from 5.84 to 2.51 s (2.32× faster, no persistent cache).
- **Busy agent swaps** (PR #783) — In `gateway_release/automation/fleet.rs`, retry `ActiveOrders` 20 times at 60 s intervals. Reserve 30, 60 and 120 s for `ReplicaTransfer`. Shorten the admission grace in `agent/executor/bus.rs` from 30 to 3 s so 8–10 min `tasks.check` runs neither pause releases nor repeatedly block new orders for 30 s.
- **Conn Server receipts** (PR #785) — Write optional `CONN_CHECK_TIMINGS_FILE` JSONL with pure Bash escaping in `conn/apps/server/tools/check-lib.sh`. In `monorepo/check.py`, expand the task receipt (#742) with `clippy`, `test`, `gateway-api` and `release tools` timings. Fall back to the parent step for missing, invalid or incomplete data. Cap display at 64 steps and count failures by command.
- **Replica deadlines** (PR #786) — Overlap only inner staging with `root_pull`. Open the inner Incus migration and relay after root `Finish`. The Incus 7.0.2 source WebSocket deadline (30 s) expires before Orbit’s relay window (90 s). Serialize cleanup per `(node, generation)`. Isolate database errors and drain sibling deletions before retrying so each keeps its stage claim.
- **Terminal receipts** (PR #790) — In `agent-tools/agent_install/`, try each terminal `tool.update` write up to 3 times, 100 ms apart. On exhaustion retain the plan and recover it at startup even without a `Swapping` record. In `agent/observer/mod.rs`, poll pending installs every 250 ms for up to 15 s after startup. Send one immediate terminal heartbeat to save up to ~5 s with no steady-state overhead.
- **Fleet helpers** (PR #793) — On trusted `hardimpactdev/orbit` `main` deploys, batch the SHA-256, non-symlink and `0:0:755` checks in `agent/executor/instance/fleet.rs`. Atomically replace each mismatched helper in `/usr/local/sbin/` (`fanout-fleet`, `orbit-runtime-refresh`) as `root:root` with mode `0755`. Unchanged deploys need no extra container execs.

## Wave 3 lessons

- **Busy reasons** (PR #741, `944b3298c7`) — If orders outlast the drain deadline, report `BusyReason::ActiveOrders` through the existing install record and heartbeat. Apply the retry budget for that reason (#783).
- **Check receipts** (PR #742, `6ac1601d90`) — Time each `tasks.check` step before tuning Clippy or compilation. Honoring `ORBIT_CHECK_REPORT_PATH` fixed `report: null` on Linux `orbit` checks. Read bounded per-step `seconds` from the redacted `OperationOutput`.
- **Gateway inventory** (PR #749, `939c0830f9`) — Collect callers and non-calls in one pass with `validate_with_non_calls`. Cache scans only for read-only checkouts (39.8 to 30.6 s on Shark, 41.4 to 29.3 s live).
- **Cargo features** (PR #751, `68d5d86707`) — A smaller `cargo test -p` set can change feature unification and recompile 24–40 crates (119–138 s). For live NATS, reuse the `orbit / test` package list plus any extra `nats_packages` (0.5 s warm build, zero recompiles). Run with `--test-threads=4` (5.4 s on smaller suites).
- **Compiler flags** — Measure with the same cache first. Under `sccache`, `CARGO_PROFILE_TEST_DEBUG=0` added 2.3 s (207.9 versus 205.6 s).
- **SQLite fixtures** (PR #752, `d95ee4072c`) — Profile before tuning parallelism. Per-test `.refresh_database()` migrations on `sqlite::memory:` took 94.1% of CPU (2,866 s in kernel space). Under `#[cfg(test)]`, migrate once, cache a `VACUUM INTO` snapshot in `OnceLock<Vec<u8>>` and give each test a private WAL database copy under a `0700` directory. The 1,047 `orbit-gateway` tests ran in 48.54 s, down from 422.55 s (8.7× faster, 41 fewer lines).
- **Shared fixtures** (PR #761, `d4839dc6f5`) — Applying the same pattern in `gateway-core::testing` and `ext-tasks` cut test time from 77.2 to 25.4 s for four core siblings (3×) and from 157.4 to 87.8 s across all 13 affected crates (−69.6 s).
- **Idle timeouts** (PR #764, `40a63eccfd`) — Preserve the failure under test. Use `tokio::time::pause()` around deadlines in `conn-mcp` and `conn-preview`. In `conn-provider-claude`, keep the pre-init error stream open through retry and let only teardown exit early. Removing three 8–20 s waits cut test time from 49.4 to 23.0 s (−26.4 s, +15/−4 test lines).

## Wave 2 lessons

- **Live attribution** (PRs #651, #725) — Use instance phase timings to spot duplicate fleet probes. Check the installed `/usr/local/sbin/fanout-fleet` in each nested outer container before crediting a change. Outside trusted `main` deploys (#793), refresh stale helpers via `tooling_push` or a base image rebuild.
- **macOS restarts** (PR #652) — A `WatchPaths` reload just before Orbit’s `kickstart -k` can trigger consecutive restarts. The default 10 s `launchd` throttle (`ThrottleInterval`) can cost 14–16 s. Use `launchctl bootout` for both agents, reset state while stopped, then `bootstrap` and `kickstart` without `-k`. Inside `vmpal exec`, use `home=${HOME:-$(cd ~ && pwd)}` because an unset `$HOME` aborts under `set -u`.
- **Independent work** (PRs #667, #668) — Fetch published Gateway and Agent binaries concurrently with `fetch_many` and `join_all`. During `seed`, stop `app-dev` and `app-prod` in parallel before stopping `gateway`. Start `gateway` first, then start both siblings in parallel. Preserve rollback on partial failure.
- **First heartbeat** (PR #668) — Record each node’s UTC cutoff between `stop` and `start`. A cutoff taken after restart can miss the immediate heartbeat and add a full 5 s `HEARTBEAT_INTERVAL_SECS`.
- **Readiness** (PRs #668, #725) — Probe early with capped backoff during startup settling and health checks. Preserve the full deadline and cumulative sleep budget. Check each node's Gateway-reported health (online, roles active, healthy) before hashing `/proc/$MainPID/exe`, and check `/gateway/status` after every binary matches. Verify every binary afresh on the passing round. Reuse a staged SHA-256 digest only when `stat` on pinned file descriptors confirms matching device and inode.
- **Release selection** (PR #726) — In the isolated `python3 -I -B` bootstrap, check `<base>:tools/ci-plan/plan.py` for the exact `RELEASES_ONLY_FLAG` declaration without spawning a subprocess. Pass `--releases-only` when supported. Run the full planner for older commits. Keep `releases=` byte-identical to full output and never duplicate the path allowlist in Rust.

## Firewall allow pilot · Orbit report 257

For `firewall-rule:create` diagnostics, verify enrollment and empty rule lists first. Setup includes offline recovery. The related list and destroy suites use guarded `firewall_drift` setup.

Use the case inputs in `swamp/proof/firewall-rule/create.cases.yaml`. Keep harnesses, logs, raw evidence and rejected patches private outside Git. Compare zero and 48 extra scoped TCP rules. Warm up each arm once per block, then retain four samples across each of six alternating AB/BA block pairs. Keep setup and deletes outside timing.

- **Fresh** — In `new-restricted-allow`, finish the broad deny first. Time the keyed allow POST through verified `applied`. Check the narrow exception precedes the deny.
- **Repeat** — Keep the deny. On another port precreate an allow, then change its label with a new key as in `repeat-allow-reuses-rule-and-updates-label`. Expect a new operation, same rule ID, updated label and `rule_exists`.
- **Replay** — After verification, resend the identical key and payload. Expect the original operation. Changed input under that key must conflict.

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

Keep binary readiness in `Main deploy ready` alone (#461). `Required checks` also gates Station, Polar, Chromium and signing. Honor `builds-main: false` in `publishing.json` and ignore unrelated release targets such as `orbit-dns`. Search 200 first-parent commits and wait up to 15 min for in-flight ancestor CI runs. This avoids local builds on test or docs commits (338 s on the nested default instance).

When `app-dev` is slow with only `changed: ['caddy load']`, check for an instance lock held by create, deploy or sleep. On isolated `app-dev` hosts, use nonblocking `try_hold_preserving_activity` in maintenance passes and post-runtime Conn reconciliation (#472). Persist deferred maintenance as drift. Retain it on real failures. Clear it after repair or deletion, or when the instance is frozen, transitioning or stopped in a nested Project.

Walk `Error::source()` before adding retries. `async-nats 0.53.0` wraps TLS handshake errors other than hostname errors as `ConnectErrorKind::Io`. Retry only transient causes such as `TimedOut` and `ConnectionRefused`.

## Create, deploy and replication · Orbit report 339

Check `phases` on Linux and macOS before changing code. Separate lock contention from container or VM work. Since #387 merged, VMPal emits `{state, seconds}` entries including `lock_wait` and omits skipped `home`, `checkout` and `project` phases.

- **Linux seed selection** (#459) — For restricted Linux task instances, the Gateway sets `base_branch: None` to start at the copied seed’s HEAD only when the default instance tracks the Project default branch, enables `auto_deploy`, names a nonblank `merge_check` and has a valid `seed_commit` with matching `seed_snapshot` (`seed-<commit>`).
- **Linux replica creates** (#598) — Record runtime selection config once. Let mandatory pre-boot `rebind::rewrite()` publish `node_bound_files()` once.
- **macOS VMPal** — Prepare the host Git bare mirror and bundle during VM boot. Use RAII scratch directories and join preparation before rollback (#494). Batch `home` and `model` into one `vmpal cp` and one `vmpal exec` (8.1–27.7 s to 0.3–1.5 s, #511). Split `start_conn` so guest `checkout` runs between `restart_conn` and `verify_conn_ready`. Keep VMPal CLI calls serial (#576).
- **Nested fleet deploy** (#600) — In `orbit-runtime-refresh`, compare both staged digests and running `/proc/<pid>/exe` before restarting `nats-server` or `orbit-gateway`. Matching files alone can hide an interrupted publish. In `fanout-fleet.py`, cache `agent_of(GATEWAY)` and skip redundant work on healthy, already-joined nodes. Preserve `settle()` and all repair paths.

### Replica coalescing and relay cleanup

Look for existing Gateway desired state such as `instances.seed_revision` before adding columns, queues or RPCs. In `db.rs` post-commit hooks, `locks.release(id)` releases `Holder::Operation` holds before follow-ups spawn. A `Holder::Claim` drops with the runner guard. Test both commit orders for the revision update and transfer completion. Check for lost wakeups and retry loops at equal revisions.

In replica `Step::Finish` (#469), always wait for source `finish_migration` before `relay::close`. On Close or EOF, drain the reverse WebSocket direction with a bounded timeout. Propagate `e.detail` from `Local::finish_migration`, which maps errors to fixed categories. Never log raw Incus `err` text. It can contain WebSocket secrets. Incus 7.0.2 retains finished operations for about 5 s. In `api.rs`, `wait_result()` maps HTTP 404 to `incus.operation_gone`.

### Incus 7.0.2 ZFS/Btrfs replication rules

- Use local loopback `type: "migration", mode: "push", refresh: true` over the Unix socket. Repeated restore/prune cycles transferred about 2.6% of full-copy wire bytes. Local `type: "copy", refresh: true` rejects modified Btrfs-on-ZFS stages (`modified since most recent snapshot`) and erases ancestry on snapshot clones.
- Clone only named snapshots (`<base>/<snap>`, `volume_only: true`). Cloning the tip leaves `@copy-<uuid>` and blocks future refreshes. Never mount or read a Btrfs refresh base directly (`btrfs rescue zero-log`, `dataset is busy`).
- Native ZFS roots flush in the kernel on snapshot. Btrfs zvols with `zfs.block_mode=true` do not. Run `sync -f <mount>` inside the running container first. Since #407 merged, Orbit runs `sync -f /srv/inner-pool` before nested seed snapshots.
- Keep the newest 5 paired `seed-*` snapshots by creation time on nested default instances (2 on ordinary default instances). Pass the optional `inner_base_snapshot` hint on inner `ZfsRefresh` offers to find a common ancestor across deploys. Keep the strict 2-snapshot limit on stage and wire (PRs #416, #493).
- Forward negotiated `inner_transfer` on `Part::Container` offers. Under the instance lock, Source still validates inner snapshot identity. Skip cloning and snapshotting `inner-<gen>` for `ZfsRefresh`. Stage it lazily on snapshot fallback (#512, `root_offer` fell from 6.5–15.2 s to 0.8–2.1 s).
- Serialize `migrate_volume` refreshes per live volume on Source. Never run simultaneous `volume_offer` calls on one source stage. Both races reproducibly fail with `fsfreeze --freeze ...: Device or resource busy` (`opt-pr3-lab`). A failed refresh can erase the destination’s previous snapshot.
- Scope relays, waiters and firewall grants by `(Uuid, Part)` (#580). During rolling upgrades, check `Offer::stage_inner` before sending `Step::StageInner` (#786). Keep mixed-version transfers sequential. See `proto/replica.rs`, `agent/executor/instance/replica/` and `gateway-instances/src/operations/replicas.rs`.
- Keep the persistent root stage only on the destination (#431). Refresh from one snapshot with explicit `architecture`, `instance_only: true, refresh: true`, then clone the snapshot explicitly. Incus negotiates `RSYNC` (size and mtime, as in `release/split.rs`) and preserves hard links, UID/GID, xattrs, ACLs, capabilities and `user.orbit.*` config. Refresh removes prior stage snapshots automatically. ZFS retains `@deleted-<uuid>` for active clones.
- Name root stages `replica-stage-<id>-<12-hex-src>-build`. Include the source node digest in destination stage names to avoid collisions when a default instance moves. End scratch and stage container names in `-build` so non-nested `node.converge` skips file pushes (`roles/instances.rs`).
- Select stale stages with `NOT EXISTS (... enabled = 1 ...)`. Include `AND r.source=json_extract(g.plan,'$.source')` inside the subquery so moves release old stages. Testing `enabled = 0` leaks stages after node deletion cascades or default instance swaps.
