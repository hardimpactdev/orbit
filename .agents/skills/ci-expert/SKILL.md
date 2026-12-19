---
name: ci-expert
description: >-
  Audit, design, speed up, and harden CI pipelines, GitHub merge queues, runner fleets,
  path-filtered monorepo planners, and flaky test suites from first principles. Use this
  whenever the user asks to review or optimize CI speed, investigate slow or lagging PR
  merges, diagnose merge-queue regressions or backlogs, tune hosted vs. self-hosted
  runners and caches, shard builds/tests, eliminate flaky checks, or design a fast,
  high-integrity CI pipeline for a monorepo.
---

# CI Expert

Design and optimize monorepo CI pipelines so pull requests land fast, merge queues stay
drainable under bursts, and checks fail only on real defects. Every recommendation must
be backed by live telemetry and verified against the actual workflow and selector code.

## Core Methodology (Follow in Order)

1. **Measure before touching YAML.** Pull recent workflow runs, jobs, and PR timelines
   (not guesses) and separate **three distinct clocks**:
   - `open → first enqueue` (PR CI speed, fix loops, merge conflicts)
   - `first enqueue → merge` vs. `last enqueue → merge` (queue rebuild cascades and
     predecessor stalls)
   - `job dispatch wait` (runner saturation) vs. `job execution time` (compile/test work)
2. **Account for every run honestly.** Never divide all `merge_group` runs (including
   in-flight or unmerged backlog PRs) by only merged PRs. Partition completed queue runs
   into: `landed_green`, `landed_red`, `failed_not_merged`, and
   `collateral_green_discarded`. Track **completed runs per merged PR** and **collateral
   green runs discarded per failure**.
3. **Classify failures before fixing them.** Separate:
   - **Implementer mistakes** (compile/lint/contract drift) — healthy gates; keep strict.
   - **Workflow / infra / gate design bugs** (checkout hangs, unretried external fetches,
     unsound merge-queue rules, missing path-selector edges, status-filtered poll races).
   - **Production concurrency bugs exposed by flakes** (lock-release ordering, lost cache
     invalidations, stale reload overwrites).
   - **Test-only timing flakes** (wall-clock stopwatches, polling waits, shared low-thread
     runtime starvation, benchmarks gating merges).
4. **Apply high-leverage levers in the right order.** Harden queue-evicting infra faults
   and major flakes *before* tightening merge-queue strictness; optimize selection and
   parallelism *before* buying or complicating runner fleets.
5. **Adversarially verify and re-measure.** On high-stakes CI changes, seek an independent
   adversarial review of the raw numbers and diffs. After merging, validate with a
   **3-phase comparison** (before, transition, fresh post-fix cohort excluding carried-over
   backlog PRs).

---

## Five Pillars of Fast, High-Integrity Monorepo CI

### 1. Path Selection & Graph Integrity
- **A test's inputs must equal the selector's inputs.** Forbid ad-hoc `repo_root().join(...)`
  reads invisible to the path planner; enforce selector completeness with an automated
  unit test.
- **Run fast graph/metadata checks on every manifest change.** Never trap fast
  metadata-only release-selection or dependency-graph tests exclusively inside a slow,
  rarely selected archive job; run them (~20–30s) whenever workspace manifests or lockfiles
  change.
- **Enforce shipped-binary boundaries.** Independent release binaries must never take
  non-dev (`[dependencies]` / `[build-dependencies]`) edges on each other; shared code
  lives in a library crate while `[dev-dependencies]` remain allowed for integration tests.
- **Cut false fan-out edges:**
  - Never place frequently regenerated hashes/digests inside shared library source files
    if only a single pin test reads them; move them to test-only fixtures so spec edits
    don't rebuild unrelated products.
  - Scope `clean=true` / full-matrix triggers tightly: routine test-file edits (`test_*.py`),
    called workflows, and main-only workflows should not trigger full cold runs of the
    entire monorepo.
  - **Never bundle workflow (`ci.yml`) edits with unrelated product fixes** in one PR—it
    forces a cold full-matrix run and disables proof reuse for the whole PR.
  - Check compile-time embeds (`include_str!`, `include_bytes!`) before ignoring `*.md` or
    asset paths inside packages.
  - Watch for **committed digest-pin conflicts**: writing one generated hash across
    multiple shared files forces every concurrent API PR into `DIRTY` rebase loops.

### 2. Build Speed, Parallelism, Sharding & Caching
- **Keep `plan` ultra-fast (<30s).** Move formatting (`cargo fmt`), linting, and planner
  unit tests out of the blocking `plan` job into an always-selected parallel `lint` job.
- **Parallelize independent chains first.** Run release/cross-compile builds alongside
  check jobs instead of chaining `needs: checks`; split `clippy` from test execution.
- **Use package-level sharding for compiled languages.** Hash partitioning (e.g., nextest
  partitions) still compiles the whole workspace on every shard; sharding by package or
  heavy test binary lets leaf shards skip compiling the heaviest targets completely.
- **Verify test-runner interactions before adopting `nextest`.** Check `.cargo/config.toml`
  custom test runners (per-test process spawning can multiply wrapper startup by
  thousands) and `harness = false` integration tests.
- **Eliminate wasted compile/test cycles:**
  - Disable dev debuginfo on CI check jobs (`CARGO_PROFILE_DEV_DEBUG=0`).
  - Skip empty `cargo test --doc` passes at plan time by detecting executable doc fences.
  - Check pre-verified binary/asset stores (e.g., browser/CEF runtimes) *before* invoking
    Cargo to compile helper tools.
  - Deduplicate repeated full-repo/metadata scans inside test suites via immutable
    in-process fixtures.
- **Manage the 10 GB GitHub Actions cache ceiling.** Audit and delete dead or oversized
  caches *before* adding new ones, or caches will silently thrash. Prefer dependency-only
  caching (`Swatinem/rust-cache`) over raw `target/` archives.

### 3. Merge Queue & Gate Resilience
*(See [references/merge-queue-and-runners.md](./references/merge-queue-and-runners.md) for
full mechanics, formulas, and configs.)*
- **Match grouping strategy to diff scope:** When `merge_group` tests only each entry's
  *incremental* diff (`base_sha = previous entry`), **`HEADGREEN` is unsound**—a green tip
  can merge red or unfinished predecessors untested. Use **`ALLGREEN`** paired with a
  step-by-step `(tree, base_tree, plan_digest)` proof chain so `main` pushes skip
  redundant checks.
- **Respect the `ALLGREEN` amplification law:** `ALLGREEN` is nearly free at near-zero
  failure rates (`~1.00` run/PR), and brutal when infra flakes trigger 5-entry rebuild
  cascades. Harden checkout/network resilience *before* or *with* `ALLGREEN`.
- **Make checkout retry ladders hang-proof:** `continue-on-error` + attempt 2/3 never
  fires if attempt 1 hangs until the job's timeout kills it. Put step-level
  `timeout-minutes: 1` on every checkout attempt, retry on **both** `outcome == 'failure'`
  and `outcome == 'cancelled'` (never `!= 'success'`, which misfires on `skipped`), and
  give the job `timeout-minutes` comfortably above `3 × step_timeout + sleeps + runtime`.
  Avoid git sparse-checkout promisor fetches (`--filter=blob:none`).
- **Wrap every external network tool in bounded retries + offline mode:** Tools like
  `cargo-audit` make a single unretried 20s git fetch. Pre-clone with `timeout 60` +
  `http.lowSpeedLimit`/`http.lowSpeedTime` across 3 bounded attempts, then invoke
  `--db <dir> --no-fetch`.
- **Bound job timeouts to real p90/cold-max:** Under `ALLGREEN`, a 60-minute timeout on a
  7-minute job lets one hung run at position 1 freeze every merge for an hour. Set job
  timeouts to ~2× cold max (e.g., 20m) and keep `min_entries_to_merge_wait_minutes` low
  (e.g., `1`, not `5`).
- **Use keyed polling in deploy/release gates:** Query specific runs by `head_sha` or run
  ID and fail only on terminal `completed` states—never infer absence from status-filtered
  list queries (`status=queued`/`in_progress`).

### 4. Runner Fleet Economics & Trust Boundaries
*(See [references/merge-queue-and-runners.md](./references/merge-queue-and-runners.md).)*
- **Measure concurrency caps before adding self-hosted complexity.** Compare actual peak
  demand against hosted limits (e.g., GitHub Team's 60 Linux / 5 macOS slots). Never scale
  Linux runners from zero if cold-start time exceeds hosted wait; keep a single repo
  variable kill switch when toggling self-hosted Linux pools.
- **Trust-split self-hosted caches strictly:** Warm per-runner/per-job `CARGO_TARGET_DIR`
  is huge for trusted PR check jobs on Apple Silicon, but **release, publish, and
  code-signing jobs must stay 100% cold and isolated**. Never let a PR-writable cache
  (`sccache` or shared `target/`) touch attested release artifacts.
- **Respect hardware asymmetry when routing:** Don't spill heavy jobs to 3× slower hosted
  runners unless local queue wait exceeds the break-even; statically route *short* jobs
  to hosted runners first.
- **YAML `runs-on` is not a security boundary:** Fork PRs can edit workflow YAML; rely on
  fork-PR approval gates, trusted actor/author predicates, and keeping untrusted runs on
  hosted runners. Never use a repo variable for dynamic burst splitting (concurrent `plan`
  jobs stampede one pool).

### 5. First-Principles Flake Elimination
*(See [references/flake-elimination-playbook.md](./references/flake-elimination-playbook.md).)*
- **Never mask flakes with sleeps or blind reruns.** Treat recurring failures as
  suspected production races until disproved.
- **"Settled" means "released":** Any terminal API state (`succeeded`/`failed`) must
  release its locks atomically inside the DB commit boundary *before* waking waiters.
- **Benchmarks never gate merges:** Move wall-clock latency assertions (`p50 < 60ms`) to
  scheduled non-gating jobs on dedicated hardware; gate merges on causal/structural proofs.
- **Ban wall-clock correctness proxies:** Replace `elapsed() < Ns`, polling waits under
  real-time parking, and `tokio::time::pause()` around real disk/DB I/O with direct state
  assertions, explicit flush/ack channels, and injectable clocks/barriers.
- **Watch shared low-thread global test runtimes:** When hundreds of parallel unit tests
  share a 2-thread Tokio `LazyLock<Runtime>`, tight production socket read timeouts
  (e.g., 250ms) will flake under parallel load—parameterize the timeout for tests while
  keeping production strict.

---

## Quick Diagnostic Checklist (When PRs Feel Slow or Backlogged)

1. Count open PRs by bucket: `in merge queue` vs. `DIRTY` (merge conflicts) vs. `DRAFT` /
   blocked vs. `CLEAN` awaiting checks.
2. Compare hourly **PR arrival rate** vs. **merge rate**—distinguish an arrival surge from
   a pipeline stall.
3. Compute `first_enqueue → merge` and `completed merge_group runs / merged PR` before vs.
   after the suspected change.
4. Inspect every failed/cancelled `merge_group` run in the window: group by root cause
   (checkout hang, external fetch, broken `main`, real PR bug, test flake).
5. Check runner dispatch wait (`started_at - created_at`) by label (`ubuntu`, `macos`,
   self-hosted) to see whether you hit the hosted concurrency cap during rebuild bursts.
6. Check for hung jobs sitting at merge-queue position 1 or holding a `clean=true` PR open.

## Anti-Patterns to Refuse

- **Blindly retrying or increasing timeouts without reading the failing step log.**
- **Mixing `HEADGREEN` with incremental per-entry `merge_group` path filtering.**
- **Bundling `ci.yml` / workflow edits with unrelated application code fixes.**
- **Two competing PRs fixing the same CI hazard simultaneously** (split ownership stalls
  both under `clean=true` cold runs—pick one owner and close the duplicate).
- **Declaring victory on CI changes without measuring a clean post-merge cohort.**
