# Omega fan-out: one base, LAN copies, clones

The fan-out model from the Orbit Rust Gateway migration weekend (2026-12-05/06), adapted for Orbit Omega. One base on Beast,
copies on Shark and Sabre over the LAN, and disposable clones on all three for workstreams and proofs. The scripts are copies of
the weekend's (`orbit-omega-panel-old/scripts`), changed only where Omega differs. Recall procedures: `migration-clones-procedure-v4`,
`migration-bases-shark-sabre-copy-and-builds-v2`, `migration-host-capacity-rules-v4`, `migration-host-sync-over-lan`.

```
Beast   instance-4401 (Orbit Instance, read only)
          └─ full copies ─> omega-base (10.253.0.198) ─ snapshots base-<time>-<sha> ─> clones (.253 down)
Beast ── zfs send over the LAN (192.168.6.x, never wg) ──> Shark omega-base (10.253.4.198) ─> clones
                                                     └──> Sabre omega-base (10.253.1.198) ─> clones
```

A base or clone is a container in Incus project `orbit-instances-nested` with Omega's inner fleet: `gateway` (10.232.2.11,
NATS and the Rust Gateway on :8080), `app-dev` (.12) and `app-prod` (.13), the runtime folder `/srv/omega-runtime` (Gateway and
NATS, at `/opt/orbit-runtime` in `gateway`), the agent folder `/srv/omega-agent` (at `/opt/orbit-agent` in `gateway`, where
node:add copies the agent from), and the orbit-omega checkout `/srv/workspace` (main at origin/main, remote `origin` = the public
GitHub URL).

Sizes: the base (and so every clone) has a 32 GiB memory limit and 12 GiB swap. Inside, `gateway` has 4 GiB, `app-dev` 5 GiB
and `app-prod` 28 GiB (the table in `inner-setup.sh`). Each production release container gets an 8 GiB limit, and Orbit's
capacity check admits a deploy beside a running live release only with 2 x 8 + 8 + 1 = 25 GiB available on the node, so a
clone runs a dev Instance and a production Instance and deploys it. Limits are ceilings, not reservations: an idle clone holds
a few GiB, and the guard's memory floor stops new clones before the host runs short. The inner Gateway's `gateway.env` has
`ORBIT_DOMAIN_SUFFIX=omega`, so private Routes end in `.omega`.

The inner fleet is joined: `app-dev` and `app-prod` came in through node:add, run the Gateway's agent from their own
`/opt/orbit-agent`, and have their roles active (`app-dev`: app-dev, database, websocket; `app-prod`: app-prod). Their agents
pass `instance_proxy` (the node's own proxy), so Instance containers and the Instance image build reach apt and GitHub through
it. Every clone starts that way. None of them is an Orbit
Instance: Orbit does not know them, and T3 (the Conn server) and the GitHub token timer are fenced off because `/etc/orbit` still
names 4401.

## Scripts

Install on a host: `rsync -a dev/fanout/ <host>:omega-fanout/` (omega-host-copy.sh does it for Shark and Sabre).

| Script | Weekend source | What it does |
| --- | --- | --- |
| `omega-base.sh seed\|refresh\|snapshot\|status\|prune` | `migration-base.sh` | Beast: seed `omega-base` from 4401 once; refresh = sizes and `gateway.env`, main's head, runtime build, health, fleet join, full converge, inner `base` snapshots, snapshot |
| `fanout-fleet.py join\|agents\|converge\|check` | (new) | In a base or clone, as root (`/usr/local/sbin/fanout-fleet`): `join` keeps the inner fleet joined (the Gateway's agent on each node first, then the end of any Operation still running on it, node:add only for a node the inner Gateway does not know or one that stays offline, node:role:add for every role not active); `agents` puts the Gateway's agent on each node and waits for it online; `converge` runs one full node.converge of both nodes and fails when it fails; `check` prints one line per node |
| `omega-runtime-refresh` | (was only in 4401) | In a base or clone (`/usr/local/sbin`): publish the release build to `/srv/omega-runtime` and `/srv/omega-agent`, switch `current`, restart NATS and the Gateway |
| `inner-setup.sh [limits]` | (was only in 4401) | In a base (`/root/inner-setup.sh`): create the inner guests that are missing, as fresh 26.04 servers (dev/dev-instance.md, "Inner fleet"); `limits` sets the existing guests' CPU, memory and swap to its table |
| `omega-host-copy.sh <shark\|sabre>` | `migration-host-copy.sh` | From the Mac: copy or refresh the base on Shark or Sabre with `zfs send` to the LAN address, incremental; rebind the bridge address, then one full converge of the inner nodes so their Incus profile and image follow the host |
| `omega-host-copy.sh --runtime <host>:<clone> <host>:<clone>` | (new mode, same LAN rules) | Relay a built runtime to a clone on a host that never builds (Sabre) |
| `omega-clone.sh create\|refresh\|runtime\|reset\|check\|destroy\|list\|capacity` | `migration-clone.sh` | Clones of the newest base snapshot, on the host |
| `fanout-build.sh <host> --clone <name>\|--sync <dir> -- <cargo args>` | `mig-build.sh` | cargo under the host's 2 cargo slots and the guard; `--sync` builds a local checkout in `~/omega-builds/<task>` on the host |
| `fanout-proof.sh --host <host> <clone> <label> -- <command>` | `mig-proof.sh` | A proof in the foreground: guard, stale-runtime refusal, log and record on the Mac |
| `fanout-x.sh --host <host> <clone> -- <command>` | `mig-x.sh`, `mig-common.sh` | Run a command in a clone as agent (or `--root`) |
| `fanout-guard.sh <host>` | `migration-guard.sh` | ok or pause: memory floor, swap growth, load, free disk floor, `/tmp` tmpfs cap |
| `fanout-prune.sh [--dry-run\|--quiet]` | (new) | Safe LRU + age pruner for `~/cargo-target`, `~/omega-builds` targets/mirrors, and dead `/tmp/*-target` dirs |
| `fanout-slots.sh`, `fanout-slot-run.sh` | `mig-slots.sh`, `mig-slot-run.sh` | The per-host cargo semaphore |
| `fanout-common.sh`, `fanout-state.py` | `migration-common.sh`, `migration-state.py` | Shared steps; base manifest and clone registry |

Not copied: `mig-queue` (the weekend's proof dispatcher), `mig-publish.sh`, `migration-proof-*` and the fixture scripts. They
served Orbit's PHP fleet and proof jobs.

## Rules (from the weekend)

- **Capacity:** at most 6 running bases and clones on Beast, 4 on Shark, 2 on Sabre. Running `mig-base`, `omega-base` and every
  clone of either tool set count. `create` refuses at the cap (exit 12) and when the guard says pause (exit 11).
- **Guard:** nothing new starts when available memory is below the floor (Beast 30 GB, Shark 12 GB, Sabre 4 GB), swap grew more
  than 2 GB since the round's baseline, load5 is above 2x the cores, free disk on `$HOME` is below the floor (Beast/Shark 40 GB,
  Sabre 10 GB), or `/tmp` tmpfs is over 60% full. A new round records a new baseline: `fanout-guard.sh --baseline <host>`.
- **Disk hygiene:** `fanout-build.sh` and `dev/cargo.sh` invoke `fanout-prune.sh --quiet` to keep `~/cargo-target` (default 60 GB
  LRU cap, 6h max age), `~/omega-builds` (20 GB cap, 24h mirror age) and dead `/tmp/*-target` dirs bounded without touching active builds.
- **Tests:** `bash dev/fanout/tests/hosts.test.sh` checks the host table and the WireGuard refusal; `bash
  dev/fanout/tests/inner.test.sh` checks the inner guests' limits and the inner `gateway.env`; `bash
  dev/fanout/tests/gateway-proxy.test.sh` checks the inner Gateway egress proxy lookup, `<prefix>-egress-proxy.conf`
  drop-in rendering/idempotency and `api.github.com` check; `bash
  dev/fanout/tests/disk-guard.test.sh` checks the disk/tmpfs guard, stale-target pruner and `dev/cargo.sh` tmpfs check;
  `bash dev/fanout/tests/host-copy.test.sh` checks that a host copy converges the inner nodes after its rebind;
  `bash dev/fanout/tests/fleet.test.sh` checks `fanout-fleet.py`'s `node:remove` request bodies, Operation polling and
  guard refusal handling.
- **Builds:** at most 2 cargo slots per host, shared with the weekend tooling. Sabre never builds: build on Beast or Shark, then
  `omega-host-copy.sh --runtime`.
- **LAN only:** every script reaches a host by its LAN address from one table in `fanout-common.sh` (Beast 192.168.6.20, Shark
  .40, Sabre .30; `FANOUT_LAN_<HOST>` overrides one), from Beast, Shark, Sabre or the Mac. Host names are only keys into that
  table: they need not resolve. A route over the `orbit`/`wg` interface (`utun` on the Mac) is refused. Each transfer prints bytes,
  seconds and MB/s.
- **Protected:** 4401 (and 2454, 4321, CI runners, task copies) is never stopped, snapshotted or reconfigured. The seed copies it.

## Use

Refresh the base after main moves, then bring the copies along:

```
ssh 192.168.6.20 '~/omega-fanout/omega-base.sh refresh'          # about 90 s; idle skip when nothing changed
dev/fanout/omega-host-copy.sh shark                       # needs sudo on Beast and Shark (zfs)
dev/fanout/omega-host-copy.sh sabre
```

A clone for a workstream or proof (on the host):

```
ssh 192.168.6.20 '~/omega-fanout/omega-clone.sh create omega-<work>'                    # about 12 s
ssh 192.168.6.20 '~/omega-fanout/omega-clone.sh create --ref <branch> omega-<work>'     # a PR head, with its runtime
ssh 192.168.6.20 '~/omega-fanout/omega-clone.sh check omega-<work>'
ssh 192.168.6.20 '~/omega-fanout/omega-clone.sh destroy omega-<work>'
```

Clone names: lowercase, 3-42 characters, not `instance-*` or `mig-*`. A clone of an older base warns; `create --replace` rebuilds
it from the newest base and keeps its address.

## How an agent reaches a clone

Clones are not Conn environments. Orbit's clone flow (`instance-create`) registers a Conn environment only for an Orbit Instance;
these clones are manual Incus copies, and their T3 is fenced because it would serve with 4401's identity. An agent works in a
clone over ssh to the host and `incus exec`:

```
# a shell as agent (passwordless sudo), in the checkout
ssh -t 192.168.6.20 incus exec --project orbit-instances-nested omega-beast-1 -- su - agent
# one command as agent from the Mac (cwd /srv/workspace; runtime PATH with cargo and rustc 1.100.1)
dev/fanout/fanout-x.sh --host beast omega-beast-1 -- git status --short
# root in the clone, and the inner fleet
ssh 192.168.6.20 incus exec --project orbit-instances-nested omega-beast-1 -- incus list
ssh 192.168.6.20 incus exec --project orbit-instances-nested omega-beast-1 -- incus exec gateway -- journalctl -u orbit-gateway -n 50
# cargo through the host's slots; a proof with its record
dev/fanout/fanout-build.sh beast --clone omega-beast-1 -- test --locked -p orbit-gateway
dev/fanout/fanout-proof.sh --host beast omega-beast-1 gateway-tests -- cargo test --locked -p orbit-gateway
```

A plain checkout on Beast (an agent's own clone) builds on Shark through Shark's slots and guard: `--sync` copies it without
`target/` to `~/omega-builds/<task>` on Shark over the LAN and runs cargo there. `--task` defaults to the branch.

```
dev/fanout/fanout-build.sh shark --sync . --task <task> -- check --locked -p orbit-agent
```

Never run cargo on Shark directly: it skips the slots and the guard.

Inside a clone: `/srv/workspace` is the checkout (push needs credentials the clone does not have: commit there, then push from a
machine with GitHub access, or use `git format-patch`). The inner fleet's SSH key is `/home/agent/.ssh/omega-fleet`. Send API
requests from the `gateway` guest to `http://10.232.2.11:8080`. After new commits that touch
`crates/` or `Cargo.*`, run `omega-clone.sh runtime <clone>` (Sabre: `omega-host-copy.sh --runtime`) before a proof. It
restarts the inner Gateway and NATS, and gives every inner node the new agent and restarts it.

## What changed from the weekend

- **Seed (new step, not in the weekend scripts):** the base is two full Incus copies of 4401 through a second pool
  (`orbit-tasks`), its root file system and its inner volume separately. Inside one ZFS pool an Incus copy is a ZFS clone that
  keeps a snapshot of 4401's datasets alive, and the project blocks exports (restricted backups). Incus takes and removes a
  temporary snapshot for each copy. The base has no ZFS origin, as `mig-base` had none in 4321. The MAC and ID map keys are
  unset, so the base gets its own.
- **Fleet join (new):** after the runtime step, `fanout-fleet.py join` keeps `app-dev` and `app-prod` joined and their roles
  active, so the inner `base` snapshots and every clone hold a joined fleet. A refresh whose fleet is joined changes nothing
  there; a new agent goes to each node as a new version in its `/opt/orbit-agent` with `current` flipped and the unit
  restarted (dev plumbing; a real node gets it through the agent Tool). The agent goes on before node:add: the Gateway's
  NATS permissions refuse the subjects an older agent publishes on, so an older agent never sends the heartbeat node:add
  waits for. `omega-clone.sh runtime`, `refresh` and `create
  --ref` do the same for a clone (`fanout-fleet.py agents`). `omega-clone.sh check` adds the `fleet-check` lines.
- **Full converge (new):** after the join, the base refresh runs one full node.converge of `app-dev` and `app-prod`, so every
  role runs with the new agent's steps and no role keeps settings an older agent wrote. A failed converge fails the refresh,
  and no snapshot is taken.
- **Refresh:** main at origin/main replaces the Orbit and omega branch sync. The runtime build (`cargo build --release -p
  orbit-gateway -p orbit-agent` as agent, under a cargo slot) and `omega-runtime-refresh` replace the PHP migrate, converge,
  firewall repair, fixture probe, Rust install and Doctor. Health is the inner Gateway's `/health` and authenticated status.
- **Inner Gateway on main:** four idempotent steps keep the inner Gateway starting and reaching GitHub. They add `APP_KEY`
  to `gateway.env` when it is missing (laravel-rust needs it; generated in the guest, never printed) and keep
  `ORBIT_DOMAIN_SUFFIX=omega`. They set `ORBIT_SERVING_NODE=gateway` and `ORBIT_SERVING_ADDRESS=10.232.2.11` so the Gateway
  registers its own guest as the serving node on startup, with `ORBIT_WIREGUARD_CIDR=10.232.2.0/24`, and remove the
  `ORBIT_TOKEN` the Gateway no longer reads. They move aside a `gateway.db` the schema migration cannot adopt (a rusqlite
  one, or one an older runtime left part-way through the earlier chain), after the runtime switch; the Gateway starts on a
  fresh one, and the fleet join adds the inner nodes again.
  They lift the `orbit-gateway` unit's start limit: the unit restarts every 2 s, and the default limit of 5 starts in 10 s
  gave up when NATS needed longer on a cold boot. They write `/etc/systemd/system/<prefix>-gateway.service.d/<prefix>-egress-proxy.conf`
  with the inner fleet's proxy (read from the inner guests' `environment.HTTPS_PROXY`, so Shark/Sabre keep their rebound
  `10.232.2.1:3128`) and `NO_PROXY` for the inner fleet (`localhost,127.0.0.1,::1,10.232.2.0/24`), reloading and restarting
  only when the file changed. `omega-clone.sh check` verifies the running Gateway process has that proxy in its environment
  and reaches `api.github.com` through it (`gateway-github`).
- **NATS authentication (main d541cb9):** when the runtime has `orbit-gateway nats-config`, the runtime step configures
  [NATS authentication](../../README.md#nats-authentication-and-sealed-orders) inside the inner `gateway`: an
  `ORBIT_NATS_SEED` in `gateway.env` (never printed), the rendered `/etc/nats/nats-auth.conf` included by `nats.conf`, the old
  JetStream store moved aside, NATS and the Gateway restarted. Anonymous NATS clients then get `Authorization Violation`.
- **Clone create on a copied base:** the clone keys go on with the copy; base keys are unset only when present; a rerun after a
  failed create removes that create's leftovers (registry entry, container with `inner-<name>` and the registry's address,
  volume and ACL marked with the name). Clones of a copied base get their hostname set (the copy has no Incus templates).
- **Clone check:** the checkout passes when HEAD is on origin/main's history and the remote answers; it reports how far behind
  (main moves several times an hour).
- **Inner `base` snapshots** of `gateway`, `app-dev` and `app-prod` are kept: `omega-clone.sh reset` and `fanout-proof.sh --reset`
  restore them.
- **Host copy:** the same zfs-to-LAN sync, holding datasets (`<zpool>/mig-sync/omega-base`), rsync of the root file system,
  inner volume clone, rebind of 10.253.0.1 (outer files to the host bridge; inner guests to 10.232.2.1 with a DNAT unit to the
  host's proxy), inner base retake and reboot. Dropped: Club key, Doctor, `--refresh` on the host.
- **Dropped everywhere:** the Swamp Club key, Reverb and Doctor checks, t3 fencing at clone time (the base carries the fence),
  the large ID map, the dispatcher owner, the CI clippy toolchain switch, Orbit's idle-sweep watchdog.
- **State:** `/var/lib/orbit-migration/omega` on each host (base.json, clones.json). The host lock, cargo slots, guard baseline and
  clone address space are shared with the weekend tooling, so both tool sets respect one cap.
