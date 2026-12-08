# Upgrades: the contract the Gateway needs

The agent side is built and proven. Nick decided on 2026-12-07 that a Process is upgraded where its version lives:

- **docker Process:** the image is the version. `process.update` with a new image pulls it, replaces the container,
  checks it, and switches back to the previous container on failure.
- **systemd Process running a Tool's program:** the Process names the Tool (optional `tool` field on the Gateway's
  record). `tool.update` and `tool.converge` install the new version, restart and check every Process on the node that
  uses the Tool, and roll the Tool back on failure.
- **systemd Process running the app's code:** follows the Instance's code. Nothing here.

ADR 0273's process artifacts (`process:artifact:*`, `process:upgrade`) are replaced by this. There is no
`process.upgrade` action.

## One step: restart, check, roll back

`crates/agent/src/executor/processes/check.rs` is the one step both paths use, after the switch to the new version:

1. Restart each Process in order (a docker Process is started by its replace, so its restart does nothing).
2. Check it: running within 30 s; still running 5 s later with the same start (a unit's `NRestarts` and main process
   start time, a container's `StartedAt`); then its own `health_check`, when it has one, exits 0 within its
   `timeout_seconds` (default 30, tried each second, each try limited to 10 s).
3. On the first failure, switch back to the previous version and restart and check every Process again.

## Tool actions

`tool.install`, `tool.update` and each Tool in `tool.converge` take an optional `processes` list: the Processes on this
node whose systemd unit runs the Tool's program.

```json
{
  "id": 12,
  "manager": "release",
  "package": "conn-server",
  "desired_version": "0.7.2",
  "package_owned": true,
  "release": {"url": "https://…/conn-server.tar.gz", "sha256": "<64 hex>", "source": "conn-server/conn-server"},
  "processes": [
    {"process_id": 5, "name": "svc"},
    {"process_id": 9, "name": "worker", "instance_id": 4,
     "health_check": {"command": ["/usr/bin/curl", "-fsS", "http://127.0.0.1:8080/up"], "timeout_seconds": 20}}
  ]
}
```

- Each Process is its unit `<prefix>-process-<id>-<name>.service`, on the node or (with `instance_id`) in that
  Instance's container. The unit must carry the Process's marker, as for `process.restart`.
- The step runs only when the write changed the Tool (`outcome: applied`). `unchanged` restarts nothing.
- The Gateway computes the list: every Process on the node whose `tool` names this Tool, is `active` and meant to run,
  on the node or on an `active`, awake Instance (a production one with a live release). It sends `[]` or leaves it out
  when none does.
- The agent resolves every listed Process before it changes anything. A container that is gone or stopped refuses the
  write (`tool.invalid`) with the Tool unchanged. Every error after the switch switches back, and the folder the link
  points at is never removed.
- `health_check.command` runs without a shell, as root, on the node or in the Instance's container. It carries no
  secret.

How the Tool goes back:

| Manager | Switch back |
| --- | --- |
| `release` | The link moves back to the previous version folder (always kept) and the Tool's `unit`, if any, restarts. On a first install the link is removed. The failed version's folder is removed. |
| `apt` | The previous version is installed again, only when `apt-cache madison` still lists it. Otherwise `tool.rollback_unavailable`: the new version stays. |

New error codes:

| Code | Meaning |
| --- | --- |
| `tool.upgrade_rolled_back` | A Process failed its check on the new version. The previous version is back and every Process passed its check on it. The detail names the Process and why. |
| `tool.rollback_unavailable` | A Process failed its check, and apt no longer offers the previous version (or there was none). The new version stays. The node needs a person. |
| `tool.rollback_failed` | The switch back failed, or a Process failed its check on the previous version too. The node needs a person. |
| `tool.invalid` | A `processes` entry is not a valid Process unit name or health check, or its Instance has no container. |

The Gateway records `desired_version` only after an `ok` answer. On `tool.upgrade_rolled_back` it keeps the previous
version as installed. On the other two it marks the Tool as failed and alerts.

## `process.update` (docker)

`process.create` and `process.update` take a docker Process when `runtime` is `docker`. Docker Processes run on the
node only (no `instance_id`).

```json
{
  "process_id": 7,
  "name": "redis",
  "runtime": "docker",
  "image": "redis@sha256:<64 hex>",
  "environment": {"REDIS_PASSWORD": "…"},
  "mounts": [{"type": "volume", "source": "orbit-process-7-data", "target": "/data"}],
  "ports": [{"host_ip": "127.0.0.1", "host_port": 6379, "container_port": 6379}],
  "restart_policy": "unless-stopped",
  "health_check": {"command": ["redis-cli", "ping"], "timeout_seconds": 15},
  "start": true
}
```

- `image` is pinned: `repository@sha256:<digest>`. The Gateway resolves a tag to a digest before it sends it.
- The container is `<prefix>-process-<id>-<name>`, with labels `orbit.managed=true`, `orbit.container.kind=process` and
  `orbit.process.id=<id>`. A container of that name without them is refused (`process.name_collision`).
- `environment` goes to the root-only file `/etc/<prefix>/processes/<id>.env` and reaches Docker only as the create
  request's `Env`. Never in an argument or a log.
- `mounts` and `ports` take `orbit-docker`'s create shape. `restart_policy` is `no`, `always` or `unless-stopped`
  (default).
- `health_check` runs in the container (`docker exec`). When the image (or container) defines a Docker `HEALTHCHECK`,
  the shared check also waits for its status to read `healthy`, within the `health_check`'s timeout or 30 s.
- `previous_health_check` (optional on `process.update`) is the previous spec's `health_check`, used when verifying the
  restored container after a rollback so a changed health check never breaks rollback verification.
- On an app-dev node (the agent holds the `app-dev` role mark) `always` becomes `unless-stopped`, as Orbit maps it for
  on-demand Processes.

`process.create` pulls the image and creates the container (or converges it). `process.update` needs the container
(`process.not_found`) and:

1. pulls the image;
2. creates the replacement beside the current container, stops the current one and parks it under a backup name, and
   moves the replacement onto the name (`orbit_docker::container_update`);
3. when `start` is true, runs the shared check; on success removes the parked container, on failure removes the
   replacement and puts the parked container back on its name with its id, settings and writable layer, started again.

A replacement that exits before Docker reads it back is switched back by the replace itself; that answers
`process.upgrade_rolled_back` too, once the previous container reads back as it ran before.

Result: `{container, image, previous_image, outcome: "applied" | "unchanged", state}`.

| Code | Meaning |
| --- | --- |
| `process.upgrade_rolled_back` | The new image failed its check; the previous container runs again. |
| `process.rollback_failed` | The switch back failed or the previous container does not run as before. Needs a person. |
| `process.converge_failed` | A pull or replace step failed before any switch (the detail is the `docker.*` code only). |
| `process.invalid` | Unpinned image, bad environment key or value, bad health check, or `process.update` for a systemd Process. |

A systemd Process changes its unit with `process.create`; `process.update` refuses it.

## The other process actions (docker)

`process.start`, `process.stop`, `process.restart`, `process.destroy` and `process.logs` take a docker Process with
`runtime: "docker"`. Each acts only on a container that carries the Process's labels (`process.name_collision`
otherwise, `process.not_found` when there is none).

```json
{"process_id": 7, "name": "redis", "runtime": "docker"}
{"process_id": 7, "name": "redis", "runtime": "docker", "lines": 200}
```

| Action | What it does | Result |
| --- | --- | --- |
| `process.start` | Starts the container. | `{container, state}` |
| `process.stop` | Stops the container, which stays (its stop timeout is the container's own). | `{container, state}` |
| `process.restart` | Restarts the container and reads back a newer run. | `{container, state}` |
| `process.destroy` | Removes the container and every container with the Process's labels (a previous container an interrupted update parked), running or not, and the env file. Volumes stay, named and anonymous, as Orbit's `docker container rm --force` kept them. A repeat answers `removed: false`. | `{container, removed, parked_removed}` |
| `process.logs` | The newest `lines` (1 to 1,000) lines, newest first, each with Docker's timestamp. A line over 256 KiB is cut there and followed by `[orbit] message cut at 256 KiB` under its message; the read stops at 1 MiB. Not redacted, as a unit's read is not. | `{container, output}` |

Failures keep the systemd codes: `process.start_failed`, `process.stop_failed`, `process.restart_failed`,
`process.remove_failed`, `process.logs_failed`; the detail is the `docker.*` code only.

A live stream of a docker Process is one `log.streams_apply` entry with a `docker` source:

```json
{"id": "<32 hex>", "lines": 100, "source": {"type": "docker", "process_id": 7, "name": "redis"}}
```

The agent sends the newest `lines` lines, then follows. When the container stops or restarts it reads again every 2 s
and resumes after the last line sent. Lines are cut and redacted by the stream rule, as for a unit. A container of that
name that loses the Process's labels ends the stream (`source_unavailable`).

## What the Gateway does

- Add an optional `tool` (Tool id) to a systemd Process record. Send the Processes that name a Tool in its
  `tool.update` and `tool.converge` params.
- Store a docker Process's `image` (pinned), `mounts`, `ports`, `restart_policy`, `environment` (secret) and
  `health_check`. `process:update` with a new image starts a `process.update` Operation.
- Drop ADR 0273's process artifacts, `process:upgrade` and the daily release check.
- Send `runtime: "docker"` in the start, stop, restart, destroy and logs params of a docker Process, and a `docker`
  source for its log stream.

## Not built here

- Old images are not removed after an update. Orbit has no rule that removes a Process's previous image, so it stays on
  the node (it also lets a later update switch back without a pull).
- A lost receipt of `process.restart` restarts the container again when the order is sent again, as `systemctl restart`
  does. The old agent's journalled restart record is not ported.

## Proof (2026-12-07)

A throwaway Ubuntu 26.04 Incus container on Beast (`mvrbr0`) ran `nats-server -js`, Docker 29.1 and the agent under
`orbit-agent.service`. A small driver made the orders and receipts streams and the node consumer as the Gateway does,
and sent each order over JetStream. Release tarballs came from a local HTTPS server with a throwaway CA.

1. `tool.install` of release Tool `upg-tool` 1.0.0 and `process.create` of systemd Process 5 running
   `/opt/orbit/tools/bin/upg-tool`: active, running `upg-tool-v1.0.0`.
2. `tool.update` to 1.1.0 with `processes: [5, health_check pgrep]`: `applied` in 5.4 s; the Process runs
   `upg-tool-v1.1.0`.
3. `tool.update` to 1.2.0, whose binary exits at once: `tool.upgrade_rolled_back: orbit-process-5-svc.service stopped
   or restarted within 5 s` after 10.6 s. The link points at 1.1.0 again, the 1.2.0 folder is gone, and the Process runs
   `upg-tool-v1.1.0` (journal: three `1.2.0 starting`, then `1.1.0 starting`).
4. Docker Process 7, `redis:7.4-alpine` by digest, a volume at `/data` and one key written.
5. `process.update` to `redis:8.2-alpine` by digest: pulled, replaced, checked (`redis-cli ping`), `applied` in 8.1 s.
   The key is still there.
6. `process.update` to `busybox` by digest (its container exits at once): `process.upgrade_rolled_back`; the container
   is the previous one (same id), on 8.2, running, with the key. The same 8.2 spec again: `unchanged`.
7. The env file is `600 root`; the agent's log, the agent's and the container's command lines hold no secret.

The container was deleted afterwards. A container that starts and then keeps restarting is covered by unit tests only.

## Proof of the docker actions (2026-12-07)

A throwaway Ubuntu 26.04 Incus container on Beast (`mvrbr0`) ran `nats-server -js`, Docker 29.1.3 and the agent under
`orbit-agent.service`; orders went through the orders stream and receipts came back on the receipts stream.

1. `process.create` of docker Process 7, `redis:7.4-alpine` by digest, a volume at `/data`, a secret in `environment`:
   running in 2 s; one key written.
2. `process.stop`: `exited`, same container id. `process.start`: `running`, same id. `process.restart`: `running`, same
   id, a later `StartedAt`. The key is still there.
3. `process.logs` with `lines: 4`: four redis lines, newest first, each with Docker's timestamp. Process 9:
   `process.not_found`.
4. `log.streams_apply` with a `docker` source and `lines: 3`: the three newest lines, then a `DB saved on disk` line, the
   shutdown lines of a `process.restart`, the new run's start lines (none twice), and another save.
5. `process.update` to an image that runs 2 s and exits, `restart_policy: always`, so Docker keeps restarting it:
   `process.upgrade_rolled_back: orbit-process-7-redis stopped or restarted within 5 s` after 14 s; the previous
   container (same id) runs again with the key.
6. `process.update` to the redis image with a Docker `HEALTHCHECK` that always fails:
   `process.upgrade_rolled_back: … Docker's health check is unhealthy` after 45 s; the previous container runs again.
7. `process.destroy`: `removed: true`; no Orbit container left, the volume `orbit-process-7-data` kept, the env file
   gone. A repeat answers `removed: false`.
8. The env file was `600 root`; the agent's log and every command line on the node held no secret.

The container was deleted afterwards. The `always` to `unless-stopped` mapping on app-dev is covered by unit tests only.
