# Orchestrating the slices

Rules for every slice orchestrator and every agent it starts. AGENTS.md applies first, above all its section "Build on what already exists: this is a migration".

## The plan is the panel

- The plan lives in hardimpactdev/orbit-omega-panel (local checkout `~/apps/orbit-omega-panel` on Nick's Mac). Your slice is `data/slice-<n>.json` or `data/ext-<name>.json`. Its `workstreams` (with `needs`), `families`, `done` and `decisions` are what you build.
- Every decision is made. Do not reopen it, and do not ask Nick. When something is not covered, do it Orbit's way and note it in the hand-back. Search Recall (topic `orbit`) before you decide.
- Keep your slice file current: set a workstream's `status` to `running` when an agent starts it and `done` when it lands, with a one-line `brief` (what landed, commit). Stage only your own file, then pull with rebase and push. Never `git add data/` or `-A`.

## Agents

- One agent per workstream. Start a workstream as soon as its `needs` are done. Implementation agents use Claude Opus 5.5 medium.
- Start agents with `delegate_task` in the Beast environment (`6822c6d8-bdd6-4a68-83dc-f0346a28dfc6`). Each agent gets its own clone. Make the clone with `conn_project_clone` under `/fast/apps/orbit-omega-<slice>-<n>` and register it with `conn_project_create` in the same environment. Reuse a clone when its agent is finished.
- Every brief names AGENTS.md and this file. It says which old Orbit files to port (path on branch `feat/gateway-rust-migration`), the done-when, and "do not ask questions".
- Each agent pushes to origin main: commit, `git pull --rebase`, run the tests, push. Small commits; rebase often, because many agents push to main.
- Follow each agent to its end. Read its hand-back, check that the commit is on main and that tests pass, then update the panel. If an agent stalls, find out why and restart it. Check `pendingRequestCount` on your agents; never leave one blocked.

## Machine load

- Beast has 14 cores and runs many agents. Before you start an agent, check `uptime` on Beast. When the 1-minute load is above 20, start no new build agent; queue it.
- Shark (`192.168.6.40` from Beast, LAN only) has 12 mostly idle cores. Agents may build there: install the Rust toolchain for the user with rustup (no sudo), copy the clone to `~/omega-builds/<task>` with rsync over the LAN, and run cargo there. Sabre never builds.
- Never use WireGuard addresses for transfers. Never use sudo on Beast. Never touch the running Orbit's Instances, Processes or nodes, and never restart a host.

## Proofs and docs

- Proofs run on the fan-out clones (`dev/fanout/`) across Beast, Shark and Sabre, ported from Orbit's Swamp proof cases. They start once Omega Instances run on all three machines.
- Docs belong to the docs orchestrator. Do not write docs pages; send it the hand-back of each landed workstream.

## Stop points

Stop and report to the main orchestrator before any step that changes the running Orbit or Nick's daily tools: moving real Projects, nodes or production work to the Omega Gateway, switching Conn or any client to it, retiring anything in the old Orbit. Build and prove everything up to that step.

## Hand-back

Report to the main orchestrator per workstream: what landed (commit), what was ported (old path → new path), what was left out and why, and test results. When the slice's done-when holds, say so, with the evidence.
