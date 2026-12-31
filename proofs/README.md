# Live proofs

These tests drive a real Hub and real Agents in disposable Incus guests. They cover what a simulation cannot: nftables, systemd, Docker, nested Incus, Btrfs, binary swaps, a moving broker and live HTTPS.

```sh
bun proofs/run.ts                              # every topology, side by side
bun proofs/run.ts app transfer-dev             # only these
bun proofs/run.ts --world a                    # one world: a, b, c or a topology's name
bun proofs/run.ts --only vpn,node/converge     # proofs whose name contains one of these
bun proofs/run.ts --shard 1/2                  # this machine's half, 2/2 on the other
bun proofs/run.ts --world a --world-slots 2    # at most two worlds per topology at once
bun proofs/run.ts --rust-live                  # only the Rust tests that need a real nats-server
bun test ./proofs/offline/                     # the engine itself, no Incus (pull request CI runs this)
python3 -m unittest discover -s proofs/offline # the Python fixtures' own checks (also in CI)
```

| World | Topology | Proofs |
| --- | --- | --- |
| a | `control` | Nodes, roles, VPN, firewall rules, Hub releases, Routes and Clusters, realtime and the broker, Tools, Processes |
| b | `app` | development Instances and what they run on, production deploys, databases, Schedules, Project Processes and egress, and every extension a Project uses: WebSocket apps, Metrics, Conn, tasks, the AI Router, documents and the vault |
| c | `transfer-dev`, `transfer-prod` | Instance transfers |

Filters combine: `--world a --only firewall --shard 1/1`. Shards are the same on every machine and split by expected length (`seconds` in [run.ts](run.ts)), where one shard takes as long as its longest lane.

`run.ts` builds the candidates for `HEAD` if needed, and this checkout's Conn Server only when a chosen proof runs an agent (`conn` in [run.ts](run.ts)). That build is kept until a file in `conn/` or `contracts/` changes. It then brings up its worlds side by side, runs the proofs of each with a reset between them, binds each receipt to the running build and to the proof's own sources, and always tears down. A proof that ran from a file that is not the commit's is not bound, and fails. It writes logs, receipts and `summary.json` to `--out`, and fails if anything of its own is left behind.

`--rust-live` runs the ignored `live_nats_` tests of the Hub's crates, four at a time. Alone it runs only them. With any filter it adds them beside the chosen worlds. `bun proofs/lib/live.ts` builds them once, with the number of tests each binary holds, and a binary passes only when that many ran and passed.

With `WORLD_BIN` nothing is built. It names a folder with the candidates, `proof-build.json`, `proof-conn-server/` and `live/`, all of `HEAD`.

Every receipt lists its `operations` in the order they were asked for: how long the Hub took to admit each (`admission_ms`) and to finish it (`terminal_ms`), both from the start of the request, and how many steps it reported about itself (`steps`, `null` when its kind reports none). One that the Hub started by itself, such as a rollout, was not asked for and stands under `automatic`, without an admission. The shared helper records them, so a proof does nothing for it.

## Slots

A topology with many proofs runs on several worlds at once. `control` and `app` take four each (`SLOTS` in [run.ts](run.ts)), every other topology one. The longest proof goes first, each to the world that is free soonest. `--world-slots N` allows another number, never more worlds than proofs. Without golden worlds the default is one, because a second enrollment costs more than it saves.

Slots number from `--slot`, 0 unless given, up to 9. Each slot has its own subnet, template, Btrfs pool and guests, so nothing is shared between worlds but the host. The bridge claims the slot: a second run that wants the same one stops before it touches anything. So a run beside another needs a base above the other's last slot, for example `--slot 5`.

A `control` world uses 2 to 3 GiB of memory and may use 9. An `app` world uses up to 2 GiB beside the page cache, up to 5 with it, and may use 19. A warm run of `app` takes at least 13 minutes on its four slots: 40 seconds to bring them up, then about 2,600 seconds of proofs, of which `metrics/lifecycle` alone takes 730 and `ai-router/provider-rollout` 350. The first waits for Prometheus, which scrapes once a minute, and the second follows the Hub's own clock, which looks at a rollout once a minute. The first run on a host also bakes the four golden worlds and takes 20 minutes.

The world takes its `nats-server` from `ORBIT_TEST_NATS_SERVER`, else from `/opt/orbit-runtime/bin`, else from `PATH`, and refuses any other release than the one Orbit pins. The message bus, `orbit-bus`, is one of the candidates and runs beside it in every world. A world is ready once its Hub can use the bus.

## Settings

| Variable | Effect |
| --- | --- |
| `ORBIT_PROOF_PROJECT` | Incus project for guests, images and volumes. Default `default`. |
| `ORBIT_PROOF_POOL` | An existing ZFS pool for the guests. Unset, each world makes a disposable `dir` or loop-file Btrfs pool. |
| `ORBIT_PROOF_GOLDEN=1` | Clone enrolled worlds instead of enrolling each time. Needs `ORBIT_PROOF_POOL` and a project other than `default`. |
| `ORBIT_PROOF_INCREMENTAL=1` | Incremental candidate builds. |
| `ORBIT_TEST_NATS_SERVER` | The `nats-server` binary of every world. |
| `WORLD_RUNNER_FORWARDING` | `1` or `0` forces the bridge's iptables rules on or off. Unset, they are added when the `FORWARD` policy is `DROP`. |

A host that keeps golden worlds needs its own project and pool:

```sh
zfs create -o mountpoint=legacy -o sync=disabled <zpool>/orbit-proofs
incus storage create orbit-proofs zfs source=<zpool>/orbit-proofs
incus project create orbit-proofs -c features.images=true -c features.profiles=true -c features.storage.volumes=true
```

Nothing in this pool outlives a host crash usefully, so `sync=disabled` is safe there and removes most of the package installer's waiting. Never set it on a pool that holds anything else. The Btrfs pools below are mounted without write barriers for the same reason. After a host crash, delete the golden templates and pools of this project instead of trusting them.

## The proof machine

A proof run controls Incus, and whoever does is root on that host. A run also starts and stops hundreds of guests, and one Incus crash or storage stall reaches every project beside it. So a host that does other work runs its proofs in a virtual machine with its own Incus:

```sh
proofs/host/setup-vm.sh vm       # make it, about ten minutes
proofs/host/setup-vm.sh runner   # move the host's registered GitHub runner into it
```

The host has project, pool and network ACL `orbit-proof-vm`, and bridge `orbitproof0`. The ACL lets the machine reach the internet but no private address. Its disk is a file on the host's ext4 or xfs, never a volume of a ZFS pool that others use. Neither it nor the pool inside waits for a flush, because nothing in it needs to outlive a crash: after one, make it again.

Inside, user `orbit-proof` may use Incus and has no sudo. The proofs have project and pool `orbit-proofs`. `/etc/orbit-proof/runner.env` holds the settings, for the runner and for a run by hand.

The default size is Beast's, a host with 16 threads and 128 GB. Set `CPUS`, `MEMORY`, `DISK`, `POOL` or `SUBNET` for another host.

| | Beast |
| --- | --- |
| Machine | 12 CPUs, 24 GiB, 24 GiB swap, 384 GiB disk |
| One shard, warm, `--world-slots 3` | 14 to 16 minutes |
| Least memory free during it | 15.8 GiB |

Keep `--world-slots 3` at this size. With four, eight worlds start at once and some proofs run into their time limits. The swap is needed too: a world freezes a sleeping Instance and swaps it out. The disk is that large because the templates take 120 GiB, and a run that bakes new ones keeps the old until then. With 256 GiB it filled up.

### Inside a container

A machine that is itself a container, such as an Instance with a nested fleet, has no loop devices and no virtual machines, so it runs only topologies without `machines`. It keeps golden worlds as above, with these differences:

- Both pools are made by hand, as directories on a Btrfs filesystem that do not exist yet: the one for `ORBIT_PROOF_POOL`, and for each slot `incus storage create golden-<topology>-<slot> btrfs source=<directory> user.proof-golden=pool`. The volumes notice by themselves that such a pool is an idmapped mount.
- The machine has at least a million ids to give to a guest.
- Guests need names and ports 80 and 443 of the internet from the bridge. Where the machine has only a proxy, something on it has to answer their DNS and pass their connections on to that proxy. A reserved address, such as one of `198.18.0.0/15`, is no use for that: an Instance's own proxy refuses it.

### Pull requests

[proofs-spike.yml](../.github/workflows/proofs-spike.yml) builds everything once on a GitHub machine, then runs one shard on each proof machine, the Rust tests beside the first. It stays off until the repository variable `ORBIT_PROOF_CI_ENABLED` is `true`.

Only `nckrtl` and `orbit-nckrtl[bot]` can start it, from a branch of this repository. Two checks say so, both by account number:

1. The workflow's own condition, on every job.
2. The runner's hook, [job-started-hook.py](host/job-started-hook.py). A pull request can change the workflow but not this file, so it is the one that protects the machine. It takes a pull request only when it is opened or pushed to: otherwise a collaborator could push a workflow that waits until `nckrtl` closes or labels the pull request.

The runner takes only a `.sh` file as its hook, hence [job-started-hook.sh](host/job-started-hook.sh). GitHub still runs the `always()` steps of a job whose hook failed, so for a refused job that file also kills the runner's worker. For an accepted one it runs the runner's earlier hook, if there was one.

`setup-vm.sh runner` stops the host's service for good, keeps a copy in `/var/lib/orbit-proof/actions-runner.host-backup` that only root can read, and starts the same registration in the machine, after Incus. Never start both. A run by hand beside a job needs its own `--slot`, 3 or higher.

## Commands in guests

Incus 7.0.2 has a race that takes down its whole daemon, and with it the sessions of every other project: a command that ends before the client's control socket is connected. So every guest command first waits for one line of input, which the client sends only when all its sockets are up (`gate` in [lib/incus.ts](lib/incus.ts)). Run commands through `exec`, `execAsync` and `script`, never with a bare `incus exec`. A command the daemon cannot start ends just as early, so start guests only with `boot`, which waits for the guest's state to show it is up. Never retry a command to find out.

## The control world

`control` is a managed Hub (2 GiB), `node-a` without a role, `node-b` serving production (2 GiB each) and two plain peers, `allowed` and `denied`. Both Nodes carry the packages of every role, Docker and Varnish included but switched off. A proof can enroll, break or remove any of them, because the reset after it takes about six seconds.

Two parts of it are off until a proof wants them:

- `machine` is a small virtual machine. Growing a mounted Btrfs filesystem needs `CAP_SYS_ADMIN` in the host's user namespace, which an unprivileged container never has, so `node:pool:expand` needs a kernel of its own. Its disk lives on the topology's Btrfs pool. The host needs `/dev/kvm`.
- [fixtures/outside.py](fixtures/outside.py) stands in for what a Hub uses outside its fleet: GitHub's REST API, an S3 bucket and the TLS front that names the calling peer. Everything inside the fleet stays real.

Its Nodes meet on a plain bridge. A proof that needs the tunnel, private names or a Cluster Router builds one with `startVpn` in [lib/vpn.ts](lib/vpn.ts), which takes about 40 seconds.

The other [fixtures](fixtures) are small services a proof starts in a guest: a container registry and an apt repository with packages made on the spot, an application behind a Route, the places a container may try to reach, and clients of the broker. No proof pulls an image or a package from the internet. The one download is the Agent's own, of the pinned `nats-server` release when the broker moves.

## The app world

`app` is an ordinary Hub (2 GiB) with the world's own Git origin, three Nodes and two plain peers, `allowed` and `denied`:

| Node | Roles | For |
| --- | --- | --- |
| `dev` (6 GiB) | `app-dev`, `database`, `websocket` | development Instances, database servers, Docker Processes, Schedules |
| `app-a` (6 GiB) | `app-prod`, `database` | production releases, and where a database server can move to |
| `app-b` (4 GiB) | `app-prod` | a second production Node, which must refuse a database server |

Baking it downloads what its proofs would otherwise wait for: the database and Metrics images by the digests Orbit pins, and the Composer packages of the two PHP applications in [fixtures/php-bridge](fixtures/php-bridge). Inside a proof Composer runs without a network. The downloads left are the Agent's own: the pinned Mailpit release when a Node takes `mail-dev`, `prometheus-node-exporter` from Ubuntu's archive, and the two earlier releases a rollout of provider versions starts from, Grok and CLIProxyAPI, which an Agent takes from their vendors only.

Its Nodes enroll by their bridge address, so none has a WireGuard interface. The fleet's mail is only served on one, and `tunnel` in [lib/tunnel.ts](lib/tunnel.ts) gives two Nodes a real tunnel that holds their addresses. A receipt names the processes of the Hub and the Agents, so a proof leaves them running. One that needs an Agent away for a moment stops it with `SIGSTOP` (`agentAway` in [lib/lifecycle.ts](lib/lifecycle.ts)). One whose product flow restarts a service says so with `restarts`, best with the guests it does that on, so that a restart anywhere else still fails it. Its receipt then names the last processes. Every binary is hashed again either way.

| Proof | What it proves | Warm |
| --- | --- | --- |
| [instance/deploy](instance/deploy.test.ts) | production releases that serve only once verified, through failures of capacity, readiness, activation, switch and public check | 450 s |
| [instance/development](instance/development.test.ts) | development Instances: built from Git, copied, set up, renamed, moved as a seed and removed without touching each other | 185 s |
| [instance/runtime](instance/runtime.test.ts) | real frameworks in an Instance, a repaired PHP bridge, its environment, its mail, and sleep until a visit | 125 s |
| [database/lifecycle](database/lifecycle.test.ts) | database servers, databases, logins and test pools on real engines | 78 s |
| [database/transfer](database/transfer.test.ts) | a populated server that moves with its Instance, or stays where it was | 85 s |
| [process/attachments](process/attachments.test.ts) | a Project's Processes, the Node services an Instance names, and the only destinations it may reach | 145 s |
| [schedule/lifecycle](schedule/lifecycle.test.ts) | Schedules on time on a Node and in an Instance, every run reported | 116 s |
| [firewall/confirm](firewall/confirm.test.ts) | a changed firewall the Node keeps only when it reaches the Hub with it, one it puts back by itself or after a restart, and an emergency opening the kernel closes | not measured |
| [firewall/audit](firewall/audit.test.ts) | the peers that reached a Node over WireGuard, by the port they used, through a replaced firewall table; a temporary grant until its time is over; and what strict access would close | not measured |
| [firewall/access](firewall/access.test.ts) | a Node switched to strict access and back while an Instance uses its database: only the consumer gets in, operator rules stay, an unconfirmed switch undoes itself, the table is back before the Agent, and a table of the operator's own keeps public SSH closed throughout | not measured |
| [websocket/lifecycle](websocket/lifecycle.test.ts) | Reverb, its applications in the broker, and what a visitor and an application say through it | 64 s |
| [metrics/lifecycle](metrics/lifecycle.test.ts) | Prometheus, Grafana, the exporters, and an earlier release's cAdvisor and scrape configuration replaced in place: what stays running, who gets in, the series that go, and an unbroken line for every Instance that stays | 728 s, mostly waiting for scrapes |
| [conn/session-events](conn/session-events.test.ts) | sessions, thread filings and annotations by grant, and every request of a turn, once and in order | 115 s |
| [task/lifecycle](task/lifecycle.test.ts) | a task from the queue to its review: copy, preview, turns, check, wake, a turn sent again and a handoff corrected once | 109 s |
| [ai-router/provider-rollout](ai-router/provider-rollout.test.ts) | the agents' CLIs through the forwarder, a rollout that goes back and one that goes through | 351 s |
| [storage/integrations](storage/integrations.test.ts) | documents in a bucket and database credentials in a vault | 39 s |

Nothing here asks a real model, GitHub, S3 or Vaultwarden:

- [scripted_model.py](fixtures/scripted_model.py) answers the agents, by the rules in [scripted_rules.json](fixtures/scripted_rules.json), and names the model and effort of each call. The pinned Claude and Codex, the forwarder and the Conn Server between them are real.
- [github_app.py](fixtures/github_app.py) is GitHub for one synthetic App. Every Hub in a proof world is started with GitHub's address on its own loopback, so none can reach the real one. It runs no workflow, so whose a red check is and its one rerun ([publish-and-merge](../docs/flows/task/publish-and-merge.mmd)) are proven by the Hub's Rust tests in `crates/hub/src/api/extensions_tests/tasks_merge/red_ci.rs` and by the first qualifying red run after a deployment.
- [outside.py](fixtures/outside.py) also holds the documents' bucket. It checks the whole signature of every request.
- [vault.py](fixtures/vault.py) is both the Bitwarden CLI and its server. Orbit pins no release of that CLI, so the world pins this file, and the proof covers all the Hub does around it but not Bitwarden's encryption.
- [stub.py](fixtures/stub.py) answers what a proof tells it to, for everything smaller.

An Instance runs the Conn Server its Node was given. `candidateConnServer` in [lib/conn-server.ts](lib/conn-server.ts) mounts this checkout's over it, in the containers only, before the first Instance exists. Such a server files its threads over the fleet's tunnel, at `hub.orbit`. This world has neither, so a proof files them through the API.

Use the same guard on the Nodes. Reach into an Instance's container only through `inside` in [lib/instances.ts](lib/instances.ts), which gates the inner command as well.

## Golden worlds

A golden world is one enrolled world per topology and slot, stopped and snapshotted. `up` clones it, replaces every candidate binary while the clones are stopped, and starts them. `attest` then hashes each staged and running binary against `proof-build.json`, so a run always proves `HEAD`.

What a golden world does reuse is the result of enrollment by an earlier candidate. Its recipe key therefore covers the topology, base image, Conn Server, subnet and the sources that shape enrollment (`inputs` in [lib/golden.ts](lib/golden.ts)). A change to any of them, or seven days of age, bakes a new one. If you change enrollment code outside that list, add it there, or run once without `ORBIT_PROOF_GOLDEN`.

A golden world keeps the Conn Server it was baked with, because every Conn merge publishes a new one. Set `WORLD_CONN_SERVER_COMMIT` and `WORLD_CONN_SERVER_SHA256` to choose another. With `WORLD_CONN_SERVER_FALLBACK_COMMIT` and `WORLD_CONN_SERVER_FALLBACK_SHA256`, only a world that must be baked gets the given one. CI sets these. Without them such a world asks GitHub for the newest, with `GH_TOKEN` or `GITHUB_TOKEN` if one is set. GitHub allows an address few requests without a token.

The nested pools need Btrfs. A golden topology therefore keeps one loop-file Btrfs pool per slot, `golden-<topology>-<slot>`, where clones and resets are subvolume snapshots. Do not replace them with block volumes on the ZFS pool. OpenZFS handles every zvol change of a zpool in one thread, which waits without a limit when a zvol it must remove is in use again. Parallel worlds then stall for minutes, and so does every other Incus project on that zpool.

Each topology and slot owns one subnet in `10.241.0.0/16`. Publishing a template removes the ones it replaces in its slot. `bun proofs/world.ts prune-golden` also removes expired and abandoned templates of every slot.
