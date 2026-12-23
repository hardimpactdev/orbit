# Orchestrating the slices

These rules apply to Orbit implementation, review and documentation. `AGENTS.orbit.md` and `docs/design/architecture-charter.md` apply first.

Two kinds of review exist, and their rules differ:

- **Family reviews** are manual. An orchestrator starts them for a family or slice. The rules under [Reviews](#reviews-1-pass-blockers-only) and [Machine routing and concurrency](#machine-routing-and-concurrency) apply to them: one fresh static reviewer, no Cargo builds, at most 2 passes, and the model policy listed there.
- **Task reviews** are automated. `crates/ext-tasks` runs them for each Orbit task. One implementer delivers the full objective checklist. Each repair uses that conversation and gets a fresh read-only review after the candidate passes its checks. After the third change request on the same work, the task stops with `needs_attention` `review_limit` and waits for `task:start`. `ext-tasks` picks the implementer and reviewer models. The rules in this file do not change task reviews.

## Feature workflow

Every feature and every behavior change goes through the four stages in `AGENTS.orbit.md` ("Feature workflow"), in this order: **Discuss → Get the Mermaid flowchart right → Implement → Prove via a reproducible Swamp workflow.** The orchestrator owns the order; nothing below changes it.

| Stage | Who | Output | Done when |
| --- | --- | --- | --- |
| 1. Discuss | Orchestrator with Nick (`grill-with-docs` skill) | The agreed behavior: terms, ownership, normal use, failure, recovery, removal | No open question is left for the chart |
| 2. Get the Mermaid flowchart right | Orchestrator or a docs worker | `docs/flows/<family>/<command>.mmd`, rebuilt with `python3 docs/flows/build.py` | `python3 docs/flows/check.py` passes and the chart is agreed |
| 3. Implement | Implementation workers | Code and focused tests that follow the chart | The branch passed the merge gate and one blockers-only review pass |
| 4. Prove | Proof lane | `swamp/proof/<family>/<command>.cases.yaml`, run with the `proof-verify` Swamp workflow on a fan-out clone | The workflow run passes; its verdict is the evidence |

- **No worker starts stage 3 without a chart.** A worker brief names the chart it implements. A worker that finds the chart wrong stops that part, reports it, and the chart is corrected (stage 2) before the code.
- **A feature is done at stage 4, not at stage 3.** A landed branch with no passing proof is an implementation milestone, not a finished feature.
- **Questions belong to stages 1 and 2.** From stage 3 on, workers do not ask: they follow the chart, the Charter and first principles, and note decisions in the hand-back.

## Nimble slice flow

Optimize for steady, correct slice delivery — **never let verification overhead freeze implementation**:

- Advance slices in order and finish open blockers in earlier slices first. Keep implementation moving while review polish and fan-out proofs run.
- A slice's **implementation milestone** (stage 3) is complete when its planned workstreams have landed on `main` through the merge gate and passed **1 blockers-only Charter review pass** (with confirmed blockers fixed). The slice's features are done when their stage 4 proofs pass.
- **Fan-out proofs (stage 4) run asynchronously** through the `proof-verify` Swamp workflow, which drives [`dev/fanout/fanout-proof.sh`](fanout/fanout-proof.sh). Update proof clones with `orbit-clone.sh runtime` or `orbit-host-copy.sh --runtime`. Run a full `orbit-base.sh refresh` only when OS packages or base image layers change.
- **No mid-slice architectural resets:** `docs/design/architecture-charter.md` is locked. Implement straight through on the Charter stack.
- **Never hold an orchestrator turn open with an in-session `schedule` cron or polling loop:** Dispatch work to sub-orchestrators or workers and **end your turn cleanly** so Conn can wake you immediately when sub-orchestrators finish or when Nick messages you. Holding a turn open with a recurring native `schedule` watchdog blocks all incoming user messages and subagent completions in the queue.

## Fast worker loop vs. single merge gate

The biggest waste in multi-agent Rust work is making every worker run `--workspace` tests, rebase repeatedly onto a moving `main`, and fight over Linux build slots. Split the work cleanly:

### Workers (target: 15–30 min end-to-end)
- **Right-sized tasks:** One coherent workstream per worker touching 1–2 crates with explicit file/crate scope, the flow chart it implements (`docs/flows/<family>/<command>.mmd`), contract, and targeted test command. Do not bundle unrelated cleanups, doc rewrites, or live-fleet rollouts into an implementation task.
- **Targeted checks only:** Workers run:
  1. `cargo fmt --all -- --check` (direct, no build slot)
  2. `dev/cargo.sh test -p <touched-crate> <filter>` while iterating
  3. Before hand-back: `dev/cargo.sh clippy -p <touched-crate> --tests -- -D warnings` and `dev/cargo.sh test -p <touched-crate>`
  Workers **never** run `cargo test --workspace`, `cargo clippy --workspace`, or `npx mint validate` (unless the brief explicitly assigns docs/OpenAPI work).
- **Commit locally and hand back — no rebase loops, no direct push:** Workers commit cleanly on a local task branch (e.g. `s4/<card>`) and hand back immediately. Do not loop rebasing onto `main` or push directly to `origin/main`.
- **Focused regression tests:** Add concise tests for the changed behavior. Do not duplicate existing test matrices or add external-daemon/timing tests without gating them behind `ORBIT_TEST_*` or `#[ignore]`.

### Orchestrator merge gate (batched in a feature Instance)
- Pull 1–3 completed worker branches onto `origin/main`, resolve any conflict once, run **one** workspace check (`cargo fmt --all -- --check`, `dev/cargo.sh clippy --workspace --all-targets -- -D warnings`, `dev/cargo.sh test --workspace`), and push the batch to `origin/main`.
- Only send a branch back to a worker if the merge gate uncovers a real failure in that branch's code. Fix small 1–5 line test-fixture conflicts directly in the merge gate rather than spinning up a fresh 30-minute worker turn.

## Machine routing and concurrency

Run docs, reviews, Gateway, proto and Linux crate checks in feature Instances. Use the [disposable Apple build guest](../monorepo/README.md#builds-and-releases) for macOS-specific checks.

- **Beast and Shark feature Instances:** Run compiling Orbit Cargo commands through `dev/cargo.sh`. The wrapper manages shared build slots and warm caches. Use an on-disk target for Linux builds.
- **Sabre:** Strictly for fan-out proof clones — never compiles Rust.
- **Concurrency & models (manual orchestration only):** Keep **4–6 total implementation workers** active across Mac + Beast + Shark (no artificial per-slice freeze while slots are idle). Locked model composition (apply to all new spawns; let running agents finish):
  - **Main orchestrator:** Antigravity `gemini-4-neon` (`thought_level: xhigh`)
  - **Sub-orchestrators (slices, reviews, docs, extensions):** Antigravity `gemini-4-neon` (`thought_level: high`)
  - **Implementer workers:** Codex `gpt-6.2-sol` (`reasoningEffort: high`, `serviceTier: default`)
  - **Reviewers:** Claude `claude-opus-5-5` (`effort: high`), falling back automatically to Antigravity `gemini-4-neon` (`thought_level: high`) if Claude usage runs out.
- Never use WireGuard addresses for LAN transfers. Never touch the running old Orbit's Instances, Processes or nodes, and never restart a host.

## Reviews (1 pass, blockers only)

These rules apply to manual family reviews. Automated task reviews follow `crates/ext-tasks`.

Reviews catch real bugs on Round 1; multi-round chases destroy velocity. Enforce a strict ceiling:

- **1 fresh read-only static reviewer per family** in a feature Instance: Claude `claude-opus-5-5` (`effort: high`), with automatic fallback to Antigravity `gemini-4-neon` (`thought_level: high`) if Claude usage runs out — never two parallel heavy reviewers per round. Never run `cargo build` or `cargo test` in review threads.
- **Merge-blocking bar only:** Report **only** defects that must block shipping:
  - Security vulnerabilities or secret leaks
  - Data loss or state corruption
  - Broken user-facing HTTP/MCP contracts or domain semantics
  - Reachable crashes/panics or real concurrency deadlocks/races hit in normal use
  - Direct Charter Hard Invariant violations (`tokio::time::sleep` polling loops, `ufw`/`nft` CLI calls outside the Beast shim, bash scripts duplicating Rust crates, untyped JSON-RPC wrappers, `agent_features` flags)
- **Explicitly non-blocking:** Style, naming, doc phrasing, "add more tests", rare theoretical crash-window races, and old-Orbit parity mechanics. Log them in a short non-blocking backlog note if useful; **never** block a family or slice on them.
- **Direct verification of fixes (no Round 2+ spirals):** When blocker fixes land, verify the fixing commits directly by inspecting the diff (or a focused diff-only check). Do **not** launch a full-family re-review for small close-outs. Hard ceiling: **never exceed 2 passes total**; if the same area fails twice, escalate once to Nick as a short redesign note instead of looping.

## Proofs and docs

- **Proofs (stage 4, async lane):** A feature's proof is its Swamp proof cases (`swamp/proof/<family>/<command>.cases.yaml`), run with the reproducible `proof-verify` Swamp workflow from the repository root: `swamp workflow run proof-verify --repo-dir swamp --input host=<host> --input clone=<clone> --input command=<family>:<command>`. The workflow checks the host, prints the plan, and runs the cases on the fan-out clone through `dev/fanout/fanout-proof.sh`. A targeted `cargo test` on a clone (`dev/fanout/fanout-proof.sh --host <host> <clone> <label> -- cargo test --locked -p <crate> <filter>`) helps debugging, but it is not the proof. File a targeted fix card on the affected slice for a product bug. Fix outdated proof cases in the proof lane while feature work continues.
- **Flow charts (stage 2, before implementation):** The chart in `docs/flows/` is drawn and agreed before a worker implements it. After any chart or placement edit, run `python3 docs/flows/build.py` and `python3 docs/flows/check.py`.
- **Docs (batched):** Prose pages belong to the docs orchestrator (or a single slice-end docs pass in a Linux feature Instance). Implementation workers report user-facing API/MCP/behavior changes in their hand-back; do not duplicate doc edits and Mintlify runs inside every code worker.

## Stop points

Stop and report to Nick before any step that mutates live production workloads or his daily tools: moving real Projects, nodes, or production workloads, switching Conn or any client to another Gateway, or retiring anything live. Build and verify everything cleanly up to that point.

## Hand-back

Every worker hand-back stays brief and structured:
- Branch name and commit SHA(s)
- Touched crates, the flow chart implemented, and contract satisfied (confirming Charter Hard Invariants)
- Targeted checks run and results
- Any user-facing contract change for the docs pass (or "none")
