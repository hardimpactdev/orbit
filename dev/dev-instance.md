# Omega dev Instance (outer container)

Status on 2026-12-07: **ready**. Instance 4401 runs on Beast with nested Incus working. No inner fleet exists yet.

## Instance

- Orbit Instance **4401**, `default` of Project 97, Node 9 (beast), status `active`.
- Incus project `orbit-instances-nested`, container `instance-4401`, address 10.253.0.99.
- Created by Operation 57555 (`instance.create`), succeeded 2026-12-07 10:12 UTC.
- Checkout `/srv/workspace` at `main` 17c0b4d (no `origin` remote inside; Orbit fetches and pushes from the Node).
- Shell (from Mini or nick.local):

  ```
  ssh beast incus exec instance-4401 --project orbit-instances-nested -- su - agent
  ```

  `agent` has passwordless sudo. Drop `su - agent` for a root shell.

## Toolchain (login shell of `agent`)

`PATH` starts with `/opt/orbit-runtime/current/bin`.

- `cargo 1.100.1 (3acc79c0c 2026-11-05)`
- `rustc 1.100.1 (20ddd0171 2026-11-25)`
- `incus` 7.0.2 (client and server) at `/usr/bin/incus`

## Nesting check

- Inner Incus: storage pool `inner` (btrfs on `/srv/inner-pool`, 30 GiB), no managed network, no instances.
- Probe: `incus launch images:alpine/3.22 nest-probe -s inner --no-profiles` started, `incus exec` ran (root, write OK), then
  `incus delete -f` removed it and its cached image. Passed.

## Container settings

```
security.nesting: "true"
security.idmap.isolated: "true"
security.idmap.size: "101000000"      # 2454 has 2000000, see below
security.syscalls.intercept.mknod: "true"
security.syscalls.intercept.setxattr: "true"
limits.cpu: "4"
limits.memory: 12GiB
limits.memory.swap: 12GiB
limits.processes: "4096"
volatile.idmap.base: "107963776"
```

Disk device `inner-pool`: volume `inner-4401` (pool `orbit-instances`) at `/srv/inner-pool`.

**ID map size differs from 2454.** Orbit makes every new nested-fleet default with 101,000,000 ids
(`InstanceHostIntent::TaskPlaceIds`) until it is converted. 2454 was converted to 2,000,000. The conversion is
`php artisan gateway:instance-idmap-size 4401 2000000` on the Gateway
(docs/reference/development-containers.md#the-id-map-size). It was not run: the approved Gateway change was one env key only.
Nested Incus works at 101M. Beast has room for it (about 890M ids were free).

## Project

- Orbit Project **97**, slug `orbit-omega`, name "Orbit Omega", code `AAN`.
- Repository https://github.com/hardimpactdev/orbit-omega.git, default branch `main`, type `monorepo`, root `public`.
- Copied from Project 78: `default_auto_deploy=false`, task implementer claude / claude-opus-5-5 / medium, reviewer codex / gpt-6.2-astra / high, `task_pr_mode=review_before_pr`, `container_server=conn`.
- `nested_fleet` is **true** (set 2026-12-07; it can no longer change, because the Project has an Instance).

## Gateway allow list change (2026-12-07 10:10 UTC)

The Gateway gates `nested_fleet=true` on env key `ORBIT_INSTANCES_NESTED_FLEET_PROJECTS`.

- Before: `[78]` (79 was not in it; Project 79 already had `nested_fleet` stored, and the list only gates updates).
- After: `[78,97]`.
- File `/home/orbit/shared/gateway.env` on host `gateway`. Backup `gateway.env.bak-20261207T101044Z-nested97` (mode 0600).
- Applied with `sudo /usr/local/libexec/orbit-gateway-environment configure` (container Gateway, release ec57b7b2aa10).
- Gateway status `ok` afterwards; Projects 78 and 79 still show `nested_fleet: true`.

## Beast capacity (checked 2026-12-07 09:41 UTC)

- Memory: 43.5 GB of 131.7 GB used; swap 38 GB of 103 GB used.
- Disk: `/` 1.16 TB of 1.97 TB used; `/fast` 0.71 TB of 7.47 TB used.
- Subordinate ids: root has 1,000,000,000 (`root:1000000:1000000000`). Before 4401, all maps ended at id 107,963,776.
