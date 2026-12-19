# First-Principles Flake Elimination & Guardrail Playbook

Deep-dive reference for the `ci-expert` skill covering how to classify CI failures,
uncover production races masquerading as test flakes, replace timing-sensitive tests with
deterministic seams, and prevent cross-surface regressions.

---

## 1. Failure Triage Protocol

When auditing a failure corpus (pull 200–1,000 recent runs via API, including all
`attempts/1` logs before reruns):

1. **Filter out real implementer mistakes first.** Compile errors, Clippy lints, missing
   manifest deps, and outdated assertions are healthy gates—exclude them from flake rates.
2. **Flag same-SHA fail-then-pass tests.** A test that fails on attempt 1 and passes on
   attempt 2 of the exact same commit is hard proof of non-determinism (infra fault,
   production race, or test flake). **Never merge a PR whose brand-new test needed a
   rerun to pass.**
3. **Check whether a "test flake" is actually a production bug.** Before touching test
   code, trace the production state machine under contention. In complex async systems,
   roughly half of recurring "flaky tests" expose real production defects.

---

## 2. Production Bugs Frequently Disguised as Flaky Tests

| Symptom in CI | Real Production Bug | Principled Fix |
|---|---|---|
| `409 busy` / `resource locked` immediately after awaiting terminal `succeeded` | Task commits terminal DB row and wakes waiters *before* dropping its `HostLock` / guard on task exit | Release the lock atomically inside the `after_commit` boundary before notifying waiters (or adopt the lock into the operation's commit-release lifecycle) |
| Dirty/cache watcher sporadically misses a file edit | Lock-free `AtomicBool` reset (`dirty.store(false)`) races an in-flight watcher event between generation check and store | Store the captured monotonic `generation` inside the clean state; require generation equality under mutex *and* after I/O |
| Background reload overwrites a fresh client write | Delayed async reload writes stale DB snapshot over newer in-memory state | Guard state replacement with a monotonic binding/state revision counter |
| Parallel loopback tests fail with `error sending request` / EOF | Tight production socket read timeout (e.g., 250ms) expires under parallel load on a shared 2-thread global Tokio runtime | Keep strict timeout in production, parameterize `read_timeout` on the server constructor, and give tests a generous ceiling (e.g., 10s) + full `{e:?}` error chains |
| `SQLITE_BUSY` during teardown | `shutdown()` returns before background writer tasks finish | Add an explicit quiescence/join barrier on shutdown (and use `BEGIN IMMEDIATE` for write upgrades) |

---

## 3. Deterministic Replacements for Flaky Test Patterns

| Flaky Anti-Pattern | Why It Breaks Under CI Load | Deterministic Replacement |
|---|---|---|
| Wall-clock latency benchmark gating merges (`p50 < 60ms`, `p95 < 150ms`) | Shared 2–4 vCPU runners suffer scheduling & QUIC PTO jitter | Gate merges on a causal/structural proof (e.g., live stream completes while bulk frame is held incomplete); move latency benchmarks to a scheduled non-gating job on dedicated hardware |
| Stopwatch proxy (`assert!(started.elapsed() < 3s)`) | Proves nothing about code path; flakes on slow runners | Assert direct behavioral state (cache miss/hit, exact command/order emitted, zero waits on an injected stub) |
| Polling `condition()` with short real-time deadline under `allow_parking()` | Real SQLite/HTTP/WS work on busy multi-slot hosts exceeds 2–3s | Expose explicit test-only flush/ack signals (`flush_primary_engine`, completion channel) before asserting |
| `tokio::time::pause()` around real SQLite/disk/network I/O | Tokio auto-advances paused time during real I/O waits, prematurely firing 30s backoff timers | Inject a clock/sleeper trait seam for pure policy tests; ban `tokio::time::pause()` in DB/network tests |
| Single non-blocking `read()` expecting immediate EOF after child exit | In a multi-threaded test binary, sibling threads between `fork` and `exec` briefly inherit the fd | Poll for EOF with a bounded readiness timeout (plus a negative control proving a genuinely held fd returns `WouldBlock`) or isolate fd tests in a dedicated subprocess |
| Assuming async commands enqueue before worker picks them up | Worker scheduling order is non-deterministic | Park the worker on an explicit barrier (`hold_effects` / `open_held`), assert queued state, release, and test the already-running race in its own test |
| Real 20–30s sleeps in integration tests (retry/poll intervals) | Adds minutes to serial test tails and flakes near boundaries | Inject a configurable poll interval or manual poll driver; test timer clamping in a fast unit test |

---

## 4. Systemic Guardrails (Prevent Whole Classes of Regressions)

1. **Selector completeness test:** Scan test sources for `CARGO_MANIFEST_DIR` /
   cross-package relative paths and fail CI if any test reads a file not indexed by the
   CI path selector.
2. **Real-graph checks on manifest changes:** Run `ORBIT_TEST_RELEASE_GRAPH=1` (metadata
   only, ~25s) inside the fast contracts/boundaries job whenever any workspace
   `Cargo.toml` or `Cargo.lock` changes—never leave it solely in a slow archive workflow.
3. **Shipped-binary boundary check:** Automatically refuse any non-dev workspace
   dependency targeting independent shipped binaries (`gateway`, `agent`, `dns`, etc.) in
   the boundary checker (`cargo metadata --locked`).
4. **Typed-path exemptions, never whole-endpoint exemptions:** When exempting false
   positives in security/credential contract scanners (e.g., a boolean
   `credentials_configured` field), exempt the exact `(operation, field_path, type)` so a
   real secret added to that endpoint later is still caught.
5. **Preserve diagnostic output on stalls and failures:**
   - Never hide subprocess output solely in temp files deleted on timeout; emit phase
     markers and retain bounded tails on failure.
   - Log full error debug chains (`{err:?}`), not just top-level display strings.
   - Disable `fail-fast` in CI test runners (e.g., `nextest` `ci` profile) when feasible so
     one failure doesn't hide other failures in the same shard.
6. **Before vs. after validation table:** After landing any CI or flake fix, wait for a
   meaningful production window and compare:
   - `completed merge_group runs / merged PR`
   - `merge_group failure rate` & `collateral green runs discarded`
   - `first_enqueue → merge` (p50/p75/p90) on the **fresh post-fix cohort**
   - `main` push pass rate & proof reuse rate
   - Count of occurrences of every targeted failure class (must drop to 0)
