# Merge Queue, Gate Resilience & Runner Architecture Reference

Deep-dive reference for the `ci-expert` skill covering merge-queue math, hang-proof
workflows, proof reuse, and hosted vs. self-hosted runner economics.

---

## 1. `ALLGREEN` vs. `HEADGREEN` With Incremental Path Filtering

### The Structural Hole in `HEADGREEN`
GitHub's `HEADGREEN` grouping strategy merges entries `1..N` as soon as entry `N` passes,
assuming entry `N`'s CI run tested the cumulative diff from `main`.

In monorepos whose `merge_group` planner computes affected surfaces from
`merge_group.base_sha` (entry `N-1`, not `main`), entry `N` tests **only entry `N`'s
incremental diff**:
- If entry `N-1` touches backend code (fails Rust tests) and entry `N` touches docs
  (passes in 1 min), `HEADGREEN` merges **both**, landing a red commit on `main` whose
  failing check nobody ever passed.
- Worse, step-by-step `main` push proof reuse (`proved_batch`) requires a passing
  `merge_group` proof for every adjacent tree pair—so every skipped/red entry forces the
  entire `main` push to re-verify from scratch.

### The `ALLGREEN` Amplification Law
Under `ALLGREEN`, every entry `1..N` must pass its own `merge_group` run:
- When failure rate ≈ 0%: `ALLGREEN` costs nothing (`~1.00` completed run per merged PR)
  and keeps `main` push proof reuse near 95–100%.
- When failure rate is elevated (e.g., 15–20% from transient GitHub HTTPS faults or
  flakes): removing position 1 invalidates and rebuilds every speculative entry behind it
  (`2..5`), multiplying collateral discarded green runs by 3–5× and doubling time in queue.

**Rule:** Use `ALLGREEN` whenever `merge_group` planning is incremental, **and** eliminate
infrastructure failures (`checkout` hangs, external DB fetches, broken-`main` planner
holes, oversized job timeouts) before or alongside turning it on.

### Recommended Baseline Merge-Queue Tuning
- `grouping_strategy`: `ALLGREEN`
- `max_entries_to_build`: `5` (lower to `3` only as a temporary stopgap during an active
  infra-flake storm if hosted Linux concurrency is saturating)
- `max_entries_to_merge`: `5`
- `min_entries_to_merge`: `2` (test `1` only if isolated PR latency matters more than
  batching `main` pushes)
- `min_entries_to_merge_wait_minutes`: `1` (avoids needlessly holding fast green runs for
  5 minutes while still batching bursts)
- `check_response_timeout_minutes`: `60`, with individual job `timeout-minutes` tightened
  to ~2× cold max (e.g., `20` for a 7–9 min job) so a single hung job at position 1 cannot
  freeze the queue for an hour.

---

## 2. Hang-Proof Workflow Patterns

### Checkout Retry Ladder (That Actually Survives Hangs)
A 3-attempt checkout ladder fails silently against TCP/TLS hangs when only the *job* has
a timeout (e.g., `timeout-minutes: 5` on the job kills attempt 1 at 303s before attempt 2
ever starts).

Always structure critical-path (`plan`, `verdict`, `required`) checkouts as:

```yaml
timeout-minutes: 8 # > 3 * 1m + 15s + 30s + execution
steps:
  - name: Checkout (attempt 1)
    id: checkout_1
    continue-on-error: true
    timeout-minutes: 1
    uses: actions/checkout@<pinned-sha>
    with:
      persist-credentials: false
  - name: Wait before checkout attempt 2
    if: steps.checkout_1.outcome == 'failure' || steps.checkout_1.outcome == 'cancelled'
    run: sleep 15
  - name: Checkout (attempt 2)
    id: checkout_2
    if: steps.checkout_1.outcome == 'failure' || steps.checkout_1.outcome == 'cancelled'
    continue-on-error: true
    timeout-minutes: 1
    uses: actions/checkout@<pinned-sha>
    with:
      persist-credentials: false
  - name: Wait before checkout attempt 3
    if: steps.checkout_2.outcome == 'failure' || steps.checkout_2.outcome == 'cancelled'
    run: sleep 30
  - name: Checkout (attempt 3)
    id: checkout_3
    if: steps.checkout_2.outcome == 'failure' || steps.checkout_2.outcome == 'cancelled'
    timeout-minutes: 1
    uses: actions/checkout@<pinned-sha>
    with:
      persist-credentials: false
```

**Critical guardrails:**
- Never use `steps.checkout_2.outcome != 'success'` on attempt 3: when attempt 1 succeeds,
  attempt 2 is `skipped` (which is `!= 'success'`), causing attempt 3 to sleep and run!
- Always test both `failure` and `cancelled` (step timeout) in workflow unit tests.
- Eliminate `filter: blob:none` sparse-checkout promisor fetches across workflows; a
  mid-checkout promisor fetch is unretried and hangs on transient GitHub SSL stalls.

### Bounded External Fetches (e.g., `cargo-audit` Advisory DB)
Tools that embed a single unretried HTTP/Git fetch (like `cargo-audit`'s 20s `gix` fetch)
cause repeated merge-queue evictions during minor upstream hiccups. Pre-fetch with a hard
wall-clock deadline and low-speed cutoff, then run the tool offline:

```bash
set -euo pipefail
advisory_db="${RUNNER_TEMP}/rustsec-advisory-db"
for attempt in 1 2 3; do
  rm -rf -- "$advisory_db"
  if timeout 60 git -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=15 \
    clone --depth 1 --quiet https://github.com/RustSec/advisory-db.git "$advisory_db"; then
    break
  fi
  if [[ "$attempt" -eq 3 ]]; then
    echo "::error::Failed to clone RustSec/advisory-db.git after 3 attempts"
    exit 1
  fi
  sleep "$((attempt * 10))"
done
cargo audit --db "$advisory_db" --no-fetch
```

Always pair this with a behavioral unit test using stubbed `git`, `cargo`, `sleep`, and
`timeout` binaries proving both retry-then-succeed and fail-closed-on-exhaustion.

### Keyed Polling in Deploy / Release Gates
Never determine whether an ancestor build is missing by querying `status=queued` or
`status=in_progress` filtered lists—transient API timing gaps return empty lists and
falsely fail green commits. Instead:
1. List recent unfiltered `push` runs and index directly by `head_sha`.
2. Treat any `status != "completed"` as actively running.
3. Fail only when the specific run is `completed` and its required artifacts are absent.

---

## 3. Runner Fleet Economics & Trust Boundaries

### Hosted vs. Self-Hosted Decision Matrix
1. **Know your hosted caps:** GitHub Team provides 60 concurrent standard jobs (free on
   public repos), with macOS capped at 5 inside that 60. Measure actual peak concurrent
   demand before operating self-hosted Linux runners.
2. **Never scale Linux runners from zero:** Disposable VM/scale-set cold starts (3–5+ min)
   are slower than hosted dispatch waits. Self-hosted Linux only pays off when kept warm
   *and* benchmarked faster than hosted on the critical path—or when hosted hits the
   60-job cap during rebuild bursts.
3. **Keep an instant kill switch:** Gate self-hosted Linux routing behind a single repo
   variable (e.g., `LINUX_CI_ENABLED=true|false`) so you can flip capacity back to dev/agent
   workloads or re-enable CI overflow without editing workflows.
4. **Account for Apple Silicon asymmetry:** Local Apple Silicon is typically 2.5–3× faster
   than hosted macOS on heavy Rust/Swift/GUI builds. Route *short* Mac jobs to hosted
   macOS first; keep heavy builds on warm local Macs unless local wait exceeds the
   break-even (~10–15 min).

### Trust-Split Self-Hosted Caching
- **PR check jobs (trusted repo writers only):** Reuse a persistent, size-capped,
  per-runner/per-job `CARGO_TARGET_DIR` while still resetting `$GITHUB_WORKSPACE`,
  isolating `$TMPDIR`, and clearing caches on `clean=true` or low disk.
- **Release, publish, and code-signing jobs:** Always run 100% cold in ephemeral
  `/tmp/<prefix>.XXXXXXXX` directories. Never share `sccache` or `CARGO_TARGET_DIR`
  between PR checks and attested release builds.
- **Security boundary:** Never rely on YAML `runs-on` expressions alone to stop untrusted
  fork PRs from reaching self-hosted runners (forks can edit workflow YAML). Require
  GitHub fork-PR workflow approval (`all_external_contributors`), strict actor/author
  predicates, and hosted runners for untrusted contexts.
- **Never use a repo variable for dynamic per-job load splitting:** Concurrent `plan`
  jobs read the same variable and stampede one pool; use variables only as static switches,
  or use an OIDC-authenticated atomic lease endpoint if dynamic routing is genuinely needed.
