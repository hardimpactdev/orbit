# Standing Omega Gateway (Beast)

Status on 2026-12-08 23:10 UTC: **running** `f902c71` (Gateway and every agent). The standing Omega Gateway and its NATS
server run on Beast's host (Node 9) as two Processes of the running Orbit, as user `nckrtl`, without sudo. Slice 5 moves the
Gateway to the gateway node.

| Node | Roles | Agent | Notes |
| --- | --- | --- | --- |
| `beast` (10.44.0.7) | `app-dev`, `database` | `f902c71` | serving host; every dev Instance (see "Projects" below); PostgreSQL 18 server `beast-pg` |
| `sabre` (10.44.0.10) | `app-dev` | `f902c71` | no Instance; bridge `orbitomegainst0` moved to 10.253.2.1/24 (see "Sabre bridge" below) |
| `shark` (10.44.0.11) | `app-prod`, `websocket` | `f902c71` | production Instance `nckrtl-prod.omega` (15); Reverb `v1.14.0` on 127.0.0.1:8790 |
| `nick` (10.44.0.6), `mini` (10.44.0.9) | none, no agent | none | operator nodes (macOS), each with a grant to `beast`; health `agentless` |

## Reach it

| What | Address | Auth |
| --- | --- | --- |
| Gateway HTTP API | `http://10.44.0.7:8452` (`/health`, `/api/v1/...`) | the caller's WireGuard address: a node, with Gateway authority or a grant (no bearer token) |
| NATS | `nats://10.44.0.7:4252` | the Gateway's nkey, or a node's nkey through the auth callout; anonymous clients are refused |
| NATS WebSocket (record events) | `ws://10.44.0.7:8453` (`GET /api/v1/realtime` answers this `url`) | a 15-minute grant from `POST /api/v1/realtime/auth`; grants work only on this listener |

Both listen only on Beast's WireGuard address. Gateway settings: `ORBIT_SUBJECT_PREFIX=omega`, `ORBIT_DOMAIN_SUFFIX=omega`,
`ORBIT_SERVING_NODE=beast`, `ORBIT_SERVING_ADDRESS=10.44.0.7`, `ORBIT_WIREGUARD_CIDR=10.44.0.0/24`,
`ORBIT_REALTIME_URL=ws://10.44.0.7:8453`. Calls from Beast itself act as `beast`, the serving host, which
has control-plane authority. Nick's Mac (`nick`) and the Mini (`mini`) are nodes without an agent (`node:add` with
`"agent": false`), each with an access grant to `beast` (`PUT /api/v1/nodes/beast/access/<node>`), so the HUD and scripts
on them call the API with no token. Any other caller gets `403` (`peer.identity_unknown` or `node_access.required`).
There is no bearer token: `ORBIT_TOKEN` and `etc/gateway.token` were removed on 2026-12-08. An Omega agent joins with `ORBIT_NATS_URL=nats://10.44.0.7:4252`,
`ORBIT_SUBJECT_PREFIX=omega` and `ORBIT_NATS_CREDENTIALS` set to the nkey node add issued it (README "Running next to the
current Orbit").

## Orbit Processes (Node 9, beast)

| Process | Id | Unit | Command |
| --- | --- | --- | --- |
| `omega-standing-nats` | **2972** | `orbit-process-2972-omega-standing-nats.service` | `~/omega-standing/bin/run-nats` |
| `omega-standing-gateway` | **2973** | `orbit-process-2973-omega-standing-gateway.service` | `~/omega-standing/bin/run-gateway` |

Both: runtime `systemd`, user `nckrtl`, working folder `/home/nckrtl/omega-standing`, restart `always`, `keep_alive`.
Manage them only through Orbit: `orbit process:stop|start|restart|logs <id>` (works on Beast) or the Orbit MCP `process-*` tools.

## Layout on Beast (`/home/nckrtl/omega-standing`, mode 0700)

```
bin/
  run-nats            # exec runtime/current/bin/nats-server -c etc/nats.conf
  run-gateway         # loads etc/gateway.env, exec runtime/current/bin/orbit-gateway
  stage [ref]         # build origin/<ref> (default main), put it in runtime/<short sha>, print the name
  update <version>    # swap the Gateway to runtime/<version>, roll back on a failed health check
etc/                  # mode 0700, every file 0600
  nats.conf           # listen 10.44.0.7:4252, JetStream in data/nats, `include nats-auth.conf`,
                      # `websocket { host: "10.44.0.7", port: 8453, no_tls: true }` (WireGuard only)
  nats-auth.conf      # `orbit-gateway nats-config` output: accounts (ORBIT, and SYS for CONNZ/KICK) and auth callout,
                      # public keys only
  gateway.env         # ORBIT_LISTEN, ORBIT_NATS_URL, ORBIT_SUBJECT_PREFIX, ORBIT_DOMAIN_SUFFIX, ORBIT_DB, APP_KEY,
                      # ORBIT_NATS_SEED, ORBIT_NAME_PREFIX, ORBIT_SSH_KEY_DIR, ORBIT_SERVING_NODE, ORBIT_SERVING_ADDRESS,
                      # ORBIT_WIREGUARD_CIDR (required: the subnet whose addresses are caller identities),
                      # ORBIT_REALTIME_URL (the NATS WebSocket listener)
  app.key             # APP_KEY (base64:, 32 random bytes) for the laravel-rust encrypted columns
  nats.seed           # ORBIT_NATS_SEED (base64:, 32 random bytes): the Gateway's NATS user and the auth callout's issuer
runtime/
  current -> f902c71
  f902c71/
    VERSION           # commit, build time, NATS version
    bin/orbit-gateway
    bin/orbit-agent
    bin/nats-server   # v2.15.2, Orbit's version, checked against the release SHA256SUMS
data/                 # mode 0700
  gateway.db          # SQLite, WAL (header bytes 18-19 are 2; -wal and -shm present)
  nats/               # JetStream store (account ORBIT)
backups/              # one folder per update: gateway.db (+ -wal/-shm), app.key and nats.seed
src/
  orbit-omega/        # clone of hardimpactdev/orbit-omega, detached at the staged commit
  target/             # cargo target folder
  nats/               # nats-server download and SHA256SUMS
```

Never print `app.key`, `nats.seed` or a `*.nkey` into logs or chat. Keep `app.key` and `nats.seed` with every backup:
encrypted columns cannot be read without `app.key`, and without `nats.seed` every node needs new credentials. Never rotate
`app.key` without re-encrypting.

Current version: `f902c71`, started 2026-12-08 22:17 UTC and restarted at 22:49 UTC with the realtime listener (see
"Rollout to f902c71" below). `0f13c6d` stays in `runtime/` for rollback. Older folders do not open the current database (one schema migration) or speak
to the current agents (presence on JetStream KV).

## Update

On Beast, after the new commit passed on a dev copy. Before v1 the Gateway and the agents are one release: restage the
Gateway with `update`, then update every agent (`node:converge` on each node) at once. There is no mixed-version window to
plan for: an agent ignores order fields it does not know, but the Gateway never shapes an order for an older agent.

```
V=$(~/omega-standing/bin/stage)        # or: stage <branch>
~/omega-standing/bin/update "$V"
```

When Beast's load is high, build on Shark instead (`~/omega-fanout/fanout-build.sh shark --sync <checkout> --task <name> --
build --release --locked -p orbit-gateway -p orbit-agent`), then lay out `runtime/<sha>` as `stage` does (copy both binaries
from Shark over the LAN, `nats-server` from `src/nats/`, and a `VERSION` file).

Then roll the agent out. The agent Tool needs an `https` release pin, and Beast has no sudo, so publish the build as a
pre-release of hardimpactdev/orbit-omega (`orbit-agent-<sha>`, asset `orbit-agent-<sha>-linux-x86_64.tar.gz` with
`orbit-agent` at its root, plus `SHA256SUMS`). Then run `POST /api/v1/tools/<agent tool id>/update` with
`{"desired_version":"<sha>","release":{"url":…,"sha256":…,"source":"orbit-agent"}}` on each node (agent Tools: `beast` 4,
`sabre` 1, `shark` 2), and `node:converge`. A node whose agent folder already holds the binary (put there by hand) answers
`unchanged` and gets its markers.

Before `update`, check two things in `git log <old>..<new>`:

- **New required Gateway settings.** Add them to `etc/gateway.env` first; the running binary ignores them.
- **A changed `orbit-gateway nats-config`.** Render it with the new binary into a temp folder next to a copy of `nats.conf`, check it
  with `runtime/<new>/bin/nats-server -c <copy> -t`, and after `update` install it as `etc/nats-auth.conf` (mode 0600) and run
  `orbit process:restart 2972`. The Gateway and the agents reconnect on their own.

`update <version>`:

1. Stops Process 2973 through `orbit process:stop` and checks that `/health` no longer answers.
2. Backs up `data/gateway.db`, `-wal` and `-shm` with `etc/app.key` and `etc/nats.seed` to `backups/<UTC time>-<old>-to-<new>/` and runs
   `PRAGMA integrity_check` on the copy (on failure it starts the old binary again and stops).
3. Points `runtime/current` at `<version>` (atomic rename).
4. Starts Process 2973 and polls `http://10.44.0.7:8452/health` for up to 30 seconds.
5. On a failed check: stops the Process, restores the database files from the backup, points `current` back at the previous
   version, starts it and checks health again.

Exit codes: 0 healthy on the new version; 2 rolled back and healthy on the previous version; 3 rollback is not healthy
(read `orbit process:logs 2973`); 1 bad input or an aborted stop or backup.

The previous version folder stays in `runtime/` for manual rollback: `~/omega-standing/bin/update <previous>`. To roll back to an
older database as well, stop 2973, copy `gateway.db*` from the chosen `backups/` folder into `data/` (remove the current `-wal` and
`-shm` first), point `current` at the matching version and start 2973. NATS keeps running through an update; restart it
(`orbit process:restart 2972`) only when its binary or config changes.

Both paths were tested on 2026-12-07: a version whose binary exits at once was rolled back (exit 2, healthy on `ed9bcf9`), and a
swap to a copy of `ed9bcf9` and back succeeded (exit 0). The test versions and their backups were removed.

## Projects (2026-12-08 23:10 UTC)

All dev Instances run on Beast, because clients reach `*.omega` only through running Orbit's Caddy on Beast `:443`
(`*.omega` forwards to Omega's Caddy on `127.0.0.1:8480`). That Caddy serves a static certificate from running Orbit's
root, which the Mac trusts. It names `<project>.omega` and `*.<project>.omega` for Nick's Projects, so name a default
`<project-slug>.omega` and a copy `<name>.<project-slug>.omega`. A bare `*.omega` wildcard is not accepted by clients.

| Project | Instance | Route | Processes | Database (on `beast-pg`) | Seed |
| --- | --- | --- | --- | --- | --- |
| `nckrtl` (1) | `default` 11, `feature-pg` 14 (copy), `production` 15 (Shark) | 1 `nckrtl.omega`, 2 `nckrtl-feature.omega`, 3 `nckrtl-prod.omega` | 1, 3 `vp-dev`; 5 `ssr` | 1 `nckrtl`, 2 `nckrtl-prod` | |
| `conn-radar` (2) | `default` 16, `feature` 19 (copy) | 4 `conn-radar.omega`, 6 `feature.conn-radar.omega` | 6, 12 `queue`; 7, 13 `vp-dev` | 3 `conn-radar` (`conn_radar`) on 16 | `seed-b125bc66…` |
| `treadmill-website` (3) | `default` 17, `feature` 20 (copy) | 5 `treadmill-website.omega`, 7 `feature.treadmill-website.omega` | 8, 14 `queue`; 9, 15 `vp-dev` | 4 `treadmill` on 17 | `seed-dc00d24f…` |

Both new Projects are Laravel apps with Inertia, React and SSR (`vp` / Vite+), created on SQLite. Each default runs on
PostgreSQL through `instance:database:add` (`DB_*` keys, host `10.253.2.1`). Their schema came from `php artisan migrate`
in the Instance (the `migrate` setup step, with `--seed` for conn-radar). Neither held SQLite data worth moving, so no
pgloader. The copies attach no database: their `.env` holds no `DB_*` or Reverb key and Laravel falls back to SQLite.

How they got here: the cancelled first run made 16 and 17 on Sabre, the two databases, and copy 18. 18 was destroyed,
16 and 17 moved with `instance:transfer` to Beast (run them one at a time, see the bug below), the treadmill Route got
its covered name with `route:update`, and a deploy of each default retook its seed after the attach (a transfer leaves a
default without a seed). Then `instance:create` made the copies: conn-radar 21.7 s, treadmill 314.9 s, of which 290 s
were one `vp install` stalled on a single npm connection; `instance:setup` on the same copy then took 11.5 s in total
(`vp install` 4.8 s).

Checked from the Mac over `https://` on `:443` with no `-k`: `/`, `/up` and `/__orbit/vite/@vite/client` answer 200 on
all four domains. HMR: a WebSocket to `wss://<domain>/__orbit/vite/hmr?token=<wsToken>` (protocol `vite-hmr`) answers
`connected`, and an edit of `resources/js/pages/Home.tsx` in the container arrives as a `js-update`. Egress: the
containers have `HTTPS_PROXY=http://10.253.2.1:3128` (`orbit-omega-proxy`, which logs each request). A private target
gets `403 proxy.deny private_ip`. A connection without the proxy does not get out (no DNS, and a direct IP times out).

Known bug: two `instance:transfer` calls at once to the same node get the same Conn Server port (`db::conn::free_port`
reads only recorded ports, and a transfer records its port when it ends). The second import fails at the proxy device
(`address already in use`) and rolls back cleanly.

## Rollout to f902c71 (2026-12-08 22:15 to 22:50 UTC)

From `0f13c6d` to `f902c71` (Schedule run reporter `12d4f7f`..`00eb214`, project import and docs commits). No new
Gateway setting, and `orbit-gateway nats-config` rendered the same file.

1. **Gateway.** `bin/stage` (the first try was cut off by a session halt before `update`; nothing had changed), then
   `bin/update f902c71`: exit 0. Backup: `backups/20261208T221740Z-0f13c6d-to-f902c71/`.
2. **Agents.** Pre-release `orbit-agent-f902c71` (sha256 `b7908684…76eb0a`), then `POST /api/v1/tools/{4,1,2}/update`.
   Each answered `applied`, with no sudo.
3. **Converge.** The first `node:converge` on each node loaded Caddy and rebuilt the Instance image (it now installs
   `curl`, which the container's Schedule reporter uses). No Instance has a Schedule, so no reporter was installed. The
   second converge answered `unchanged` on all three, and every drift item matches (agent `f902c71`).
4. **Realtime listener** (for the HUD and Conn). `websocket { host: "10.44.0.7", port: 8453, no_tls: true }` went into
   `etc/nats.conf` (checked with `nats-server -t`), `ORBIT_REALTIME_URL=ws://10.44.0.7:8453` into `etc/gateway.env`, then
   `orbit process:restart 2972` and `2973`. Backup of both files: `backups/20261208T224941Z-realtime-ws/`.
   `GET /api/v1/realtime` answers `"url": "ws://10.44.0.7:8453"`. From the Mac, a WebSocket upgrade on `:8453` answers 101
   and `POST /api/v1/realtime/auth` answers 200. The listener binds the WireGuard address only, and Beast's ufw already
   admits the Mac on it (no firewall change).
5. **Checks.** `nckrtl.omega` and its `/__orbit/vite/@vite/client` answer 200 from the Mac, `nckrtl-prod.omega` (Shark
   `:8443`) answers 200, and all Instances are `active`. Running Orbit's units and Instances are as they were.

## Rollout to 0f13c6d (2026-12-08 21:00 to 21:30 UTC)

From `5022509` to `0f13c6d` (Slice 2 close-out). Backup: `backups/20261208T211800Z-5022509-to-0f13c6d/`. It also holds the
old `nats-auth.conf`, the old `gateway.env` and the removed `gateway.token`.

1. **Settings.** `ORBIT_WIREGUARD_CIDR=10.44.0.0/24` added to `etc/gateway.env` before the swap. The Gateway does not start
   without it.
2. **Gateway.** `bin/stage` (10 min on Beast), then `bin/update 0f13c6d`: exit 0. The schema step runs on every start and
   added `conn_held_sessions` to the adopted database.
3. **NATS.** `nats-config` now adds a `SYS` account that exports `$SYS.REQ.SERVER.*.CONNZ` and `.KICK` to `ORBIT`, so the
   Gateway can drop a realtime client whose access ends. The new file was checked with `nats-server -t`, installed, and 2972
   was restarted. Anonymous clients still get `Authorization Violation`.
4. **Agents.** Presence and node permissions did not change, so the agent Tool path worked on all three nodes, with no sudo
   and no hand copy: pre-release `orbit-agent-0f13c6d` (sha256 `a6e0cc43…9c4ece`), then `POST /api/v1/tools/{4,1,2}/update`.
   Each answered `applied`.
5. **Token.** `ORBIT_TOKEN` was taken out of `etc/gateway.env` and `etc/gateway.token` was deleted. Nothing reads them.
   Process 2973 was restarted without them and is healthy.
6. **Converge.** The first `node:converge` on each node loaded Caddy and built runtime `535ba591b2eb`. On Shark it also rebuilt
   the app-prod image (89 s). The second converge answered `unchanged` on all three. Drift: every item matches, and the agent
   is `0f13c6d`.
7. **Checks.** `nick` and `mini` show health `agentless`. From both, `GET /api/v1/gateway/status` and `/nodes/sabre` answer
   200 with no token. Sabre gets `403 node_access.required` for `/nodes/beast`. `nckrtl.omega` answers 200 with 4
   `latestArticles`, and `/__orbit/vite/@vite/client` answers 200. `nckrtl-feature.omega`, `nckrtl-prod.omega` (Shark `:8443`)
   and Sabre's `conn-radar`, `treadmill` and `conn-radar-feature` answer 200. Instances 11 and 14 to 18 are `active`.
8. **No redeploy needed.** Production Instance 15 keeps serving its live release from the image it was built on. A
   deploy of its branch head is refused (`deployment.selection_invalid`), because that commit is already kept as `old`.
   The next deploy of a new commit uses the rebuilt image.

## Rollout to 5022509 (2026-12-08 17:52 to 18:50 UTC)

From `2a743ea` to `5022509` (Slice 3 `beast-upgrade`). Backups: `backups/20261208T180041Z-2a743ea-to-5022509/` (the
`2a743ea` database, before adoption) and `backups/20261208T180455Z-2a743ea-to-5022509/`.

1. **Gateway.** `ORBIT_SERVING_NODE=beast` and `ORBIT_SERVING_ADDRESS=10.44.0.7` added to `etc/gateway.env` before the
   swap: from `bbb515e` the API admits callers by WireGuard address only. Without the serving host, nobody, Beast included, may
   call it. The schema migration backfills `nodes.wireguard_ip` from each node's IPv4 `host`.
2. **Agents across the presence change.** `042a398f` moved presence and node state to JetStream KV. The new Gateway sees an
   older agent as offline, so it refuses the agent Tool (`tool.node_offline`). The old Gateway's auth callout refuses the new
   agent's `$KV.omega_presence.<node>` puts, so a swap sent from the old Gateway rolls back
   (`tool.agent_health_check_failed`). On Beast, which has no sudo, the order went out from the old Gateway and the
   Gateway changed under it. Steps: stop 2973, restore the `2a743ea` database from the first backup (the old binary refuses
   an adopted database: `table nodes already exists`), flip `current` to `2a743ea` and start it. Send `tool.update` with the
   pin. As soon as `orbit-omega-agent-install.service` is active, run `bin/update 5022509` and `orbit process:restart 2972`.
   The new agent reconnects under the new callout inside the swap's 30 s window, and the swap succeeds. Sabre and Shark: copy the
   binary into `/opt/orbit-omega-agent/5022509/bin/` with sudo, flip `current` and restart the unit. Then the Tool pin on all
   three answered `unchanged`. Check `git log <old>..<new>` for presence, auth or permission changes before an update.
3. **Operator nodes.** `nick` (10.44.0.6) and `mini` (10.44.0.9), `agent: false`, `platform: macos`, each granted to
   `beast`. From the Mac and the Mini over WireGuard with no token, `GET /api/v1/gateway/status` and `GET /api/v1/nodes/sabre`
   answer 200. Sabre, without a grant, gets `403 node_access.required`.
4. **Wave 4 and 5 notes.** No Instance was asleep. `POST /api/v1/routes/converge` on each node loaded Caddy over admin.sock.
   No production Instance existed and no node had `/opt/orbit-omega-production-runtime`. `{"roles":["app-dev"],"full":true}`
   converged each node. `ORBIT_GATEWAY_URL` was in neither `gateway.env` nor an `agent.env` (Beast's is root-only and was not
   read). A dev Instance made before Wave 4A keeps a FrankenPHP config without `/__orbit/vite` until a dev deploy
   (`POST /api/v1/instances/<id>/deploy`) renders it again. `nckrtl.omega` needed one.
5. **Sabre bridge.** The full converge failed on Sabre: the image build could not reach the egress proxy at
   `10.253.0.1:3128`. Running Orbit has a temporary bridge table on Sabre (`bridge orbit_seed_proxy_bridge`, "Temp
   2026-12-06") that rewrites every veth packet to `10.253.0.1:3128` towards its own Squid at `10.253.1.1`. That Squid's input rule
   then resets the connection. Omega's Sabre bridge had `10.253.0.1/24`. With no Omega Instance on Sabre, the bridge was set
   to `10.253.2.1/24` (`incus network set orbitomegainst0 ipv4.address=10.253.2.1/24`), and the next converge moved the proxy and
   `NO_PROXY` with it. Running Orbit's table stays untouched.
6. **Roles.** `database` on Beast (Docker kept running; the drop-in only orders the next start), `websocket` on Shark, and
   Shark moved from `app-dev` to `app-prod` (`zfs_parent_dataset: data`, pool and project `orbit-omega-releases`).
7. **End state.** `node:converge` on all three twice: the second sent nothing. `drift.items` all match (roles in sync,
   agent `5022509`).

## Health check output (2026-12-07 11:41 UTC)

From Beast:

```
$ curl http://10.44.0.7:8452/health
{"status":"ok"}
$ curl -H "Authorization: Bearer $(cat ~/omega-standing/etc/gateway.token)" http://10.44.0.7:8452/api/v1/gateway/status
{"data":{"version":"0.1.0","started_at":"2026-12-07T11:41:25.158996962Z","uptime_secs":6,"nats_connected":true,"database_ok":true,"nodes":{"total":0,"online":0}}}
$ curl http://10.44.0.7:8452/api/v1/gateway/status     # no token
HTTP 401
```

From the Mac (nick.local) over WireGuard: the same `{"status":"ok"}` and status body (`nats_connected: true`,
`database_ok: true`). Sabre and Shark get `{"status":"ok"}` from `/health` and the NATS `INFO` line from `10.44.0.7:4252`.

Gateway log at start:

```
INFO async_nats::connector: connected successfully server=4252 max_payload=1048576
INFO orbit_gateway: orbit-gateway started listen=10.44.0.7:8452 db=/home/nckrtl/omega-standing/data/gateway.db nats=nats://10.44.0.7:4252 subjects=omega
```

## Sabre and Shark (2026-12-07 14:25 UTC): enrolled with NATS credentials

Sabre (`10.44.0.10`) and Shark (`10.44.0.11`) were first enrolled at 12:06 to 12:12 UTC on the open NATS, then stopped until
NATS authentication was live (Recall `orbit-omega-nats-auth`). At 14:14 to 14:16 UTC the move below added them again: each
has its own nkey (`/etc/orbit-omega/nats.nkey`, root, 0600) and seal key (`/var/lib/orbit-omega/agent/seal.key`), runs agent
`758fe8b`, is online with app-dev `active`, and passed the Instance proof.

- Bootstrapped with `swamp workflow run node-bootstrap` from `swamp/` on Beast: `ssh_user` and `login_user` `nckrtl` (the
  running Orbit's login user there), `ssh_identity_file` Beast's `~/.ssh/id_ed25519`, `name_prefix` `orbit-omega`,
  `subject_prefix` `omega`, `http_port` 8480, `https_port` 8443, `harden_ssh` false. Root login stays as it was:
  `prohibit-password`, with the running Orbit's keys in root's `authorized_keys`.
- Agent unit `orbit-omega-agent.service`; `/etc/orbit-omega/agent.env` has `ORBIT_NAME_PREFIX=orbit-omega`.
- `/opt/orbit-omega-runtime`: the agent build (`<sha>/bin/orbit-agent`) and app-dev's version
  (`<php>-<composer>-<agent digest>`, with PHP, Composer and a copy of the agent), `current` on the latter.
- Incus pool `orbit-omega-instances` on ZFS `orbit-tasks/orbit-omega-instances` (Sabre) and `data/orbit-omega-instances`
  (Shark); project `orbit-omega-instances`; bridge `orbitomegainst0` (10.253.0.1/24) with ufw rules commented
  `orbitomegainst0-*`.
- Proof (14:17 to 14:23 UTC): on each node a `laravel-app` Project `proof-<node>` (`laravel/laravel`, branch `10.x`, setup
  steps `composer install`, `.env` with a key, file sessions and cache), its `default` Instance and a copy `copy-one`. All four
  Instances went `active`, run PHP 8.5.13 from `/opt/orbit-omega-runtime/current`, and answer `GET :8080/` from the node with
  200 and the Laravel welcome page (26757 bytes). All were destroyed with their Projects; no Omega container is left.
- Laravel 11 and later fail on these Instances: `Str::studly` calls `mb_split`, and Orbit's static PHP 8.5.13 build
  (`pins::STATIC_PHP`, also the running Orbit's `/opt/orbit-runtime`) is configured with `--disable-mbregex`. Every request of a
  fresh `laravel/laravel` 12.x answers 500 (`Call to undefined function Illuminate\Support\mb_split()`). Hence `10.x` above;
  Composer blocks Laravel 10 for advisories, so the throwaway proof Project set `audit.block-insecure false`. The fix is a
  static PHP build with mbregex, in the PHP build of hardimpactdev/orbit.

The first agent on a node is copied by hand: `~/omega-standing/bin/stage`, then copy `runtime/<sha>/bin/orbit-agent` to
`/opt/orbit-omega-runtime/<sha>/bin/` on the node and flip `current` to it before node-bootstrap starts the unit. Role add
app-dev then builds a full version (PHP, Composer, the agent) and flips `current` to it. Later agents roll out through the
core agent Tool (`13669e5`, `dev/agent-tool-contract.md`): its install builds the complete next version from `current`, so
Instances keep PHP. That path is not yet exercised on Sabre and Shark.

### Move to NATS authentication and sealed orders

Done on 2026-12-07 14:13 to 14:16 UTC (`0d83c11` to `758fe8b`); the old state is in
`backups/20261207T141357Z-0d83c11-to-758fe8b-nats-auth/` (`gateway.db`, `app.key`, `nats.seed`, `nats.conf`, `nats-store/`).
The old database held only the Sabre and Shark records, their app-dev roles and 12 proof Operations: no Project, Instance,
database, Route or Process. Check that again before you repeat these steps on a database that may hold real records.
These steps move a Gateway to the version with NATS
authentication and sealed orders (README "NATS authentication and sealed orders"). They start a fresh `gateway.db` and a fresh
JetStream store, so Sabre and Shark are added again. Run them on Beast as `nckrtl`, in one sitting: steps 6 and 7 must fit in
node add's 600-second wait. `cd ~/omega-standing` first. Never print `etc/*.seed`, `app.key`, the token or a `*.nkey`.

1. **Stage the build.** `V=$(bin/stage)`, then `ls runtime/$V/bin` shows `orbit-gateway`, `orbit-agent` and `nats-server`.
2. **Stop the Gateway and set the old state aside.**
   ```
   orbit process:stop 2973
   B=backups/$(date -u +%Y%m%dT%H%M%SZ)-$(readlink runtime/current)-to-$V-nats-auth; mkdir -p "$B"
   mv data/gateway.db data/gateway.db-wal data/gateway.db-shm "$B"/ 2>/dev/null; cp -p etc/app.key etc/nats.conf "$B"/
   ```
   The new Gateway builds a fresh `gateway.db` from its migrations. `APP_KEY` stays (`etc/app.key`, already in `gateway.env`).
3. **Make the Gateway's NATS key.** It sits next to the token and `APP_KEY`, root of every NATS identity the Gateway has:
   ```
   (umask 077; echo "base64:$(head -c 32 /dev/urandom | base64)" > etc/nats.seed)
   (umask 077; printf 'ORBIT_NATS_SEED=%s\n' "$(cat etc/nats.seed)" >> etc/gateway.env)
   cp -p etc/nats.seed "$B"/
   ```
   `bin/update` copies `etc/nats.seed` into each backup next to `app.key` (added on 2026-12-07): without it a restored
   database still works, but every node needs new credentials.
4. **Turn on authentication in Process 2972.** Render the authorization part (public keys only) and include it:
   ```
   (set -a; . etc/gateway.env; set +a; runtime/$V/bin/orbit-gateway nats-config) > etc/nats-auth.conf
   chmod 600 etc/nats-auth.conf
   printf 'include nats-auth.conf\n' >> etc/nats.conf
   mv data/nats "$B"/nats-store && mkdir -m 0700 data/nats
   orbit process:restart 2972
   ```
   The streams now live in the `ORBIT` account, so the old store (account `$G`) is set aside rather than reused. Check that an
   anonymous client is refused:
   ```
   timeout 3 bash -c 'exec 3<>/dev/tcp/10.44.0.7/4252; head -1 <&3 >/dev/null; printf "CONNECT {}\r\nPING\r\n" >&3; head -1 <&3'
   # -ERR 'Authorization Violation'
   ```
5. **Start the new Gateway.** `bin/update` cannot run here, because it backs up a database that no longer exists. Flip and start
   by hand:
   ```
   ln -sfn "$V" runtime/current.new && mv -T runtime/current.new runtime/current
   orbit process:start 2973
   curl -s http://10.44.0.7:8452/health
   curl -s -H "Authorization: Bearer $(cat etc/gateway.token)" http://10.44.0.7:8452/api/v1/gateway/status   # nats_connected: true, nodes 0
   ```
   `orbit process:logs 2973` shows `connected successfully` and no `NATS connection refused` for the Gateway itself.
6. **Put the new agent on Sabre and Shark.** The "To roll a new agent out" steps above, without the restart: copy
   `runtime/$V/bin/orbit-agent` to `/opt/orbit-omega-runtime/$V/bin/` on each node and flip `current` to it. The agents stay
   stopped and disabled.
7. **Add each node.** node:add installs the credentials itself over its SSH session (the Swamp `node-bootstrap` workflow
   is gone). Put Beast's `~/.ssh/id_ed25519` in the Gateway's key folder as `gateway` (`ORBIT_SSH_KEY_DIR`, default
   `/etc/orbit-omega/ssh` with `ORBIT_NAME_PREFIX=orbit-omega`; readable only by the Gateway's user). For each of Sabre
   (`10.44.0.10`) and Shark (`10.44.0.11`), with `<node>` its Gateway name and `<fp>` the output of
   `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on it:
   ```
   curl -s -H "Authorization: Bearer $(cat etc/gateway.token)" -H 'Content-Type: application/json' \
     -d '{"name":"<node>","host":"<address>","ssh_host_fingerprint":"<fp>","ssh_user":"nckrtl","login_user":"nckrtl",
          "http_port":8480,"https_port":8443,"harden_ssh":false,"roles":["app-dev"]}' http://10.44.0.7:8452/api/v1/nodes
   ```
   node.add issues the node's nkey, installs the seed as `/etc/orbit-omega/nats.nkey` (root, 0600), adds
   `ORBIT_NATS_CREDENTIALS` to `agent.env`, and enables and starts `orbit-omega-agent.service` again; no seed leaves the
   Gateway. The agent makes `/var/lib/orbit-omega/agent/seal.key` on its first start and its first heartbeat lets `node.add` go
   on: `node.setup` (gnupg; root login stays, as `harden_ssh` is false), then `role.add app-dev`, which builds an app-dev
   version carrying the new agent and flips `current`.
8. **Check.** `GET /api/v1/nodes` shows both nodes online with app-dev `active` and a `nats_key` and `seal_key` each. Repeat the
   Instance proof (under "Sabre and Shark" above). `orbit process:logs 2973` shows `seal key recorded` once per node.

To roll back: stop 2973, take `include nats-auth.conf` out of `etc/nats.conf`, put `$B/nats-store` back as `data/nats` and
`$B/gateway.db*` back into `data/`, restart 2972, flip `current` to the previous version and start 2973. The nodes then need the
previous agent (flip `current` back on each and restart it); the new agent does not start without `ORBIT_NATS_CREDENTIALS`.

## Changes from the laravel-rust move (`dev/laravel-rust-move.md`)

Update past `ed9bcf9` with these in mind:

1. **Database (step 2, `24bb04d`).** The Gateway now builds its schema from laravel-rust migrations and records them in a
   `migrations` table. A `gateway.db` from the rusqlite Gateway has no such table, so the new Gateway fails on
   `CREATE TABLE nodes`. The standing database holds no real rows: stop 2973, move `data/gateway.db*` into a backup folder,
   and start 2973; it builds a fresh database. `update` cannot roll back across this step without the moved file.
2. **Secrets (step 3, `1ada87f`).** `APP_KEY` from `etc/app.key` is now read and required: the Gateway does not start
   without a valid key, and every stored password, app secret and `.env` value is encrypted with it. Keep `app.key` with
   every backup, as the backups already do. A Gateway older than step 3 cannot read the encrypted values.
3. **Actions over JetStream (step 4, `d752368`).** The Gateway sends orders on the `<PREFIX>_ORDERS` stream and reads
   receipts from `<PREFIX>_RECEIPTS` (here `OMEGA_ORDERS`, `OMEGA_RECEIPTS`); request/reply is gone. `etc/nats.conf` already
   enables JetStream (`data/nats`). Update the Gateway and every agent (Sabre, Shark) together: an agent older than
   `d752368` answers no order, and a newer agent finds no consumer until the newer Gateway made it. Each agent keeps a
   results journal in `/var/lib/<prefix>/agent/journal` (root only).
4. **NATS authentication and sealed orders.** NATS refuses anonymous clients; the Gateway needs `ORBIT_NATS_SEED` and every
   agent `ORBIT_NATS_CREDENTIALS`. Orders carry their params sealed to each node's key, so a Gateway and agents from before this
   change cannot talk to each other. See "Move to NATS authentication and sealed orders" above.
5. **Per-node `RoleSettings` (`7cefb86`, `702d40f`, `1a7b559`, `a886d4e`).** `nodes.settings` (delivered to
   `/var/lib/orbit-omega/agent/role-settings.json`) now owns Caddy ports (`caddy_http_port`, `caddy_https_port`), Mailpit ports,
   and Incus/ZFS settings. Sabre and Shark were enrolled at `758fe8b` with `http_port: 8480` and `https_port: 8443` in `node.add`
   and `/etc/orbit-omega/agent.env` (no `role-settings.json`). Upgrade in this order so neither node reverts to `:80`/`:443`:
   1. **Upgrade the standing Gateway first** to a commit at or after `a886d4e` (`V=$(~/omega-standing/bin/stage) && ~/omega-standing/bin/update "$V"`).
      Migration `2026_12_08_000000_backfill_node_role_settings` populated Sabre and Shark's `nodes.settings` from their
      stored `node.add` inputs (`{"caddy_http_port":8480,"caddy_https_port":8443}`). The standing database ran it; item 7
      removed it with the rest of the earlier chain.
   2. **Stage and restart the new `orbit-agent` on Sabre and Shark.** On first startup with `role-settings.json` absent, the
      agent seeds `/var/lib/orbit-omega/agent/role-settings.json` once from the `ORBIT_*` variables in
      `/etc/orbit-omega/agent.env` (omitting values equal to Orbit defaults), preserving `8480`/`8443` immediately across the
      restart.
   3. **Converge Sabre and Shark** (`POST /api/v1/nodes/sabre/converge`, `POST /api/v1/nodes/shark/converge`), then confirm
      `GET /api/v1/nodes/sabre` and `GET /api/v1/nodes/shark` show `"settings":{"caddy_http_port":8480,"caddy_https_port":8443}`
      and `"health":"healthy"`.
   4. **Enroll Beast** following `dev/beast-node.md`.
6. **One order shape (Wave 1C).** The Gateway always sends the current order shape; agents no longer name `features` in
   their heartbeat, and nothing answers `node.agent_outdated`. Before v1 the Gateway and every agent are restaged together
   (see "Update"): stage the Gateway, then update each agent with `node:converge` right after. An agent ignores an order
   field it does not know, so an older agent still runs the converge that updates it; fields that shape a unit, a path or
   network access stay strict, and such an order fails on an older agent until its update.
7. **One schema migration (Wave 1C).** The 40 earlier migrations are now one, `2026_12_07_000000_schema`, which builds
   the whole schema. The one-time fix-ups that ran at startup are gone: the `nodes.settings` backfill from `node.add`,
   the clearing of stored `environment_file` values outside the workspace, and the removal of stored dev-server
   projections. On a database every earlier migration ran on, as the standing one has, the schema migration takes the
   database as it is: it drops `nodes.settings_backfilled`, the one column nothing reads, deletes the 40 earlier records
   from `migrations`, and records itself. Rows stay as they are. No manual step is needed: `update` backs the database up
   first and restores it when the new Gateway does not come up healthy. A database that ran only some earlier
   migrations is refused with `the database ran N of the 40 earlier migrations`. Start the Gateway once at `52fe21a` to
   finish them, then update. Tested on a read-only copy of the standing `gateway.db` (3 nodes, 32 Operations, 59
   Activities): after adoption, its schema is the same as a fresh database's, and `integrity_check` and
   `foreign_key_check` pass.
