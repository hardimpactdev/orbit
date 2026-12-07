# Omega dev Instance (outer container)

Status on 2026-12-07 14:30 UTC: **ready**. Instance 4401 runs on Beast with nested Incus working and an inner fleet of three
containers (`gateway`, `app-dev`, `app-prod`) on Ubuntu 26.04. The Gateway (main `c93deb2`, NATS authentication on) and NATS run
on `gateway`. `app-dev` and `app-prod` joined through node:add and are online; their roles stop at the Instance image (see
"Node add proof").

## Instance

- Orbit Instance **4401**, `default` of Project 97, Node 9 (beast), status `active`.
- Incus project `orbit-instances-nested`, container `instance-4401`, address 10.253.0.99.
- Created by Operation 57555 (`instance.create`), succeeded 2026-12-07 10:12 UTC.
- Checkout `/srv/workspace` on `main` with remote `origin` (https://github.com/hardimpactdev/orbit-omega.git): `git pull --ff-only
  origin main` as `agent` works through the proxy. At `c93deb2` on 2026-12-07.
- Shell (from Mini or nick.local):

  ```
  ssh beast incus exec instance-4401 --project orbit-instances-nested -- su - agent
  ```

  `agent` has passwordless sudo. Drop `su - agent` for a root shell.
- On 2026-12-07 4401 was found `FROZEN` at 11:26 UTC while Orbit showed it `active` (resumed with `incus start`), and it
  restarted on its own about 14:04 UTC. Neither came from this work; the inner fleet came back by `boot.autostart`.

## Toolchain (login shell of `agent`)

`PATH` starts with `/opt/orbit-runtime/current/bin`.

- `cargo 1.100.1 (3acc79c0c 2026-11-05)`
- `rustc 1.100.1 (20ddd0171 2026-11-25)`
- `incus` 7.0.2 (client and server) at `/usr/bin/incus`

## Nesting check

- Inner Incus: storage pool `inner` (btrfs on `/srv/inner-pool`, 30 GiB), network `oe-nested`, the three containers under "Inner fleet".
- Probe: `incus launch images:alpine/3.22 nest-probe -s inner --no-profiles` started, `incus exec` ran (root, write OK), then
  `incus delete -f` removed it and its cached image. Passed.

## Container settings

```
security.nesting: "true"
security.idmap.isolated: "true"
security.idmap.size: "2000000"        # converted 2026-12-07, see below
security.syscalls.intercept.mknod: "true"
security.syscalls.intercept.setxattr: "true"
limits.cpu: "4"
limits.memory: 12GiB
limits.memory.swap: 12GiB
limits.processes: "4096"
volatile.idmap.base: "70832704"
```

Disk device `inner-pool`: volume `inner-4401` (pool `orbit-instances`) at `/srv/inner-pool`.

## ID map size (converted 2026-12-07 10:20 UTC)

4401 now runs at 2,000,000 ids, like 2454.

1. Gateway: `gateway:instance-idmap-size 4401 2000000` in the live release container (`gateway-ec57b7b2aa10`, Incus project
   `orbit-releases` on host `gateway`, `runuser -u orbit -- /usr/bin/php8.5 /home/orbit/orbit/apps/gateway/artisan ...`). Output:
   `{"instance_id":4401,"idmap_size":2000000,"from":101000000,"seed_commit":null}`. The command only records the size and clears
   the seed; it does not touch the container.
2. Beast: `incus stop`, `incus config set instance-4401 security.idmap.size=2000000`, `incus start` (project
   `orbit-instances-nested`). New map: host ids 70,832,704 + 2,000,000. The start took under a second (idmapped mounts).
3. Checks: Orbit shows 4401 `active`; `/srv/workspace` files still owned by `agent`; inner Incus probe (Alpine on pool `inner`)
   started, ran as root, wrote a file, and was deleted. The inner Incus maps its containers at 1,000,000 + 1,000,000, as in 2454.

## Inner fleet

Copied from 2454's inner fleet (`nested-gateway`, `nested-app-dev`, `nested-app-prod`), with Omega's names. `app-dev` and
`app-prod` run Ubuntu 26.04, as Orbit's nodes do (recreated 2026-12-07 14:20 UTC). `gateway` still runs 24.04 with its data.

All commands below run as root in 4401 (`ssh beast incus exec instance-4401 --project orbit-instances-nested -- bash`).

| Container | Address | CPU / memory | Extra |
| --- | --- | --- | --- |
| `gateway` | 10.232.2.11 | 2 / 4 GiB | NATS and Gateway services |
| `app-dev` | 10.232.2.12 | 2 / 5 GiB | `mknod`/`setxattr` intercept, `apparmor-off` disk, `instance-pool` volume |
| `app-prod` | 10.232.2.13 | 2 / 5 GiB | `mknod`/`setxattr` intercept, `apparmor-off` disk, `release-pool` volume |

- Image `images:ubuntu/26.04/cloud` (app nodes), storage pool `inner`, no profiles, `security.nesting=true`, `boot.autostart=true`,
  label `user.omega.role=<name>`.
- Network `oe-nested`: bridge 10.232.2.1/24, NAT, no IPv6, `raw.dnsmasq: no-resolv` (same as 2454). Static addresses on `eth0`.
- Egress goes through the Beast proxy, as in 2454: `environment.{HTTP,HTTPS}_PROXY=http://10.253.0.1:3128` (and lowercase),
  `NO_PROXY=localhost,127.0.0.1,::1,10.232.2.0/24`. Cloud-init also sets the apt proxy
  (`/etc/apt/apt.conf.d/90cloud-init-aptproxy`), because apt did not pick up the environment. This file is the one difference
  from a fresh server.
- `app-dev` and `app-prod` bind-mount `/etc/orbit/apparmor-off` (`N`) read-only over
  `/sys/module/apparmor/parameters/enabled`, as 2454's app nodes do.
- Cloud-init: disables the `wg`/`wg-quick` AppArmor profiles (as 2454), no default user (`users: []`), `disable_root: false`,
  installs `openssh-server`, writes the fleet key to `/root/.ssh/authorized_keys`. So each node is a fresh server with root
  login by key only, as node:add expects. Password login is off through `/etc/ssh/sshd_config.d/60-cloudimg-settings.conf`, as
  on a stock cloud image. Not `ssh_pwauth: false`: on 26.04 it runs before `openssh-server` is installed and writes a one-line
  `sshd_config` without the `Include` of `sshd_config.d`, so node.setup's drop-in had no effect and it refused, as it should.
- Fleet plumbing on the app nodes, all in cloud-init, none of it node setup:
  - `/etc/systemd/system.conf.d/90-fleet-proxy.conf`: `DefaultEnvironment` with the proxy, because services do not inherit the
    container's `environment.*` keys and the fleet has no DNS.
  - `/etc/systemd/network/10-netplan-eth0.network.d/proxy-route.conf`: a host route to the proxy `10.253.0.1` via
    `10.232.2.1`, loaded by `runcmd: networkctl reload`. The nested Instance host picks its bridge from `10.253.0.0/16` and
    took `10.253.0.0/24`, which hid the proxy; the route marks that range as used.
  - `/etc/systemd/system/incus.service.d/50-orbit-nested.conf`: `INCUS_SECURITY_APPARMOR=false`, as Orbit's
    `instance-fleet-node.yml`; nested Incus cannot load AppArmor profiles.
  - A btrfs volume from pool `inner` at `/var/lib/orbit/instance-pool` (app-dev) or `/var/lib/orbit/release-pool` (app-prod),
    which the nested Instance host requires.
- The setup script is `/root/inner-setup.sh` in 4401 (idempotent: it skips containers that exist). Its 24.04 version is
  `/root/inner-setup.sh.bak-2404`.

### SSH

- Key: `/home/agent/.ssh/omega-fleet` (ed25519, no passphrase, owner `agent`), public half `omega-fleet.pub`.
- From 4401 as `agent`: `ssh -i ~/.ssh/omega-fleet root@10.232.2.12`. Host keys of all three are in `agent`'s `known_hosts`.
- The inner Gateway's SSH key is a copy of it: `/etc/orbit/ssh/gateway` in `gateway` (owner `orbit-gateway`, mode 0600, folder
  0700). node:add logs in as root with it and gives the login user `orbit` its public half.
- After node:add, root login is refused; log in as `orbit` (`ssh -i ~/.ssh/omega-fleet orbit@10.232.2.12`, passwordless sudo).
- Without SSH: `incus exec app-dev -- bash`.

## Runtime folder

`/srv/omega-runtime` in 4401 is mounted read-only at `/opt/orbit-runtime` in `gateway` only (disk device `runtime`,
`readonly=true`, `shift=false`). 4401's own `/opt/orbit-runtime` is Orbit's toolchain mount from Beast, so the folder lives
elsewhere in 4401. The app nodes have their own `/opt/orbit-runtime`, as real nodes do: node:add copied the Gateway's agent
there, and the app-dev role builds its PHP versions in it, which a read-only mount would refuse.

```
/srv/omega-runtime/
  current -> 26d3a5c41e93
  26d3a5c41e93/            # first 12 hex of the sha256 of bin/*
    VERSION                # commit, build time, NATS version
    bin/orbit-gateway
    bin/orbit-agent
    bin/nats-server        # v2.15.2, Orbit's version, checked against the release SHA256SUMS
  cache/nats-server-v2.15.2
```

Everything is owned by 1,000,000:1,000,000 in 4401, which is root inside the inner containers (their map base), so the nodes see
`root:root` files, as on a real node.

Current version: `a2ead1426b57`, commit `c93deb2`, built 2026-12-07.

### Rebuild and refresh

```
su - agent -c 'cd /srv/workspace && cargo build --release -p orbit-gateway -p orbit-agent'
/usr/local/sbin/omega-runtime-refresh
```

The refresh copies `target/release/orbit-{gateway,agent}` and NATS into a new version folder, switches `current` atomically,
restarts `nats-server` and `orbit-gateway` on `gateway`, and keeps the 3 newest versions. It no longer restarts agents on the
app nodes: a new agent reaches them through the agent Tool (`tool.update`). A release build takes 2 to 5 minutes.

## Gateway and NATS (container `gateway`)

- `nats-server.service`: user `nats`, `/opt/orbit-runtime/current/bin/nats-server -c /etc/nats/nats.conf`, `listen 0.0.0.0:4222`,
  JetStream in `/var/lib/nats` (same shape as Orbit's unit, no auth). Reachable from `app-dev` and `app-prod` at
  `nats://10.232.2.11:4222` (checked: both get the NATS `INFO` line).
- `orbit-gateway.service`: user `orbit-gateway`, `/opt/orbit-runtime/current/bin/orbit-gateway`, `EnvironmentFile=/etc/orbit/gateway.env`,
  `StateDirectory=orbit`, `Restart=always`, `ProtectSystem=strict`.
- `/etc/orbit/gateway.env` (root, mode 0600): `ORBIT_TOKEN` (random 32 bytes, hex), `ORBIT_DB=/var/lib/orbit/gateway.db`,
  `ORBIT_LISTEN=0.0.0.0:8080`, `ORBIT_NATS_URL=nats://127.0.0.1:4222`, `ORBIT_SUBJECT_PREFIX=orbit`,
  `ORBIT_AGENT_NATS_URL=nats://10.232.2.11:4222` (what node:add writes into each agent's config), `APP_KEY` and
  `ORBIT_NATS_SEED` (both made in the guest, never printed).
- NATS authentication: `/etc/nats/nats-auth.conf` (root:nats, 0640) from `orbit-gateway nats-config`, included by `nats.conf`.
  Anonymous clients get `Authorization Violation`. The old JetStream store and the rusqlite-era `gateway.db` are in
  `/var/lib/orbit-backups/<time>-nats-auth`.
- `/etc/systemd/system/orbit-gateway.service.d/start-limit.conf`: `StartLimitIntervalSec=0`, so the Gateway keeps retrying while
  NATS boots slowly.
- SQLite at `/var/lib/orbit/gateway.db`, WAL mode (header bytes 18-19 are 2, `-wal` and `-shm` files present).
- One-time step for the laravel-rust Gateway (`dev/laravel-rust-move.md`, step 2): its schema comes from one baseline
  migration recorded in a `migrations` table, not `PRAGMA user_version`. A database the rusqlite Gateway made has no
  `migrations` table, so the new Gateway fails on `CREATE TABLE nodes`. Its rows are test data, so stop
  `orbit-gateway`, move `gateway.db`, `-wal` and `-shm` aside, and start it again: it builds a fresh database.
- Agents on the app nodes use `ORBIT_NATS_URL=nats://10.232.2.11:4222`, `ORBIT_SUBJECT_PREFIX=orbit` and their nkey seed in
  `/etc/orbit/nats.nkey`, all written by node:add.
- Both units are enabled and came back after `incus restart gateway`.

Health check from 4401 (2026-12-07 10:30 UTC), with the token read into a shell variable from the env file, never printed:

```
TOKEN=$(incus exec gateway -- sed -n 's/^ORBIT_TOKEN=//p' /etc/orbit/gateway.env)
curl http://10.232.2.11:8080/health
{"status":"ok"}                                              # HTTP 200
curl -H "Authorization: Bearer $TOKEN" http://10.232.2.11:8080/api/v1/gateway/status
{"data":{"database_ok":true,"nats_connected":true,"nodes":{"online":0,"total":0},"started_at":"2026-12-07T10:30:06.848392446Z","uptime_secs":8,"version":"0.1.0"}}   # HTTP 200
```

Without the token, `/api/v1/gateway/status` answers 401.

## Node add proof (2026-12-07 14:22 UTC, main `c93deb2`)

`/root/proof-node-add.py` in 4401 reads each node's host key fingerprint through `incus exec`, calls node:add for both nodes
at once and follows the Operations (token read from `gateway.env`, never printed). Both succeeded:

| Node | SSH step ends | First heartbeat | Call to end |
| --- | --- | --- | --- |
| app-dev | 3.0 s | 4.0 s | 5.4 s |
| app-prod | 3.2 s | 4.2 s | 5.4 s |

- The SSH step copied the Gateway's agent (`agent_copied: true`, version `a2ead1426b57`) and the node's NATS seed to
  `/etc/orbit/nats.nkey` (root, 0600). Both nodes are online with a NATS key and a seal key.
- `node.setup` closed root login: `ssh root@10.232.2.1x` answers `Permission denied (publickey)`; `orbit` logs in by key and
  `sudo -n` works; `sshd -T` shows `permitrootlogin no`.
- The first heartbeat comes 1 s after the SSH step: node.add polls once a second.

Roles (`/root/proof-roles.py`): `role.add app-dev` and `app-prod` fail at the Instance image: `the image build container has
no network`. Fixed on main (the image build reads the package index through the proxy, node:add's `instance_proxy`); 4401
keeps this state, and the joined fleet with active roles lives in `omega-base` (dev/fanout/README.md). `node/scripts/instance-image.sh` waits for `getent hosts archive.ubuntu.com` inside a third-level container, and
this fleet has no DNS at any level (4401 itself cannot resolve; egress is the proxy only, `raw.dnsmasq: no-resolv` as in
2454). Open: DNS for the inner fleet, or an image step that needs only the proxy. Earlier failures, fixed in the fleet above:
the proxy route, nested AppArmor and the btrfs pool mounts.

## Work Instances

Status on 2026-12-07: **blocked**. No work Instance exists yet.

### How one is created

A work Instance is a ZFS clone of the default's `seed-<commit>` snapshot (4401), made by Orbit:

1. The default needs a current seed. Orbit retakes it at each passed deployment of the default
   (`instance-deploy 4401`, or `gateway:refresh-nested-fleets` after a release). The new seed is taken as `next-<commit>` beside the
   old one and renamed only when it is whole, so a failed retake keeps the old seed (release ec57b7b2aa10).
2. Orbit MCP `instance-create` with `project_id: 97`, `node_id: 9`, `name: <name>`. Follow the Operation with `operation-show`; its
   completion (`completion_operation_id`, `instance.complete`) makes the clone `active`.
3. Check `conn-environment-list` for an entry with the new `instance_id`.

### Why it is blocked

- `gateway:instance-idmap-size 4401 2000000` cleared 4401's `seed_commit`, so `instance-create` answers 409
  `instance.default_missing`. The old snapshot `seed-17c0b4d...` (10:12 UTC, before the inner fleet) still exists on the container and
  on `inner-4401`, but Orbit no longer offers it.
- The only Orbit path that retakes the seed is a deployment. Project 97 has `nested_fleet=true`, so a deployment of 4401 carries the
  `fleet` intent (`NestedFleetIntent::forDeployment`) and runs Orbit's own nested-fleet steps. They expect Orbit's fleet:
  containers `nested-gateway`, `nested-app-dev`, `nested-app-prod`, the WireGuard hub, the Swamp Club key and an Orbit (PHP) Gateway
  to converge. Omega's hand-built fleet uses the same network (`oe-nested`) and addresses but other names and its own Rust Gateway.
  - `fleet_start` in "Prepare the container" would fail on `incus start nested-gateway` (not found), before any seed.
  - If it got further, a failed `fleet_refresh` runs "Restore the old seed": `incus snapshot restore` of the container and of
    `inner-4401` to the newest `seed-*`, which is the 10:12 one. That would remove the inner fleet, `/srv/omega-runtime` and the
    fleet key.
- A clone of a nested-fleet default also runs `fleet_check` and `fleet_resume` (`instance.fleet`) for Orbit's fleet, so a clone would
  fail its fleet start the same way even with a seed.

No retake was started. Nothing on Beast or in the Gateway was changed.

### What unblocks it

An Orbit change, decided by Nick: a nested-fleet Project whose inner fleet the Project owns, so Orbit keeps nested Incus and the
inner volume (deploy, seed, clone) but runs none of its own fleet steps (`InstancePlacement::keepsFleet` false for such a Project).
Then `instance-deploy 4401` retakes the seed, and `instance-create` clones it with Omega's fleet in `inner-4401`.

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
