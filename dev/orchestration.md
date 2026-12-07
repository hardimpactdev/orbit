# Orchestrating the slices

Rules for every slice orchestrator and every agent it starts. AGENTS.md applies first, above all its section "Build on what already exists: this is a migration".

## One phase at a time

Nick, 2026-12-07: slow down and finish one phase at a time. The current phase is **slice 1**, then **slice 2**, in panel order. Only the current phase's orchestrator starts agents. Every other orchestrator keeps its plan and its `wip/<task>` branches and starts nothing until the main orchestrator opens its phase. A phase is done when its done-when holds, every family in it has a clean review and its proofs pass.

## The plan is the panel

- The plan lives in hardimpactdev/orbit-omega-panel (local checkout `~/apps/orbit-omega-panel` on Nick's Mac). Your slice is `data/slice-<n>.json` or `data/ext-<name>.json`. Its `workstreams` (with `needs`), `families`, `done` and `decisions` are what you build.
- Every decision is made. Do not reopen it, and do not ask Nick. When something is not covered, do it Orbit's way and note it in the hand-back. Search Recall (topic `orbit`) before you decide.
- Keep your slice file current: set a workstream's `status` to `running` when an agent starts it and `done` when it lands, with a one-line `brief` (what landed, commit). Stage only your own file, then pull with rebase and push. Never `git add data/` or `-A`.

## Agents

- One agent per workstream. Start a workstream as soon as its `needs` are done. Implementation agents use Gemini 4 Neon high. On Beast and on Nick's Mac that is `providerInstanceId: antigravity`, `model: gemini-4-neon`, options `{thought_level: "high"}` (through the AI router). Other reviews (a PR, a fix check) use Claude Opus 5.5 medium.
- Start agents with `delegate_task` in the Beast environment (`6822c6d8-bdd6-4a68-83dc-f0346a28dfc6`). Each agent gets its own clone. Make the clone with `conn_project_clone` under `/fast/apps/orbit-omega-<slice>-<n>` and register it with `conn_project_create` in the same environment. Reuse a clone when its agent is finished.
- Every brief names AGENTS.md and this file. It says which old Orbit files to port (path on branch `feat/gateway-rust-migration`), the done-when, and "do not ask questions".
- Each agent pushes to origin main: commit, `git pull --rebase`, run the tests, push. Small commits; rebase often, because many agents push to main.
- Follow each agent to its end. Read its hand-back, check that the commit is on main and that tests pass, then update the panel. If an agent stalls, find out why and restart it. Check `pendingRequestCount` on your agents; never leave one blocked.

## Machine load

Use every machine well, and overload none. Check load before you start an agent, and move work to the machine with room.

- **Hard cap on Beast: 8 running agents in total**, split as slices 1–3: 3, slice 5: 2, slice 4: 1, slice 6: 1, extensions: 1. Count your running agents in the Beast environment before starting one; never go over your share. Gateway-only work runs on Nick's Mac instead (no cap there beyond its load).
- **Beast** (14 cores) is overloaded. Start no new build agent there while its 1-minute load is above 14. At most 6 build agents on Beast across all orchestrators; queue the rest or send them to Shark. Never use sudo on Beast.
- **Shark** (12 cores, `192.168.6.40` from Beast, LAN only) takes builds. Install the Rust toolchain for the user with rustup (no sudo), copy the clone to `~/omega-builds/<task>` with rsync over the LAN, and run cargo there through `dev/cargo.sh` or `dev/fanout/fanout-build.sh`. Never put `CARGO_TARGET_DIR` in `/tmp` (it is a RAM-backed tmpfs on Beast and Shark). Stale targets in `~/cargo-target` and `~/omega-builds` are pruned automatically by `dev/fanout/fanout-prune.sh`, and `dev/fanout/fanout-guard.sh` pauses new builds if free disk drops below 40 GB or `/tmp` tmpfs exceeds 60%. Keep its load under 12.
- **Every cargo run on Beast and Shark goes through `dev/cargo.sh`** (for example `dev/cargo.sh test --workspace`). It queues on the host's 2 shared cargo slots and gives each run half the cores, so builds wait instead of overloading the host. Never call `cargo` directly there. Put this in every brief.
- **Sabre** never builds. It only runs fan-out clones for proofs.
- **Nick's Mac** (16 cores, GitHub access to hardimpactdev/orbit-omega) runs orchestrators, review agents and every Gateway-only workstream. `crates/gateway` builds and tests on macOS (`cargo test -p orbit-gateway -j 8`); the agent crates (incus, host and the rest) are Linux-only and must build on Beast or Shark. Start Gateway-only and docs agents on the Mac (delegate_task with no target environment) in their own fresh clone under `/tmp/omega-<task>`, never in a shared checkout. Keep its load under 16.
- Never use WireGuard addresses for transfers. Never touch the running Orbit's Instances, Processes or nodes, and never restart a host.

## Reviews

- When every workstream of a family in a slice is done, that family gets an independent review. Two fresh reviewers per round, both on Nick's Mac, both read-only: Claude Opus 5.5 (`effort: high`) and Gemini 4 Neon (`thought_level: xhigh`). They review the family's code on main against the slice's decisions, Orbit's behavior and AGENTS.md.
- A finding counts only for a real defect plausibly hit in normal use: data loss, security, crash, wrong result, regression. No nitpicks.
- The review orchestrator runs the reviews and sends confirmed findings to the slice orchestrator, which starts a fix agent at once. After fixes land, the family is reviewed again. A family is done only when its review is clean.
- Tell the review orchestrator when a family's workstreams are all done.

## Proofs and docs

- Proofs run on the fan-out clones (`dev/fanout/`) across Beast, Shark and Sabre, ported from Orbit's Swamp proof cases. They start once Omega Instances run on all three machines.
- Docs belong to the docs orchestrator. Do not write docs pages; send it the hand-back of each landed workstream.

## Stop points

Stop and report to the main orchestrator before any step that changes the running Orbit or Nick's daily tools: moving real Projects, nodes or production work to the Omega Gateway, switching Conn or any client to it, retiring anything in the old Orbit. Build and prove everything up to that step.

## Hand-back

Report to the main orchestrator per workstream: what landed (commit), what was ported (old path → new path), what was left out and why, and test results. When the slice's done-when holds, say so, with the evidence.
