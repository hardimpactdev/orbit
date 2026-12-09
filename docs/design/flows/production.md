# Production Instance: create, deploy, roll back

A production Instance runs in release containers on an app-prod node, in the Incus project `orbit-releases`:

| Container | Name | Role |
| --- | --- | --- |
| Preparation | `prepare-instance-<id>` | Off traffic. Builds each release, then sleeps (frozen to swap) or stops |
| Candidate (`hot`) | `instance-<id>-<sha12>` | Clone of the sealed build, checked privately |
| `live` | `instance-<id>-<sha12>` | Serves; `boot.autostart=true`; runs the Processes and timers |
| `old` | `instance-<id>-<sha12>` | Previous live, stopped, kept for rollback |

Persistent data lives on the custom volume `instance-<id>-shared` at `/srv/shared`. On the node,
`/var/lib/orbit/production/<id>/` holds `live` (link to the serving container), `upstream` (the live release's bridge
address and port 8080, which the Instance's Caddy routes dial as `{file.<path>}` and Caddy reads per request; absent before
the first release, when the routes answer 503 `Orbit Route unavailable`), `.release/inventory.json` (`live`, `old`) and `.release/operation.json` (the open
release's journal).

Orbit's three charts are copied below. Orbit's `deploy-production.mmd` and `rollback-production.mmd` are short (one arrow per
release phase), so the copied charts expand each phase from the Swamp workflow and its phase script, in the same order. The
rollback follows the gateway-rust design chart, which already split Orbit's rollback into signed orders. Changes are marked
`deviation:`.

Orbit sources read:

- `docs/cli/instance/container/create-production.mmd`, `deploy-production.mmd`, `rollback-production.mmd` (copied)
- `docs/reference/production-containers.md` (states, deploy, rollback, capacity, codes)
- `workflow-production-release.yaml`, `workflow-production-release-activate.yaml` (step order, guards)
- `instance-release-phase.py` (phases `build`, `clone`, `park-preparation`, `ready`, `switch`,
  `public-ready`, `switch-back`, `after`, `quiesce`, `retire`, `release-unused`, `readback`)
- `release-container.py` (`candidate`, `wake`, `sleep`, `rest`, `stop`, `address`, `forget`)
- branch `feat/gateway-rust-migration`: `apps/gateway-rust/instance-release-power/deploy.mmd`, `rollback.mmd`,
  `rollback-review.md`, `src/families/instance/rollback.rs` (the retained-container rollback as a receipt plan)
- `apps/agent` primitives on main

## Create

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/instance/container/create-production.mmd.
  %% kind: instance.create (app-prod)
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-prod agent
  C->>G: instance:clone CANDIDATE NODE NAME
  %%> decided: as Orbit, instance:clone CANDIDATE builds the production Instance (no deviation)
  Note over G: Validate, reserve Instance<br/>render .env · Route
  %%> Requirements: an active app-prod Node with the release pool; no production Instance of the Project on it; the domain is free
  %%> Records: the Instance, its environment, its Process and Schedule copies, its Route, the rendered .env kept for the first deploy
  %%> decided: candidate source check as Orbit; SQLite copy as Orbit
  G-->>C: 202 Accepted
  G->>B: Create storage volume
  B->>A: incus.volume.ensure (new: empty fs volume) · file.ensure(at volume) folders · Instance folder
  %%> creates instance-<id>-shared with each shared path as a folder and the Instance's folder; its routes answer 503 until the first release
  G->>B: Publish the Route
  B->>A: route.caddy_converge
  %%> deviation: the agent loads the node's whole Caddy JSON configuration through admin.sock; the Instance's routes answer 503 until the first release. TLS as Orbit's Route family does it (decided)
  alt all orders pass
    Note over G: Instance active · no release
  else an order fails
    Note over G: Keep Instance reserved<br/>retry repeats only what is missing
  end
```

## Deploy

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/instance/container/deploy-production.mmd, each arrow expanded from workflow-production-release(.activate).yaml and instance-release-phase.py.
  %% kind: instance.deploy (app-prod)
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-prod agent
  participant K as Release containers
  C->>G: instance:deploy INSTANCE [commit]
  G->>G: Hold the Instance<br/>record its admitted commit
  %%> plan: routes, health path (/up or /), PHP version, shared paths, storage links, .env, units, before/after steps, expected live; its digest is fixed for retries
  %%> refuses a commit already live or old (deployment.selection_invalid); host paths are rewritten or refused (deployment.host_path_unsupported)
  %%> deviation: no "first host migration" note: Omega has no host-checkout production Instances
  G->>B: Verify target and source<br/>check room for the release
  B->>A: release.capacity.read (new) · git.fetch
  %%> the Gateway checks RAM, swap and pool against Orbit's formulas; refuses deployment.node_capacity
  %%> deviation: the agent only reads the figures; the Gateway does the arithmetic (Orbit's phase script did both on the Node)
  G->>B: Build in preparation<br/>apply deploy steps and seal
  B->>A: journal (file.ensure) · incus.instance.ensure prepare (from image or wake) · incus.device.ensure /srv/shared + runtime
  B->>A: git.bundle.ensure · git.fetch(at) · git.checkout(at) · dotenv.ensure(at) · file.ensure(at) links, FrankenPHP config, units disabled
  loop each before_activation step
    B->>A: instance.run_step (new) as orbit
  end
  B->>A: release.digest.read (new) · incus.config.ensure seal keys · incus.snapshot.ensure built-<op>
  G->>B: Clone the sealed build
  B->>A: incus.instance.ensure (source built-<op>, autostart false, role candidate) · incus.snapshot.ensure absent · release.digest.read
  %%> the candidate's digest must equal the artifact (deployment.selection_invalid)
  par
    G->>B: Sleep preparation<br/>reclaim memory to swap
    B->>A: sleep (power family), or incus.instance.ensure stopped without swap
  and
    G->>B: Check candidate readiness
    B->>A: incus.instance.read · git.worktree.read(at) · file.read(at) public/storage · systemd.unit.ensure(at) FrankenPHP · php.extensions.read(at) · http.probe ×3
    %%> three consecutive exact 200 on /up through the bridge address with each Route's Host, 5 s each, 60 s total; no PCOV or PHP Data Bridge
  end
  G->>B: Switch Instance Routes<br/>hand over Processes and Schedules
  B->>A: Caddy switch under the agent's admin mutex · replace the upstream file (first release patches the routes) · then the live link · restore on failure
  B->>A: incus.config.ensure B autostart false · systemd.unit.ensure(at) stop B timers, then B Processes · enable and start A units · A autostart true
  %%> deviation: the switch is several orders under one Gateway fence, as gateway-rust's rollback plan does, not one phase-script call; a failure after publication runs restore orders
  G->>B: Verify the public release
  B->>A: http.probe each Route over HTTPS · systemd.unit.read(at) · config.apply inventory (live = commit, old = B)
  alt public check fails
    G->>B: Switch back
    B->>A: restore orders: B units and autostart, upstream and link back, reload, verify
  else passes
    loop each after_activation step
      B->>A: instance.run_step (new) in live
    end
    G->>B: Drain and stop old live<br/>retain it stopped for rollback
    B->>A: systemd.unit.ensure(at) stop B web · tcp.send_queue.read (new) until drained or 600 s · incus.instance.ensure B stopped · delete the earlier old
  end
  G->>B: Release unused candidate (always)
  %%> not verified: drain and delete this operation's candidate and built-<op>, park preparation
  G->>B: Read live and old commits (always)
  B->>A: file.read inventory, live link, upstream · incus.instance.read live
  A-->>G: Verified release receipt<br/>Node, Instance, commit and digest
  G-->>C: Record the result<br/>verified live and rollback commits
```

## Roll back

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/instance/container/rollback-production.mmd, expanded as gateway-rust's rollback.mmd and rollback.rs do.
  %% kind: instance.rollback
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-prod agent
  C->>G: instance:rollback INSTANCE
  G->>G: Hold the Instance<br/>confirm its rollback commit
  G->>B: Confirm current live<br/>check retained commit
  B->>A: file.read live link · file.read inventory · file.read upstream · incus.instance.read live and old
  %%> refuses rollback.release_not_retained when old is absent; deployment.selection_invalid when the link, inventory and upstream disagree
  G->>B: Start the stopped old<br/>apply current environment
  B->>A: incus.instance.ensure running · dotenv.ensure(at) · laravel.config.cache (new) · file.ensure(at) units · systemd.manager.ensure(at)
  G->>B: Check candidate readiness
  B->>A: git.worktree.read(at) · systemd.unit.ensure(at) web · php.extensions.read(at) · http.probe ×3
  %%> skips the public/storage check: the retained release already served with its own link
  G->>B: Switch Instance Routes<br/>hand over Processes and Schedules
  B->>A: as for deploy
  G->>B: Drain and stop old live<br/>retain it stopped for rollback
  B->>A: as for deploy; the rolled-away live becomes the new old
  G->>B: Read live and old commits
  A-->>G: Verified release receipt
  G-->>C: Record the result<br/>pause automatic deploys · block the rolled-away commit
```

No capacity check, fetch, build, deploy steps or database restore. A failure before the switch drains the old container
again and stops it, so it stays the rollback target.

## Orders

Names are Orbit's primitives on main (`apps/agent`) or in gateway-rust's rollback plan. **(new)** marks one Omega must add.

| Phase | Orders | Check | Reports | Repeat |
| --- | --- | --- | --- | --- |
| Volume (create) | `incus.volume.ensure` **(new: empty fs volume)**; `file.ensure` folders; Instance folder | Volume and folders exist | Volume and folder | Yes |
| Capacity | `release.capacity.read` **(new)**: MemAvailable, swap, pool free, cgroup memory of preparation and live | Figures readable | Figures; the Gateway decides | Yes (read) |
| Journal | `file.ensure` `.release/operation.json` with the operation, commit and plan digest | Another operation's journal refuses `deployment.selection_invalid` | — | Yes |
| Prepare | `incus.instance.ensure` (create from image **(new source)** or wake: `wake`); `incus.device.ensure` volume and runtime; git bundle and checkout (at); `dotenv.ensure` (at); `file.ensure` (at) links, FrankenPHP config, units | `HEAD` equals the commit; units present, disabled | Units | Yes |
| Before steps | `instance.run_step` **(new)** as `orbit` | Exit 0 when required | Exit code | Yes per step |
| Seal | `release.digest.read` **(new)**; `incus.config.ensure` seal keys; `incus.snapshot.ensure` `built-<op>` | Digest `sha256:…` | Artifact, size | Yes |
| Candidate | `incus.instance.ensure` from `built-<op>` (`--stateless`, autostart false); `incus.snapshot.ensure` absent; `release.digest.read` | Digest equals artifact | Name | Yes |
| Park | `sleep` (power), or `incus.instance.ensure` stopped on a swapless node | Frozen with swap, or stopped | Outcome | Yes |
| Ready | `incus.instance.read`; `git.worktree.read` (at); `file.read` (at); `systemd.unit.ensure` (at); `php.extensions.read` **(new)**; `incus.instance.read` address; `http.probe` (Host header, exact 200) ×3 | As in the chart | Address | Yes |
| Switch | Caddy switch under the admin mutex (replace the `upstream` file Caddy reads per request, no reload; the first release patches the routes), guarded link, rollback on failure; `incus.config.ensure`; `systemd.unit.ensure` (at) per unit | Switch applied; units in their states | Switched | Yes |
| Public | `http.probe` per Route; `systemd.unit.read` (at); `config.apply` inventory | 200 per Route | Verified | Yes |
| After steps | `instance.run_step` in live | Exit 0 when required | Exit code | Yes per step |
| Drain and retire | `systemd.unit.ensure` (at) web stop; `tcp.send_queue.read` **(new)**, resent while queued, 600 s bound; `incus.instance.ensure` stopped; `incus.instance.ensure` absent for the earlier old | Previous stopped | Retired | Yes |
| Release unused | `incus.instance.ensure` absent candidate; `incus.snapshot.ensure` absent; park | — | Cleaned | Yes |
| Readback | `file.read` inventory, link, upstream; `incus.instance.read` | Consistent selection | `live`, `old`, address, artifact | Yes (read) |

## What the Gateway records between orders

- The plan digest at admission, every order's receipt in the step rows.
- After the seal: artifact and build size (used by the next capacity check).
- After readiness: the candidate address.
- After the public check: the release is verified; a later failure leaves the new live serving.
- From the readback only: `production_release` (serving and rollback commits, artifact). Missing gives
  `deployment.selection_unconfirmed`; a new deploy adopts the release.
- Schedules get their triggers once a live release exists.

## On failure (Orbit's rules)

- Before or during the switch: the previous live keeps serving; the candidate and `built-<op>` go; preparation parks.
- Public check fails: switch back restores the previous live.
- During after steps, quiesce, drain or retire: the new live keeps serving.
- Codes: `deployment.node_capacity`, `deployment.not_ready`, `deployment.selection_invalid`, `deployment.step_failed`,
  `deployment.switch_failed`, `deployment.selection_unconfirmed`, `rollback.release_not_retained`.

## Deviations

- None for how the Instance is made: `instance:clone` from a candidate, as Orbit (decided).
- HTTP/MCP caller; no node-access check by WireGuard identity.
- Orders over NATS instead of Swamp ssh calls to `orbit-production-release-phase`; each phase became primitives, as
  gateway-rust's rollback plan does.
- The capacity arithmetic moves to the Gateway; the agent only reads figures.
- No host-checkout migration (`migrate-production.mmd`) and no first-host-migration branch: Omega has no host checkouts.
- Release pool: btrfs on the nested app-prod in slice 2 (Orbit's nested proof nodes also use btrfs); Omega's own names.

## Review notes on Orbit's charts

1. `deploy-production.mmd` and `rollback-production.mmd` draw one arrow per phase and say nothing about failure. The real
   rules (previous live keeps serving before the switch; switch back after a failed public check; new live keeps serving
   after) live only in the reference page and the phase script. The charts should draw those branches.
2. The Swamp workflow's `Switch back` is guarded by `kind == "gateway.release"`, so it is skipped for Gateway releases and runs
   for Instances; the chart never says that Instances switch back and the Gateway does not.
3. `Run after activation steps` is guarded by `kind != "instance.deploy"`, so it runs only for `instance.deploy`: a rollback
   correctly runs none, but the chart's "Hand over" arrow hides that after steps exist at all.
4. From gateway-rust's `rollback-review.md`: Orbit's `ProductionContainerRelease::apply` accepts an unchanged previous live on
   a failed run and records `selected_release` without a switch; Orbit's probe accepted any 2xx, not exact 200; the rollback
   lacked a guest dotenv write, a guest manager reload and a PHP-extension read; "Hand over" is neither one call nor one order.
5. The deploy refuses a commit that is already `old` but the chart does not show it; a caller learns about `instance:rollback`
   only from the error.
6. `instance-release-phase.py` captures `orbit-schedule-*.service` units with the previous live's work, and `restore_work`
   starts the active ones on a switch back. `stop_work` never stops them, so the run either still runs (no-op) or already
   finished (the run repeats).

## Open questions

Original 2026-12-07 scope notes (operations & user-facing contracts). **Implementation mechanics are governed by [../architecture-charter.md](../architecture-charter.md)** (Caddy `admin.sock` JSON switch instead of `upstream.caddy`, real RSS + ZFS capacity check, immutable `app-prod` base-image runtime, no double 50k-file SHA-256 digest or 600s `ss` drain loop).

1. **How a production Instance is made.** Decided: as Orbit. A new production Instance comes from a candidate through
   `instance:clone`, built the Orbit way in the production flow's slice. The `instance:create` deviation in the chart is
   withdrawn.
2. **Upstream file against Omega's whole-site render.** Decided: as Orbit. The per-Instance `upstream.caddy` stays the
   switch's own file; the Route render only adds its `import` line. The Gateway never renders the upstream address into the
   site. Superseded 2026-12-08 by the Caddy admin socket: the switch replaces `<id>/upstream`, which the routes dial as
   `{file.<path>}`, and the Gateway still never sends the release's address.
3. **TLS for the production site.** Decided: as Orbit's Route family does it.

## Built code compared

`origin/main` (`crates/agent/src/executor/instance/release/`, `crates/gateway/src/operations/{production.rs,auto_deploy.rs}`,
`crates/gateway/src/api/instances/{production.rs,deploy_steps.rs,deployments.rs,deployment_source.rs,environment.rs}`):

- **Matches:** `instance:clone` from a candidate (source check, volume, Route answering 503 until the first release); `instance:deploy`
  with capacity check (the agent reads figures, the Gateway runs Orbit's arithmetic), branch-head resolution in the
  Gateway when `commit` is omitted on later deploys (`crate::source::head`), build with `before_activation` deploy steps,
  seal, clone with digest check, attachment access (`access` hosts lines, ACLs, and trust store), readiness (3× exact 200
  with each Route's `Host`), switch through the `upstream` file Caddy reads per request (no reload), handover of Processes, public check, switch back, `after_activation` deploy steps in live
  (tracked in `started_steps` so an interrupted step never runs twice), drain (600 s bound) and retire, `release_unused`
  after every Operation, and readback after every deploy and rollback; `instance:rollback` over the same switch,
  `config:cache` refresh, checks, and retire (pausing automatic deployment and blocking the rolled-away commit);
  production `env:sync` (`env.sync`); automatic every-minute deployment (`operations/auto_deploy.rs`); resumable
  `operation.json` journal with abandoned-Operation recovery, and Gateway startup resume for `instance.clone`,
  `instance.deploy`, `instance.rollback`, and `env.sync`.
- **Differs:**
  - The phases run inside one whole action (`instance.deploy` / `instance.rollback` with `"flavor": "production"`), not
    one order per phase (as decided).
  - Preparation freezes into swap between deploys (`park_preparation` in `release/node.rs`, via `orbit-power`), falling
    back to stopping when swap is absent or full; `wake_preparation` thaws a frozen preparation container instead of cold-booting it.
  - The shared volume uses `orbit-incus`'s `volume_ensure` with an empty-volume branch, and release containers share the
    default unprivileged ID map (`<prefix>-releases` admits `unprivileged` containers) so every release mounts the one
    shared volume.
  - SQL listeners and checks and Vite+ are not built yet.
  - Processes and Schedules follow the live container: each release installs the Processes and the Schedules' timers
    disabled; the switch disables the previous timers, stops its Processes and enables the running ones in the new
    live. `process:*` and `schedule:*` act on the live release (`"flavor": "production"`, under the release lock);
    before the first release they only record. Clone records the Project schedules naming `production`.
  - The handover follows Orbit's `stop_work`: timers close first and a Schedule run that started finishes on its own
    (the earlier 120 s wait for it is gone). A Schedule's service is not captured for a switch back, so a switch back
    never repeats a finished run (Orbit captured it; review note 6).
  - Capacity reservations as Orbit's `reserve`, kept by the Gateway (it does the arithmetic): under one lock a deploy
    counts the other running deploys' reservations on its node, reserves its RAM need less the 1 GiB headroom and its
    pool need, and frees them when its release ends. Orbit re-measured preparation mid-build; Omega reserves once.
  - An interrupted `before_activation` build step runs again (off traffic), as the development deploy does; Orbit refused
    it. (`after_activation` steps tracked in `started_steps` are never repeated.)
  - Deploy and rollback select only the Instance's `active` Routes (via `api::routes::published(..., &[])`, failing with
    Orbit's `deployment.route_unavailable` before contacting the node when none are active). Readback and Process
    updates commit in one transaction (`operations::processes::record_result`): when the new release serves (including a
    failure after switching), planned Processes become `active` with their new specs and removed Project processes go;
    when the previous release still serves, existing records stay untouched and only newly created `creating` rows go.
