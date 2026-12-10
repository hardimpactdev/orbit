# Deploy the default Instance and retake the seed

`instance:deploy` of a Project's dev default. Each new commit of the default branch deploys the default's container in
place and retakes `seed-<commit>`. Existing clones do not change; new clones start from the new seed.

The chart is Orbit's `docs/cli/instance/container/deploy-default.mmd`, copied, with Swamp replaced by agent orders. Changes
are marked `deviation:`.

A default can [enable automatic deploys](/api/instance/auto-deploy-enable). The Gateway compares the branch target with the recorded seed commit, or the starting commit before it has a seed. Signed GitHub pushes and check or status updates wake the policy. Without a configured webhook, the Gateway checks each minute. An eligible commit starts the same `instance.deploy` action. Node convergence defers admission until the Operation finishes.

Orbit sources read:

- `docs/cli/instance/container/deploy-default.mmd` (copied)
- The original `instance-container-phase.yml` playbook (phases `start`, `probe`, `php`, `fetch`, `checkout`, `processes`,
  `php_index`, `seed`, `check`; the seed retake through `next-<commit>`)
- `docs/reference/deployments.md` (automatic policy), `apps/agent` primitives on main
- `/Users/nckrtl/apps/orbit-omega-panel-old/charts/target/instance/deploy.mmd` (target: orders over NATS, receipts per phase)

## Chart

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/instance/container/deploy-default.mmd. Swamp, ssh and Ansible replaced by Gateway → NATS → agent.
  %% command: instance:deploy (and the automatic policy)
  %% kind: instance.deploy
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-dev agent
  participant K as Container<br/>default Instance
  C->>G: instance:deploy DEFAULT [commit]
  Note over G: An enabled policy also starts this Operation on a GitHub wake or fallback tick
  Note over G: Capture source facts<br/>Instance lock · commit · read token
  %%> - one deploy at a time: an open Operation on the default answers operation.target_busy
  %%> - while it is open, a clone of the default refuses instance.default_seed_in_flight
  %%> - Processes whose definition the Project removed are marked `removing`
  G-->>C: 202 Accepted<br/>Operation ID
  G->>B: Start the container
  B->>A: incus.instance.ensure running · systemd.unit.read(at)
  A->>K: start a stopped default, wait for its boot units
  %%> - starts a stopped container; waits only for FrankenPHP and the enabled Process units
  %%> deviation: no sleep/wake through the power helper, no asleep marker, no app-account swap: Omega has none of them yet
  G->>B: Probe and fetch
  B->>A: git.fetch (mirror) · git.history.read · git.worktree.read(at)
  %%> - fetches into the Node's mirror; refuses a commit off the branch's first-parent chain (deployment.commit_not_on_branch)
  %%> - reads the workspace and decides whether it is already at or past the commit
  alt workspace at or past the commit
    Note over G: Nothing to deploy<br/>succeed, container unchanged
  else default is behind
    G->>B: Prepare the container
    B->>A: git.bundle.ensure · file.ensure(at)
    %%> - bundle of only what the workspace lacks; whole branch for a workspace with no shared commit
    %%> deviation: no `php` phase (PHP link and settings): Omega's runtime folder has one PHP
    G->>B: Check out in the container
    B->>A: git.fetch(at, bundle) · git.checkout(at) · git.repack(at) (new) · posix.acl.ensure(at)
    A->>K: Verify and check out the commit
    %%> - a dirty tree refuses deployment.checkout_dirty, a diverged branch deployment.branch_diverged
    %%> - manual deploys clean untracked files that Git does not ignore, keeping .env
    %%> - automatic deploys refuse untracked files that Git does not ignore with deployment.checkout_dirty
    %%> - bounded repack (30 s); a failed repack never fails the deploy
    %%> - root's workspace pass gives the group what the owner has
    Note over G: Decide the steps to skip
    %%> - each step with `inputs` runs only when its inputs' object IDs or its command changed since its last passed run (.git/orbit-deploy-steps)
    %%> deviation: the Gateway decides from a git.worktree.read answer, not a run-folder file
    loop each dev deploy step not skipped
      G->>B: Run dev deploy step
      B->>A: instance.run_step (new)
      A->>K: run as `agent`, HOME=/home/agent
      %%> - a best-effort step (required: false) records only its exit code in best_effort_steps
      %%> deviation: the steps run inside the one instance.deploy action; progress names each step
    end
    G->>B: Finish: processes
    B->>A: file.ensure(at) · systemd.manager.ensure(at) · systemd.unit.ensure(at) / restart(at)
    %%> - installs new and changed Process units with their env files; restarts a changed unit; removes removed ones
    %%> - each running unit must become active; a failed unit names itself and only its Process is recorded failed
    G->>B: Finish: seed
    B->>A: stop units · seed files · incus.snapshot.ensure next- · rename (new) · delete old · start units
    A->>K: retake seed-<commit>
    %%> - every passed deploy retakes seed-<commit>, also at the same commit, so clones copy current caches and builds
    %%> - deletes older seeds no clone uses; starting the units again restarts workers on the new commit
    %%> deviation: php_index phase in slice 4 (Project import); no proof-Project seed hold; no inner volume half
    G->>B: Finish: check
    B->>A: git.worktree.read(at) · systemd.unit.read(at)
    %%> - the branch is checked out at the commit and the units are active, else deployment.branch_changed or deployment.processes_inactive
    alt every required order passes
      A-->>G: last receipt
      Note over G: Record the seed commit
      %%> - deletes the Processes marked removing, names them in processes_removed
    else a required order fails
      A--xG: failed receipt<br/>step, code
      Note over G: Record the failure
      %%> - no new seed: clones keep starting at the last deployed commit; nothing is restored
    end
  end
  loop until terminal
    C->>G: GET /operations/{id}
    G-->>C: status + result
  end
```

## Orders

| Phase | Orders | Check | Reports | Repeat |
| --- | --- | --- | --- | --- |
| Start | `incus.instance.ensure` `running`; `systemd.unit.read` (at) per boot unit | Running; boot units active | State before and after | Yes |
| Probe and fetch | `git.fetch` (mirror, https + token); `git.history.read` (first-parent check); `git.worktree.read` (at) | Commit on the first-parent chain | Commit, workspace `HEAD`, at-or-past flag | Yes |
| Prepare | `git.bundle.ensure` (prerequisite = newest shared commit, or the tip's parent); `file.ensure` (at) | Bundle in the container | — | Yes |
| Checkout | `git.fetch` (at, bundle); `git.checkout` (at, as `agent`, manual clean excludes `.env`); `git.repack` (at) **(new, best effort)**; `posix.acl.ensure` (at) | `HEAD` equals the commit; refusals as in the chart | Removed file names | Yes |
| Skip list | `git.worktree.read` (at) of `.git/orbit-deploy-steps` and the inputs' object IDs | — | Steps to skip | Yes (read only) |
| Steps | `instance.run_step` **(new)** per step; then `file.ensure` (at) of the step record | Exit 0 when required | Exit code, seconds | Yes per step |
| Processes | `file.ensure` (at) units and env files; `systemd.manager.ensure` (at); `systemd.unit.ensure` / `systemd.unit.restart` (at) | Running units active | States | Yes |
| Seed | As in [create-default](create-default.md) | `seed-<commit>` exists; units active | Seed name | Yes |
| Check | `git.worktree.read` (at); `systemd.unit.read` (at) | Commit and units | — | Yes (read only) |

## What the Gateway records between orders

- After the probe: whether there is anything to deploy.
- After the checkout: the skip list, which decides the step orders it sends.
- After each step: exit code and seconds; best-effort codes in `best_effort_steps`.
- After the seed: `seed_commit`, `seed_taken_at`. At the end it deletes the Processes marked `removing`.

## On failure (Orbit's rules)

- No seed is taken, so clones keep starting from the last deployed commit. Nothing is restored.
- A failed start or fetch changes no workspace; its code names the phase (`instance.container_start_failed`,
  `instance.container_fetch_failed`).
- Automatic deployment applies its [retry policy](/api/instance/auto-deploy-enable) to the failed commit. A dirty checkout or diverged branch blocks the commit immediately. A manual deploy pauses automatic deployment until it is enabled again.

## Deviations

- HTTP/MCP caller; no node-access check by WireGuard identity.
- No sleep/wake, asleep marker, app-account swap, `php` phase, nested fleet refresh or proof seed hold: Omega has none of
  them in slice 2.
- Phpactor index: ported as in Orbit (before the seed retake, low priority, fingerprint skip) in slice 4 with the Project
  import. Decided by Nick, 2026-12-07; see [create-default](create-default.md#open-questions).
- One whole `instance.deploy` action; its progress and receipt name each step. The skip list comes from a read, not a
  run-folder file.

## Review notes on Orbit's chart

1. The probe answers "already past the commit", but the chart never draws that branch; it only points to
   `docs/cli/instance/deploy.mmd`. Draw the "nothing to deploy" outcome here; it is the common case for the automatic policy.
2. The `processes` phase restarts changed units, then the `seed` phase stops and starts all of them again. The first restart
   is wasted work on every deploy that changes a unit. Let the seed's start be the restart.
3. The `check` phase runs after the seed, so a deploy whose units fail after the seed restart has already replaced the seed
   with a broken one. Move `check` before the seed's rename (check `next-<commit>`'s container state, then rename), or keep
   the old seed until the check passes.
4. "Removes the unit and environment folder of a Process whose definition the Project removed" happens in the container, but
   the records are deleted only on success; a failed deploy leaves records `removing` with their units already gone. The
   chart should say what a retry does with them (Orbit: the next deploy removes them again; the records stay until success).

## Open questions

Original 2026-12-07 scope notes (operations & user-facing contracts). **Implementation mechanics are governed by [../architecture-charter.md](../architecture-charter.md)** (databases attached before setup steps, no 540s setup-step cap, no 10s dev `NRestarts` sleep, container-side `/__orbit/vite` in FrankenPHP).

1. **Clone during deploy.** Decided: keep Orbit's refusal (`instance.default_seed_in_flight`) for the whole deploy.
2. **Orders.** Decided: one whole `instance.deploy` action on the agent, sent as one JetStream order with one receipt (see
   [README](/design/flows#decided)). The steps above run inside it; the receipt and progress name the failed step.

## Built code compared

`origin/main` (`crates/agent/src/executor/instance/{machine.rs,phases.rs}`, `crates/gateway/src/operations/instances.rs`,
`crates/gateway/src/api/instances.rs`):

- **Matches:** `instance.deploy` is built for dev defaults, tracked in deployment history, and resumes across Gateway
  restarts. Clones from the default are refused while its deploy is in flight (`instance.default_seed_in_flight`). The
  agent runs `start`, `fetch` (verifying the branch's first-parent chain; `deployment.commit_not_on_branch`), `probe`
  (dirty -> `deployment.checkout_dirty`, wrong branch or diverged -> `deployment.branch_diverged`, ahead ->
  `deployment.commit_behind_checkout`; skips with `deployed: false` when already at `commit` with `seed-<commit>` and no
  `next-<commit>`), `checkout` (delta bundle, checkout as `agent`, manual cleanup keeps `.env` and ignored files,
  bounded 30 s geometric repack), `steps` (Project dev deploy steps, skipping unchanged steps via SHA-256 of Instance,
  command, and `inputs` object IDs in `/srv/workspace/.git/orbit-deploy-steps/done/<name>`, supporting `required: false`
  best-effort steps), `processes` (reconciling matching Project processes, marking removed ones `removing` and deleting
  them on success), `start_units`, `check` (runs before the seed retake so broken units never replace the seed, adopting
  review note #3), and `seed` (always retakes `seed-<commit>` through `next-<commit>` with `/etc/<prefix>/seed-manifest.json`,
  restarts units and waits active, deletes older seeds).
- **Differs:**
  - Runs as one whole `instance.deploy` action on the agent rather than one order per phase or step (as decided).
  - No `php_index` phase yet and no `php` link/settings phase (the runtime folder holds one PHP build).
  - `start` starts a stopped container directly rather than waking through the power helper (`instance.sleep` and
    `instance.wake` exist as separate Operations).
