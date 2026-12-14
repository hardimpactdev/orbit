---
name: optimize-orbit-operation
description: Use when asked to reduce or reassess end-to-end latency of a public Orbit Operation, including a new Operation before release. Compare verified outcomes on isolated fleets and retain only reproducible improvements.
---

# Optimize one Orbit Operation

Start at the repository root with `AGENTS.orbit.md` and the Hard Invariants in `docs/design/architecture-charter.md`. Find previous trials by command, Operation kind and shared code path in Git history and linked evidence. Reuse a hypothesis only where its dependencies still match. For a new Operation, first establish a working, proven implementation as the control.

## Establish the contract and freeze the workload

1. Map the caller's HTTP method and route in `docs/openapi.json` or public MCP tool to its handler, Operation kind, Gateway job and agent action. Search with `rg -F '<kind>' crates docs/flows swamp/proof`. One command can start several kinds. Select the exact request within a named case and variant in `swamp/proof/<family>/<command>.cases.yaml`. Follow its `chart:` to `docs/flows/<chart>.mmd`.
2. Derive expected effects from the contract independently of the implementation. For each affected branch, map chart steps to actual assertions, including what must remain unchanged. Check terminal result, durable state and live effects through a separate observation that would catch a false success. Check that the observation itself cannot repair or mask the defect. Inspect failure, contention, retry and recovery paths. Case names, `covers` and route counts alone establish none of this.
3. Resolve discrepancies before timing. Follow Orbit's discussion and chart-first stages for behavior changes. Fill gaps with permanent Swamp assertions and focused fault tests. Demonstrate that a missing effect fails the check. Run `python3 swamp/proof/runner/runner.py validate` and the full command via `swamp/workflows/workflow-proof-verify.yaml` on a fan-out clone. Require a passing control.
4. Pin the control SHA, case file digest, expanded inputs, setup, assertions, runner and observation method for both arms. Never weaken or edit the frozen workload to favor a candidate. If coverage changes, reprove and restart both arms.

## Trace and compare

- Use `dev/fanout/README.md` and `dev/fanout/orbit-clone.sh` on an authorized host. Verify exclusive disposable clone identity, inner Gateway and Node targets, installed revisions and health before mutation. Keep proof reset enabled. Restore the same clean snapshot and replay setup before each independent sample, preserving state within staged cases. Verify cleanup and absence of pending jobs. Stop on isolation or reset failure. Never target the serving fleet, shared base or host firewall.
- Match build profile, toolchain, resources, topology, caller, data volume, concurrency, cache policy, warmups and instrumentation. Separate cold, warm, changed, repeat and failure distributions. Use fresh idempotency keys for independent starts where supported. Reserve key reuse for replay tests.
- Time with a monotonic clock from public submission through verified completion. Correlate by Operation ID. Record acceptance, terminal outcome and required independent verification separately. Exclude fixture setup and teardown. Follow `docs/guides/follow-an-operation.mdx` for client polling. Report polling resolution and verification overhead. Use correlated internal spans to diagnose smaller differences. Never claim a win from earlier 202, deferred work or faster polling.
- Overlay each branch's trace on the Mermaid sequence diagram. Mark dispatch, queue waits, locks, durable writes, receipts, readbacks and joins. Check which outputs each successor consumes. Compare observed order and overlap with arrows and `par` branches using causal IDs and local durations across hosts. Investigate unexpected serialization and missing barriers. Count overlapping time once on the longest dependent path. `docs/flows/check.py` checks structure and generated data only. It cannot establish runtime ordering.
- Change one measured bottleneck at a time. Before changing ordering, correct the chart, run `python3 docs/flows/build.py && python3 docs/flows/check.py` and agree the dependencies. Parallelize only independent effects with explicit failure handling and a join before dependent work. Preserve admission, per-target exclusion, atomicity, error codes, durable recovery and deduplication after lost replies or redelivery. Check same-key replay and changed-input conflict against `crates/gateway/src/api/idempotency.rs`.

## Decide and hand back

Set the primary metric, minimum useful gain, tail and error limits, sample and time budget, and consecutive inconclusive trials that end the search before testing. Estimate noise with interleaved control/control runs. Alternate matched control/candidate pairs in balanced AB/BA order. Keep raw durations, order, errors and timeouts. Report counts, p50, p95 and paired differences with uncertainty per case. Treat sparse tails or gains within noise as inconclusive. Confirm a winner with a fresh run against the original control.

Reject correctness failures, regressions and gains below the agreed bar. Revert only the trial's changes, restore the last proven binaries and fixture, and verify recovery. Stop at budget or plateau even without a winner. Before landing, compare current main with the pinned base for changes to code, proofs, chart, dependencies and fleet. On relevant drift, repeat coverage review, proofs and paired measurements against the updated control. Never pool revisions.

Ship winning code with focused tests, permanent proofs, accurate chart and generated data, corresponding docs and sanitized reproducible evidence. Coordinate Mintlify edits with the docs owner. Run targeted `dev/cargo.sh` checks per Orbit instructions and repeat full `proof-verify`. Record revisions, fixture, commands, trace comparison, distributions, proof results and rollback. Keep secrets out of arguments and artifacts.

For wins and rejected trials, link evidence to the mechanism, affected path, conditions, counterexample or cost, and what would justify retesting. Distill transferable findings into the relevant operation notes or this skill. Treat a result on one fleet or branch as a scoped hypothesis elsewhere.

## Firewall allow example

For `firewall-rule:create`, follow `POST /api/v1/nodes/{node}/firewall-rules` with `action: allow` through `crates/gateway-nodes/src/{api/firewall_rules,operations/firewall}.rs`. In `new-restricted-allow`, finish the broad deny first. Time the second POST through `firewall.allow` success, `applied`, `in_sync` and verification of the narrow exception ahead of the deny. Check normalized input on acceptance. Assert stored drift via GET without `live` before the live list check because `read_live` calls `read_and_record` and can mask a missed write. Keep both deletes outside timing.

Contrast `repeat-allow-reuses-rule-and-updates-label` with replay. A fresh repeat starts a new Operation, reuses the rule ID, updates the label and returns `rule_exists`. A matching idempotency replay returns the original Operation. Check `offline-agent-marks-rule-failed` through recovery. Audit protected outcomes separately against actual assertions. A successful status alone cannot prove removal of a provisional record. Trace agent table verification and Gateway `refresh` separately. Before combining reads, prove equivalent drift recording for other rules and preserve the distinction between failed apply verification and unavailable drift readback.
