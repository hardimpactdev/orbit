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
- The Gateway computes the list: every Process on the node whose `tool` names this Tool. It sends `[]` or leaves it out
  when none does.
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
- `health_check` runs in the container (`docker exec`).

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

## What the Gateway does

- Add an optional `tool` (Tool id) to a systemd Process record. Send the Processes that name a Tool in its
  `tool.update` and `tool.converge` params.
- Store a docker Process's `image` (pinned), `mounts`, `ports`, `restart_policy`, `environment` (secret) and
  `health_check`. `process:update` with a new image starts a `process.update` Operation.
- Drop ADR 0273's process artifacts, `process:upgrade` and the daily release check.

## Not built here

- Docker's own `HEALTHCHECK` status is not read; use `health_check`.
- `process.start`, `stop`, `restart`, `destroy` and `logs` of a docker Process. They come with docker Processes in the
  Gateway.
- Old images are not removed after an update.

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
