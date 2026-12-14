---
name: optimize-orbit-operation
description: Use when asked to reduce or reassess end-to-end latency of a public Orbit Operation, including a new Operation before release. Compare verified outcomes on isolated fleets and retain only reproducible improvements.
---

# Optimize one Orbit Operation

Start at the repository root with `AGENTS.orbit.md` and the Hard Invariants in `docs/design/architecture-charter.md`. Find previous trials by command, Operation kind and shared code path in Git history and linked evidence. Reuse a hypothesis only where its dependencies still match. For a new Operation, first establish a working, proven implementation as the control.

## Establish the contract and freeze the workload

1. Map the caller's HTTP method and route in `docs/openapi.json` or public MCP tool to its handler, Operation kind, Gateway job and agent action. Search with `rg -F '<kind>' crates docs/flows swamp/proof`. One command can start several kinds. Select the exact request within a named case and variant in `swamp/proof/<family>/<command>.cases.yaml`. Follow its `chart:` to `docs/flows/<chart>.mmd`.
2. Derive expected effects from the contract independently of the implementation. For each affected branch, map chart steps to actual assertions, including what must remain unchanged. Check terminal result, durable state and live effects through a separate observation that would catch a false success. Assert stored state before any live read that can reconcile it. Probe the actual effect independently where feasible. Inspect failure, contention, retry and recovery paths. Case names, `covers` and route counts alone establish none of this.
3. Resolve discrepancies before timing. Follow Orbit's discussion and chart-first stages for behavior changes. Fill gaps with permanent Swamp assertions and focused fault tests. Demonstrate that a missing effect fails the check. Run `python3 swamp/proof/runner/runner.py validate` and the full command via `swamp/workflows/workflow-proof-verify.yaml` on a fan-out clone. Require a passing control.
4. Pin the control SHA, case file digest, expanded inputs, setup, assertions, runner and observation method for both arms. Never weaken or edit the frozen workload to favor a candidate. If coverage changes, reprove and restart both arms.

## Trace and compare

- Use `dev/fanout/README.md` and `dev/fanout/orbit-clone.sh` on an authorized host. Verify exclusive disposable clone identity, inner Gateway and Node targets, installed revisions and health before mutation. Default to proof resets. Restore the same clean snapshot and replay setup before each independent sample, preserving state within staged cases. Verify cleanup and absence of pending jobs. Stop on isolation or reset failure. Never target the serving fleet, shared base or host firewall.
- Match build profile, toolchain, resources, topology, caller, data volume, concurrency, cache policy, warmups and instrumentation. Separate cold, warm, changed, repeat and failure distributions. Use fresh idempotency keys for independent starts where supported. Reserve key reuse for replay tests.
- Time with a monotonic clock from public submission through verified completion. Correlate by Operation ID. Record acceptance, terminal outcome and required independent verification separately. Exclude fixture setup and teardown. Follow `docs/guides/follow-an-operation.mdx` for client polling. Bound observer lag with a deadline and short fallback interval for missed events. Measure actual lag and verification overhead separately. Treat differences within observation noise as unresolved. Use correlated internal spans to diagnose smaller differences. Never claim a win from earlier 202, deferred work or faster polling.
- Overlay each branch's trace on the Mermaid sequence diagram. Mark dispatch, queue waits, locks, durable writes, receipts, readbacks and joins. Check which outputs each successor consumes. Compare observed order and overlap with arrows and `par` branches using causal IDs and local durations across hosts. Investigate unexpected serialization and missing barriers. Count overlapping time once on the longest dependent path. `docs/flows/check.py` checks structure and generated data only. It cannot establish runtime ordering.
- Change one measured bottleneck at a time. Before changing ordering, correct the chart, run `python3 docs/flows/build.py && python3 docs/flows/check.py` and agree the dependencies. Parallelize only independent effects with explicit failure handling and a join before dependent work. Preserve admission, per-target exclusion, atomicity, error codes, durable recovery and deduplication after lost replies or redelivery. Check same-key replay and changed-input conflict against `crates/gateway/src/api/idempotency.rs`.

## Decide and hand back

Set the primary metric, minimum useful gain, tail and error limits, sample and time budget, and consecutive inconclusive trials that end the search before testing. Estimate noise with interleaved control/control runs. Alternate matched control/candidate pairs in balanced AB/BA order. Keep raw durations, order, errors and timeouts. Report counts, p50, p95 and paired differences with uncertainty per case. Treat sparse tails or gains within noise as inconclusive. Confirm a winner with a fresh run against the original control.

Reject correctness failures and regressions. A better median cannot override a breached tail limit. Revert only the trial's changes, restore the last proven binaries and fixture, and verify recovery. Stop at budget or plateau even without a winner. Before landing, compare current main with the pinned base for changes to code, proofs, chart, dependencies and fleet. On relevant drift, repeat coverage review, proofs and paired measurements against the updated control. Never pool revisions.

Ship winning code with focused tests, permanent proofs, accurate chart and generated data, corresponding docs and sanitized reproducible evidence. Coordinate Mintlify edits with the docs owner. Run targeted `dev/cargo.sh` checks per Orbit instructions and repeat full `proof-verify`. Record revisions, fixture, commands, trace comparison, distributions, proof results and rollback. Keep secrets out of arguments and artifacts.

For wins and rejected trials, link evidence to the mechanism, affected path, conditions, counterexample or cost, and what would justify retesting. Distill transferable findings into the relevant operation notes or this skill. Treat a result on one fleet or branch as a scoped hypothesis elsewhere.

## Firewall allow pilot · Orbit report 257

Run the direct Swamp job from the repository root on the isolated inner fleet:

```sh
python3 swamp/proof/runner/runner.py job firewall-rule:create --parallel 1 --evidence "$(mktemp -d)"
```

Append `--no-reset` only on an exclusive, disposable, already enrolled fleet after verifying targets, health, empty rule lists, no pending work and safe cleanup between batches. It skips batch snapshot restores. Setup and mutations still run, including offline recovery. History persists, so disclose carryover. This diagnostic run cannot replace a reset-backed `proof-verify`.

Use the case inputs in `swamp/proof/firewall-rule/create.cases.yaml`. Keep harnesses, logs, raw evidence and rejected patches private outside Git. Compare zero and 48 extra scoped TCP rules. Warm up each arm once per block, then retain four samples across each of six alternating AB/BA block pairs. Keep setup and deletes outside timing.

- **Fresh** — In `new-restricted-allow`, finish the broad deny first. Time the keyed allow POST through verified `applied`. Check the narrow exception precedes the deny.
- **Repeat** — Keep the deny. On another port precreate an allow, then change its label with a new key as in `repeat-allow-reuses-rule-and-updates-label`. Expect a new Operation, same rule ID, updated label and `rule_exists`.
- **Replay** — After verification, resend the identical key and payload. Expect the original Operation. Changed input under that key must conflict.

Check normalized input and terminal result, then GET stored rules without `live`. Require fresh drift timestamps and active, `in_sync` rules before the live list can repair drift via `read_and_record`. Separately probe peer TCP access before, during and after the exception (blocked, allowed, blocked). Distinguish mandatory agent table verification and atomic save from the Gateway's best-effort drift refresh.

The pilot tested avoiding a rules file replacement on identical content. With 24 samples per arm per case and size, 50-rule repeats improved verified p50 from 96.03 to 85.46 ms but worsened p95 from 138.76 to 170.18 ms. **Rejected** against the 10% tail limit. Six paired blocks give sparse tails. Fresh paired 95% block bootstrap intervals included zero at both sizes. The pilot used WAL notifications with a 1 ms fallback and retained history. It established neither a reliable fresh gain nor equivalent durability. Keep the required save.
