---
title: "Production containers"
description: "Build each production Instance release in its off-traffic preparation container, clone the finished build, switch traffic to the ready clone, and keep the previous release stopped for rollback."
covers:
  - swamp/scripts/release-container.py
  - apps/gateway/app/Domain/Instances/Deployment/**
---

# Production containers

Production `app-prod` Instances (and container Gateways) deploy through the `production-release` Swamp workflow ([ADR 0263](/decisions/0263-run-production-releases-in-hot-live-and-old-containers)). Each release runs in an unprivileged Incus container inside project `orbit-releases` with only user `orbit`, no coding agent, no model route, and FrankenPHP in classic mode on port `8080` (no PCOV or PHP Data Bridge).

## Prepare the AppProd Node

Add or converge the role with `orbit node:role:add <node> app-prod [--converge --full]` to install the release controller, stock image, pinned static PHP runtime, bridge, egress proxy, and memory-reclaim service. Production Nodes require a ZFS Incus pool named `orbit-releases` (or an existing `orbit-instances` ZFS pool to create a child dataset); nested proof `app-prod` Nodes use btrfs instead. `dir` pools are refused.

Once a production Instance starts its first container deployment, `instance:destroy` and `instance:unregister` are refused so release storage cannot be orphaned. Deploy a new release after changing a Route domain or web root so FrankenPHP's config updates.

### The pinned runtime

The app-prod converge builds `/opt/orbit-production-runtime` from the recipe's runtime folder parts, less every part that the recipe marks `"dev_only": true` and its programs. Those are the development tools `laravel-lsp` and `phpactor`. The folder also leaves out `laravel-lsp-root`, the finder of the Laravel language server. A production release prepares no [PHP symbol index](/reference/development-containers#php-symbol-index). Development containers keep all three in `/opt/orbit-runtime`.

## Release states and records

Each Instance retains up to three containers between deploys (four briefly during cutover):

| Container | Name | Role |
| --- | --- | --- |
| Preparation | `prepare-instance-<id>` | Off-traffic build container; sleeps in swap between deploys via `orbit-instance-power --release` (or stops on swapless Nodes) |
| `hot` | `instance-<id>-<sha12>` | Candidate cloned from `prepare-instance-<id>/built-<operation>` for private readiness checks |
| `live` | `instance-<id>-<sha12>` | Serving release (`boot.autostart=true`), running FrankenPHP, Processes, and container timers |
| `old` | `instance-<id>-<sha12>` | Previous live release, stopped after drain (`boot.autostart=false`) for fast rollback |

On the Node, Orbit stores `/var/lib/orbit/production/<id>/live` (serving container name), `upstream.caddy` (bridge IP and port `8080`, imported by Caddy sites), `.release/inventory.json`, and `.release/operation.json`. Persistent data lives on custom volume `instance-<id>-shared`, mounted at `/srv/shared` in every container. The Gateway records serving and rollback commits in `instances.production_release` from bound Node receipts.

## Deploy

`instance:deploy` and automatic production deployments run one Operation per Instance:

1. **Check and wake:** Verifies the live link (`deployment.selection_invalid` on drift), runs the [capacity check](#capacity), and wakes or boots `prepare-instance-<id>`.
2. **Build and seal:** Attaches `/srv/shared` and the pinned runtime, checks out the commit, renders `.env`, runs `before_activation` steps as `orbit`, installs disabled units, and snapshots `built-<operation>`.
3. **Clone and sleep:** Clones `hot` from `built-<operation>`, deletes the transient snapshot, and freezes or stops `prepare-instance-<id>`.
4. **Readiness:** Verifies commit and digest, active `orbit-frankenphp.service`, three consecutive HTTP `200` replies on `/up` or `/` (60 s limit), valid `public/storage`, and no PCOV or PHP Data Bridge.
5. **Switch:** Journals the previous selection under the Node routing lock, updates `upstream.caddy` and `live`, and reloads Caddy (restoring the previous selection on failure).
6. **Handover:** Stops old timers, starts new timers, gracefully stops old Processes (120 s), starts running new Processes, and flips `boot.autostart`.
7. **After steps and retire:** Runs `after_activation` steps in the new live container, drains and stops the old container, and deletes the earlier `old` release.

Draining waits up to 600 seconds for queued send bytes to clear before stopping the old container and promoting any dependent ZFS releases. Warm `vendor` and `node_modules` directories stay across builds only when their inputs match. Readiness checks allow 5 seconds per HTTP request on `/up` (Laravel) or `/` (other apps).

## Rollback

`instance:rollback <instance>` starts the stopped `old` container (`rollback.release_not_retained` if absent), refreshes `.env` and database listeners, runs readiness checks (skipping `public/storage` validation), switches traffic and hands over work, stops the rolled-away live as the new `old`, pauses automatic deploys, and blocks the rolled-away commit. Rollback runs no deploy steps, performs no capacity check, and never restores database data.

An already converted Instance without database listeners, a separate testing environment or scheduled timers can use the opt-in Rust rollback plan. Before serving the retained release, the plan checks the live selector, release inventory, upstream, and sealed guest identities. It keeps the same Instance hold and confirms the selected release from fresh Node observations after handover.

After it points traffic at the retained release and before it records the new inventory, it reads the retained web unit and each running worker twice, 10 s apart. A unit that systemd restarted between the reads restores the live release, its workers and its publication with `deployment.not_ready`.

After a restore switches traffic back, the plan reads the live release's restored web unit and each running worker twice, 10 s apart. When they stay up, the Operation fails with the original error and `result.restored: true`. When one of them restarts between the reads, the Operation fails with `deployment.restore_unstable`, `result.restored: false` and `result.failed_step: Restore the serving release`. Traffic stays on the live release, and its record (`production_release`) is unchanged. The deployment row in [`instance:deployment:list`](/cli/instance/deployment-list) and [`instance:deployment:show`](/cli/instance/deployment-show) shows the same failed step with no selected release, so history never names it as confirmed. Fix the cause, then deploy again.

Orbit checks the retained release's full commit and sealed artifact before serving it. The former live release stops after the Route check and connection drain. The final inventory records that release as `old`.

## Sleep and wake

Preparation containers already sleep and wake via `orbit-instance-power --release`. Sleeping **live** production containers is **planned** ([ADR 0265](/decisions/0265-sleep-idle-production-containers)). An idle live container will sleep after one hour without stopping on full swap, while `never_sleep`, `keep_alive`, and attached Node services keep it awake. Caddy will hold visitor requests for up to 10 seconds during wake and return `503` with `Retry-After` on timeout or failure.

## Database and storage

Orbit derives each MySQL, PostgreSQL, or Redis/Valkey route from the Instance's Database attachment and binds a guest-loopback listener inside the container to the server's WireGuard or LAN port. Each attachment gets its own `127.64.x.y` listener derived from its attachment ID, so attaching another Database never moves an existing one, and `<PREFIX>_HOST` and `<PREFIX>_PORT` name that listener while credentials and the Valkey index stay as recorded.

A Redis/Valkey attachment must belong to a running Orbit-managed Valkey server that publishes container port `6379` on a private Node address. Preflight refuses each of these with `deployment.database_endpoint_unconfirmed` (409):

- An unmanaged, stopped, or public-only server.
- A Valkey LAN attachment whose Node has no LAN address.
- A non-empty `<PREFIX>_URL` or `<PREFIX>_SOCKET` for an attached Valkey prefix in the Instance or a Process environment.
- A Process `<PREFIX>_HOST` or `<PREFIX>_PORT`, even an empty one, other than the listener of an attachment that the serving release routes.
- A Process value that names a `127.64.x.y` or higher listener address the container does not route, such as one of a detached attachment.

An omitted Process key keeps the value from `.env`. `process:stop` and `process:destroy` skip the Process check, and so does a Schedule that installs only its own timer.

Detaching an attachment removes its listener.

Each confirmed serving receipt records the Valkey attachments, by attachment and connection, that its release serves. A rollback and `env:sync` route only those for the selected release, and leave the listener and keys of any other out of `.env` and `.env.testing`. A rollback also drops each managed Process key of such an attachment, such as its password, and keeps the Process's other keys. A connection that replaced the recorded one under the same attachment needs a deploy.

Preparation, `hot`, and rollback verify each attachment before cutover. SQL runs `SELECT 1`. Valkey runs `AUTH`, then `SELECT` for a non-zero index, and then `PING`, which may answer `NOPERM`. Every schema migration and queued job payload must be expand-only across one release so `live` and `old` both run safely against the current database.

Shared paths (default `storage`) symlink from the checkout into `/srv/shared`. For Laravel apps with `storage` shared, preparation automatically links `public/storage` to `../storage/app/public` when absent. Keep release-specific compiled views and caches off `/srv/shared`.

## Capacity

Before waking preparation, deploys and checkout migrations verify three host resources (refusing with `deployment.node_capacity`, which retries without counting toward automatic-deploy commit blocks):

- **RAM:** Covers `2 × working - prep_resident + max(0, live_need - live_resident) + 1 GiB` headroom, or `1 × working` in place of `2 × working` for a Gateway.
- **Swap:** On swap-enabled hosts, covers `working - prep_swap` for preparation reclaim (`0` on swapless hosts or for Gateways).
- **Pool space:** Covers release size plus `max(1 GiB, pool_total / 10)` headroom, plus shared data and SQLite copy size during a first checkout migration.

An Instance deploy reserves two extra working copies because preparation and a separate hot run beside live. On a forward Gateway release or the first move from the host, preparation itself becomes the candidate, so admission reserves one extra working copy. Rollback does not run this check. If a build is interrupted after preparation wakes, starting a rollback can briefly leave three containers running: live, preparation, and the rollback target.

The memory a release holds is its cgroup's `memory.current` less `active_file` and `inactive_file` from `memory.stat`. File cache on those lists is left out because the kernel drops it on demand and MemAvailable already counts it as free. Anonymous, shared, locked, socket and kernel memory count in full.

A running or frozen container is read from its own cgroup, plus its `memory.swap.current`. For such a container, a configured `limits.memory` counts when it is larger, and Incus must resolve it to a positive limit. A stopped container counts as holding no memory, and its configured limit is not reserved. A Gateway's first move sums the cgroups of `php8.5-fpm.service` and each active `orbit-*` unit whose working directory is the Gateway app.

The check refuses before anything wakes, with `deployment.node_capacity` or, for a Gateway, `gateway.release_node_capacity`, when a figure cannot be read or when the held memory of a measured active unit or running or frozen container is not positive. Container swap may be zero.

The release size is the largest known size. A deploy takes it from its recorded builds, its preparation container, and the legacy checkout on a first move. A Gateway takes the ZFS referenced size of its live container, which counts the blocks a clone shares with its origin. On its first move from the host, it sums the serving tree `/home/orbit/orbit` with its Composer dependencies, the web build `/home/orbit/web/current`, and the packed Git history of `/home/orbit/shared/orbit.git`. A Gateway without a positive measurement refuses with `gateway.release_node_capacity`.

## Host paths

Because release containers lack host install folders, admission rewrites exact literal host paths in Process commands, Process environments, and rendered `.env` files before deployment:

| Host path | Container path |
| --- | --- |
| `/usr/bin/php`, `/usr/bin/php<version>` | Runtime folder's matching PHP binary |
| `/opt/orbit/vite-plus/bin/<tool>` | `/opt/orbit-runtime/current/bin/<tool>` (except `chrome-headless-shell`) |
| `/opt/orbit/vite-plus/js_runtime/node/<version>/bin/{node,npm,npx}` | `/opt/orbit-runtime/current/bin/<tool>` when `<version>` matches the recipe Node |
| `/opt/orbit/chrome-headless-shell/<version-or-sha>/.../chrome-headless-shell` | `/opt/orbit-runtime/current/chrome-headless-shell/chrome-headless-shell-linux64/chrome-headless-shell` |
| Instance checkout or `/home/orbit-app-<project>/current` | `/srv/workspace/current` |

Any shell expansion, glob, mismatched Node version, or other path under `/opt/orbit/`, `/home/orbit-app-<project>`, or `/usr/bin/php` refuses with `deployment.host_path_unsupported`.

## First release and migration

### After a clone

[`instance:clone`](/reference/instance-cloning) leaves an **undeployed clone**: `<home>/releases/initial` at the clone's commit and `<home>/.env` (optionally `<home>/database.sqlite` via `--sqlite-source-path`), with no `<home>/current`. Its preview Route answers the fixed unavailable response, HTTP `503` with the body `Orbit Route unavailable`, and serves no file. Its first container deploy runs the checkout migration below and adopts the recorded checkout, `releases/initial`, after checking that the path it reads resolves to a directory directly inside `<home>/releases`. Placements without an existing checkout start directly with a fresh preparation container and empty `/srv/shared` volume.

The first deploy decides once, from the home, which of two cases it migrates:

| Case | On the Node | Commit read from | Restored means |
| --- | --- | --- | --- |
| Undeployed clone | no `<home>/current` | the recorded checkout | the preview answers its fixed unavailable response, behind the fence and after it is removed |
| Serving host checkout | `<home>/current` exists | what `current` selects | HTTP `200`, behind the fence and after it is removed |

A switch-back, and the restoration receipt after a failure before cutover, apply the same rule; any other answer, such as the same `502` as before, is not restored.

### Rollout

The first deploy of an undeployed clone runs in the release controller on the Node. An existing app-prod Node adopts a clone only after the Gateway is updated and the Node is converged with `orbit node:converge <node> --roles=app-prod`, which installs the new controller. Until then its first deploy fails at `Build the Instance release` with `deployment.step_failed`.

Release handover disables the outgoing Schedule timers before enabling the candidate's timers. Enabled ad hoc container Schedules are included with retained timers. A Schedule service already started runs independently of the trigger switch. For timer re-arm when a development deployment starts a quiesced guest, see [development deployments](/reference/deployments#development-defaults). [Container timers](/reference/schedules#container-timers)

### A checkout production Instance

The first container deploy of a host checkout builds the commit that the checkout serves (see the cases above), copies shared files and SQLite into `/srv/shared` while the checkout serves, and verifies `hot` privately. At cutover, Orbit fences routes with HTTP `503`, acquires the legacy Schedule lock, stops legacy PHP-FPM/Processes/timers, confirms SQLite did not change since backup, checks `hot` through Caddy, records the migration commit in the Node journal, and opens traffic.

After the fence and the stop of legacy work, and again just before the migration commit, Orbit checks that no process has `orbit-app-<project_id>` as its real, effective, saved or filesystem UID. A running one fails the cutover with `deployment.switch_failed`, and traffic returns to the checkout.

An interruption before the migration commit returns traffic to the host, restored as the table above says; an interruption after the migration commit recovers forward on the Node with:

```bash
sudo /usr/local/libexec/orbit-instance-release-phase recover <instance-id> <full-commit> <operation-id>
```

If the Gateway missed the terminal receipt (`deployment.selection_unconfirmed`), re-run `orbit instance:deploy <instance>` to adopt the recovered release and run any remaining `after_activation` steps without rebuilding or re-copying data.

## Failures and errors

Failures before or during `switch` keep the previous `live` serving and remove `hot`; failures during `handover`, `after_activation`, or `retire` leave the new `live` serving.

### Errors

Production container deploys and rollbacks report these error codes:

| Code | Cause |
| --- | --- |
| `deployment.host_path_unsupported` | Command or environment references an unmapped host path |
| `deployment.node_capacity` | Insufficient RAM, swap, or storage pool headroom on the Node, or a preparation or live container whose memory cannot be measured |
| `deployment.not_ready` | Candidate failed private readiness checks |
| `deployment.restore_unstable` | A rollback switched traffic back to the live release, but a restored unit restarted within 10 s; `result.restored` is `false` |
| `deployment.selection_invalid` | Live link, inventory, or `after_activation` step order drifted, or the commit is already retained as `live` or `old`: a new deploy needs a distinct commit, and `instance:rollback` selects `old` |
| `deployment.selection_unconfirmed` | Gateway has no confirmed release receipt after recovery; re-run `instance:deploy` |
| `deployment.step_failed` | A deploy step failed |
| `deployment.switch_failed` | Caddy validation or reload failed during cutover, or a process still ran as the checkout's account at a [first cutover](#a-checkout-production-instance) |
| `rollback.release_not_retained` | No stopped `old` release exists |
