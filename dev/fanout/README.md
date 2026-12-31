# Orbit fan-out: one base, LAN copies, clones

One standalone base (`orbit-base`) on Beast, copies on Shark and Sabre over the LAN, and disposable clones on all three for
workstreams and proofs.

```
Beast   orbit-base (10.253.2.198, orbitinst0, ACL orbit-instances,orbit-base)
          └─ snapshots base-<time>-<sha> ─> clones (.253 down)
Beast ── zfs send over the LAN (192.168.6.x, never wg) ──> Shark orbit-base (10.253.0.198) ─> clones
                                                     └──> Sabre orbit-base (10.253.2.198) ─> clones
```

A base or clone is a container in Incus project `orbit-instances-nested` attached to `orbitinst0` with Orbit's inner fleet:
`gateway` (10.232.2.11, NATS with WSS realtime on :8443, the message bus on 4470/udp and the Rust Hub on :8080), `app-dev` (.12) and `app-prod` (.13),
the runtime folder `/srv/orbit-runtime` (Hub, NATS and bus, at `/opt/orbit-runtime` in `gateway`), the agent folder
`/srv/orbit-agent` (at `/opt/orbit-agent` in all three guests, see [Runtime and agent builds](#runtime-and-agent-builds)), a
container-local Rust toolchain for `agent` pinned to `rust-toolchain.toml`, and the Orbit checkout `/srv/workspace` (`main` at `origin/main`,
remote `origin` = `https://github.com/hardimpactdev/orbit.git`).

Inner guests always reach egress through `http://10.232.2.1:3128` (the `oe-nested` gateway), which `fanout-inner-proxy.service`
DNATs to the host's `orbitinst0` bridge proxy (`:3128`). That avoids any collision with nested Instance bridges and works
cleanly even when two hosts share an `orbitinst0` subnet (Beast and Sabre both use `10.253.2.1/24`).

Sizes: the base (and so every clone) has a 32 GiB memory limit, 12 GiB swap, and a 50 GiB root disk. Inside, `gateway` has
4 GiB, `app-dev` 5 GiB and `app-prod` 28 GiB (the table in `inner-setup.sh`). Each production release container gets an 8 GiB
limit, and Orbit's capacity check admits a deploy beside a running live release only with 2 x 8 + 8 + 1 = 25 GiB available on
the node, so a clone runs a dev Instance and a production Instance and deploys it. Limits are ceilings, not reservations: an
idle clone holds a few GiB, and the guard's memory floor stops new clones before the host runs short. The inner Hub's
`hub.env` has `ORBIT_DOMAIN_SUFFIX=test`, `ORBIT_HUB_URL=http://10.232.2.11:8080`, `ORBIT_REALTIME_URL=wss://10.232.2.11:8443`, and
`ORBIT_NATS_WS_PEM=/etc/nats/ws.pem`, and the Fleet Root CA is trusted in `gateway`, `app-dev`, and `app-prod`. A fleet seeded
without `ORBIT_HUB_URL` gets it from the next publish of `orbit-runtime-refresh`, also when the outer agent deploys an Instance.

The inner fleet is joined: `app-dev` and `app-prod` came in through `node:add`, run the Hub's agent from the
shared `/opt/orbit-agent`, and have their roles active (`app-dev`: `app-dev`, `database`, `websocket`; `app-prod`: `app-prod`). Their
agents pass `instance_proxy` (`http://10.232.2.1:3128`), so Instance containers and the Instance image build reach apt and
GitHub through it. Every clone starts that way. None of them is an Orbit Instance: Orbit does not know them, and upstream (the Conn
server) and the GitHub token timer are fenced off at `/etc/orbit/orbit-fanout`.

### Runtime and agent builds

Every guest mounts `/srv/orbit-agent` read-only at `/opt/orbit-agent`, and `gateway` also mounts `/srv/orbit-runtime` (Incus
disk devices `agent` and `runtime`, `readonly=true shift=false`). The guests run these files themselves. `app-dev` and `app-prod`
keep their own `/opt/orbit-runtime`. Each folder holds `<id>/` builds, owned by `1000000:1000000` (root in a guest), and a
relative `current` link. `orbit-runtime-refresh` alone writes to them:

- **Publish** (no argument) adds a build and flips `current`. At rest a folder holds one build, and two until the new one is
  proved. The proof is the outer `orbit-agent`'s record, or in a base or clone the `collect` that follows. Until then
  `/var/lib/orbit/nested-fleet-runtime.pending` names the publish and the builds that were proved before it.
- **The message bus** comes with a Hub that has `bus-config`, and a publish refuses such a Hub without `orbit-bus` and
  `orbit-bus.service` beside it in `target/release`. A Hub that has the bus, or that replaces one that has it, first runs beside NATS as a
  candidate (`candidate`), which upgrades its database. `commit` waits for `database_ok`, starts `orbit-bus`, and keeps the candidate once `GET /realtime` names a usable
  bus. If anything fails, `rollback` brings back both folders' builds, the units, NATS's authorization, the database and the
  pending record. Without an argument the script does all of it. `fanout-common.sh` runs the steps apart, because `hub_db_ready` and
  `nats_auth_ensure` come between them. A Hub without `bus-config` runs on NATS alone: `commit` waits until it is on NATS, and only
  then takes the bus of the runtime before it away.
- **The bus's key** is only in the guest's `/run/orbit-bus/bus.json`, which `orbit-bus.service` writes anew at each start. It is in no
  snapshot. The copy of the database that a candidate keeps in `/var/lib/orbit-before` goes with the `commit` or `rollback`.
- **After a publish that was never proved**, the next one keeps the last proved build and takes the unproved one back: agents, Hub
  and NATS restart on the proved build, and a proxy moves only through `fanout-fleet.py converge`. If that fails, or its old
  connections last longer than a minute, the publish is refused and both builds stay. `reserve` runs only this step.
- **After a publish that was cut off**, run `orbit-clone.sh runtime <clone>` again. It publishes the same binaries without a build
  (`resume` tells whether it can), proves them and collects.
- **`agents`** first checks the mounts of all three guests. It restarts a Hub, NATS or bus that runs from a previous build, then each
  node's agent that does not run `current`. A node with its own `/opt/orbit-agent` is converted: the
  folder moves to `/opt/orbit-agent.local`, and comes back when the mount fails. Run it again after an interruption. A device
  with another source, or a writable or shifted one, is refused.
- **`collect`** runs after a converge. It checks that `orbit-hub`, `nats-server`, `orbit-bus` and each node's `orbit-agent` and `orbit-proxy`
  run the file in `current`, removes `/opt/orbit-agent.local`, and deletes each build that no process runs.
  It refuses while `current` is not proved. In a base or clone it runs `fanout-fleet.py check` for that, and `current`
  must be the pair that the pending publish names: after one that was cut off, publish again first. A proxy can drain old
  connections for up to 15 minutes: its build is reported as `deferred`, and the next `collect` takes it.

An agent that updates itself needs a writable folder, so test that in its own harness, not in this fleet.

### Guest disk use

The guests share the inner volume, and below 512 MiB free NATS JetStream stops and the inner Hub cannot start.
`fanout-fleet.py converge` alone owns what keeps them small, in the Hub's guest, `app-dev` and `app-prod`:

- **Journal, before the node converge:** `/etc/systemd/journald.conf.d/10-orbit-size.conf` (`SystemMaxUse=100M`), a restart of
  `systemd-journald`, then `journalctl --rotate --vacuum-size=100M`. Only when all three succeeded does it record the cap as
  settled (`.10-orbit-size.settled` beside the file). Until then every run does all three again; after that a run changes nothing.
- **Packages, after the node converge:** `apt-get clean`. `/var/lib/apt/lists` stays: Orbit Agent reads it to verify security
  updates.

Either one fails the converge and names the guest: a stopped guest, or a held APT lock. `wait_fleet` runs the journal part alone
(`fanout-fleet.py journals`) when the inner Hub is not healthy after 30 seconds, so a full volume cannot keep it down.

A guest gets the cap at the first converge: a base's `seed` or `refresh`, `orbit-host-copy.sh`, a manual `fanout-fleet converge`,
or the next Instance deploy that changes the runtime or the agent. A deploy that changes neither skips the converge, and
`seed --no-refresh` snapshots the base without one. None of this applies to real hosts, so it does not belong in the agent's
roles.

## Scripts

Install on a host: `rsync -a dev/fanout/ <host>:orbit-fanout/` (`orbit-host-copy.sh` does it for Shark and Sabre).

| Script | What it does |
| --- | --- |
| `orbit-base.sh seed\|refresh\|snapshot\|status\|prune` | Beast: seed `orbit-base` once (fresh `inner-orbit-base` btrfs volume + fresh Ubuntu 26.04 inner guests); refresh = sizes, `hub.env`, `main`'s head, container-local Rust toolchain, runtime build, health + Fleet Root CA trust, fleet join, full converge, snapshot |
| `fanout-fleet.py join\|agents\|converge\|journals\|check\|attest` | In a base or clone, as root (`/usr/local/sbin/fanout-fleet`): `join` keeps the inner fleet joined; `agents` runs the Hub's agent on each node from the shared folder and waits for it online; `converge` caps every inner guest's journal, runs one full `node.converge` of both nodes and empties every guest's APT archives (see [Guest disk use](#guest-disk-use)), and fails when a step fails; `journals` runs only the journal cap; `check` prints one line per node and fails on a node whose staged agent differs from the Hub's, on a Hub without its database or without what the runtime runs on (its message bus, or NATS where it has none), or on a failed attestation; `attest [--json] [node...]` hashes `/proc/<MainPID>/exe` of `orbit-hub.service`, `orbit-bus.service` and each node's `orbit-agent.service` against the staged builds (exit 10 stale running binary, 12 unobservable, such as `MainPID` 0: an infrastructure failure) |
| `orbit-runtime-refresh [candidate\|commit\|rollback\|reserve\|resume\|agents\|collect [node...]]` | In a base or clone (`/usr/local/sbin`): publish the release build to `/srv/orbit-runtime` and `/srv/orbit-agent`, switch `current`, restart NATS and the Hub, start the message bus; the other modes: see [Runtime and agent builds](#runtime-and-agent-builds) |
| `inner-setup.sh [limits]` | In a base (`/root/inner-setup.sh`): create the `inner` btrfs pool, `oe-nested`, and missing Ubuntu 26.04 guests + bootstrap `gateway` units; `limits` sets the existing guests' CPU, memory and swap to its table |
| `orbit-host-copy.sh <shark\|sabre>` | From the Mac: copy or refresh `orbit-base` on Shark or Sabre with `zfs send` to the LAN address, incremental; rebind outer bridge IP (when different) and inner DNAT, then one full converge of the inner nodes before snapshotting |
| `orbit-host-copy.sh --runtime <host>:<clone> <host>:<clone>` | Relay a built runtime to a clone on a host that never builds (Sabre) |
| `orbit-clone.sh create\|refresh\|runtime\|check\|destroy\|list\|capacity` | Clones of the newest `orbit-base` snapshot, on the host |
| `fanout-build.sh <host> --clone <name>\|--sync <dir> -- <cargo args>` | `cargo` under the host's cargo slots and the guard; `--sync` builds a local checkout in `~/orbit-builds/<task>` on the host |
| `fanout-proof.sh --host <host> <clone> <label> -- <command>` | A proof in the foreground: guard, stale-runtime refusal, running-binary attestation immediately before the command (exit 10 stale, 12 unobservable), log and record with the attestation on the Mac (`~/orbit-proofs`) |
| `fanout-x.sh --host <host> <clone> -- <command>` | Run a command in a clone as `agent` (or `--root`) |
| `fanout-guard.sh <host>` | `ok` or `pause`: memory floor, swap growth, load, free disk floor, `/tmp` tmpfs cap |
| `fanout-prune.sh [--dry-run\|--quiet]` | Safe LRU + age pruner for `~/cargo-target`, `~/orbit-builds` targets/mirrors, and dead `/tmp/*-target` dirs |
| `fanout-slots.sh`, `fanout-slot-run.sh` | The per-host cargo semaphore |
| `fanout-common.sh`, `fanout-state.py` | Shared steps; base manifest and clone registry (`/var/lib/orbit-migration/orbit`) |

## Rules

- **Capacity:** at most 6 running bases and clones on Beast, 4 on Shark, 2 on Sabre. Running `mig-base`,
  `orbit-base` and every clone count. `create` refuses at the cap (exit 12) and when the guard says pause (exit 11).
- **Guard:** nothing new starts when available memory is below the floor (Beast 30 GB, Shark 12 GB, Sabre 4 GB), swap grew more
  than 2 GB since the round's baseline, load5 is above 2x the cores, free disk on `$HOME` is below the floor (Beast/Shark 40 GB,
  Sabre 10 GB), or `/tmp` tmpfs is over 60% full. A new round records a new baseline: `fanout-guard.sh --baseline <host>`.
- **Disk hygiene:** `fanout-build.sh` and `dev/cargo.sh` invoke `fanout-prune.sh --quiet` to keep `~/cargo-target` (default 60 GB
  LRU cap, 6h max age), `~/orbit-builds` (20 GB cap, 24h mirror age) and dead `/tmp/*-target` dirs bounded without touching active builds.
- **Tests:** `bash dev/fanout/tests/hosts.test.sh`, `bash dev/fanout/tests/inner.test.sh`,
  `bash dev/fanout/tests/hub-proxy.test.sh`, `bash dev/fanout/tests/disk-guard.test.sh`,
  `bash dev/fanout/tests/host-copy.test.sh`, and `bash dev/fanout/tests/fleet.test.sh`, which also runs `builds.test.sh` and
  `proof.test.sh`.
- **Builds:** at most `MIG_CARGO_SLOTS` cargo slots per host. Sabre never builds: build on Beast or Shark, then
  `orbit-host-copy.sh --runtime`.
- **LAN only:** every script reaches a host by its LAN address from one table in `fanout-common.sh` (Beast 192.168.6.20, Shark
  .40, Sabre .30; `FANOUT_LAN_<HOST>` overrides one), from Beast, Shark, Sabre or the Mac. Host names are only keys into that
  table: they need not resolve. A route over the `orbit`/`wg` interface (`utun` on the Mac) is refused. Each transfer prints bytes,
  seconds and MB/s.
- **Protected:** live Orbit Instances, systemd units, and `/var/lib/orbit*` are never touched.
- **Bases from before `orbit-hub`:** a base whose inner Hub still runs under its former unit name is not converted. `refresh` and
  `orbit-runtime-refresh` refuse it before they change its runtime: delete the base, `seed` it again, and make its clones again.

## Use

Refresh the base after `main` moves, then bring the copies along:

```
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-base.sh refresh'
dev/fanout/orbit-host-copy.sh shark
dev/fanout/orbit-host-copy.sh sabre
```

A clone for a workstream or proof (on the host):

```
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-clone.sh create orbit-<work>'
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-clone.sh create --ref <branch> orbit-<work>'
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-clone.sh check orbit-<work>'
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-clone.sh destroy orbit-<work>'
```

Clone names: lowercase, 3-42 characters, not `instance-*` or `mig-*`. A clone of an older base warns; `create --replace` rebuilds
it from the newest base and keeps its address.

A proof that needs a clean inner fleet runs in a fresh, disposable clone. Nothing resets a used one:

```
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-clone.sh create --replace orbit-<work>'
dev/fanout/fanout-proof.sh --host beast orbit-<work> <label> -- <command>
ssh -n 192.168.6.20 '~/orbit-fanout/orbit-clone.sh destroy orbit-<work>'
```

## How an agent reaches a clone

```
# a shell as agent (passwordless sudo), in the checkout
ssh -t 192.168.6.20 incus exec --project orbit-instances-nested orbit-beast-1 -- su - agent
# one command as agent from the Mac (cwd /srv/workspace)
dev/fanout/fanout-x.sh --host beast orbit-beast-1 -- git status --short
# root in the clone, and the inner fleet
ssh -n 192.168.6.20 incus exec --project orbit-instances-nested orbit-beast-1 -- incus list
ssh -n 192.168.6.20 incus exec --project orbit-instances-nested orbit-beast-1 -- incus exec gateway -- journalctl -u orbit-hub -n 50
# cargo through the host's slots; a proof with its record
dev/fanout/fanout-build.sh beast --clone orbit-beast-1 -- test --locked -p orbit-hub
dev/fanout/fanout-proof.sh --host beast orbit-beast-1 node-bootstrap -- cargo test --locked -p orbit-hub node_add_bootstraps_over_ssh
```

A plain checkout on Beast builds on Shark through Shark's slots and guard: `--sync` copies it without `target/` or
`apps/macos/.build/` to `~/orbit-builds/<task>` on Shark over the LAN and runs cargo there.

```
dev/fanout/fanout-build.sh shark --sync . --task <task> -- check --locked -p orbit-agent
```

Inside a clone: `/srv/workspace` is the checkout. The inner fleet's SSH key is `/home/agent/.ssh/orbit-fleet`. Send API
requests from the `gateway` guest to `http://10.232.2.11:8080`. After new commits that touch `crates/` or `Cargo.*`, run
`orbit-clone.sh runtime <clone>` (Sabre: `orbit-host-copy.sh --runtime`) before a proof. It restarts the inner Hub,
NATS and the message bus, trusts the Fleet Root CA, restarts every inner node's agent on the new build, and converges the nodes.
