# Standing Omega Gateway (Beast)

Status on 2026-12-07 14:25 UTC: **running** `758fe8b`, with NATS authentication and sealed orders. The standing Omega Gateway
and its NATS server run on Beast's host (Node 9) as two Processes of the running Orbit, as user `nckrtl`, without sudo. Sabre
and Shark are enrolled with their own NATS credentials and run Omega dev Instances. Slice 5 moves the Gateway to the gateway node.

## Reach it

| What | Address | Auth |
| --- | --- | --- |
| Gateway HTTP API | `http://10.44.0.7:8452` (`/health`, `/api/v1/...`) | `Authorization: Bearer <token>` on `/api/v1` |
| NATS | `nats://10.44.0.7:4252` | the Gateway's nkey, or a node's nkey through the auth callout; anonymous clients are refused |

Both listen only on Beast's WireGuard address. Gateway settings: `ORBIT_SUBJECT_PREFIX=omega`, `ORBIT_DOMAIN_SUFFIX=omega`.
An Omega agent joins with `ORBIT_NATS_URL=nats://10.44.0.7:4252`, `ORBIT_SUBJECT_PREFIX=omega` and
`ORBIT_NATS_CREDENTIALS` set to the nkey node add issued it (README "Running next to the
current Orbit"). The bearer token stays until WireGuard identity lands.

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
  nats.conf           # listen 10.44.0.7:4252, JetStream in data/nats, `include nats-auth.conf`
  nats-auth.conf      # `orbit-gateway nats-config` output: accounts and auth callout, public keys only
  gateway.env         # ORBIT_LISTEN, ORBIT_NATS_URL, ORBIT_SUBJECT_PREFIX, ORBIT_DOMAIN_SUFFIX, ORBIT_DB, ORBIT_TOKEN, APP_KEY,
                      # ORBIT_NATS_SEED
  gateway.token       # the bearer token (hex, 32 random bytes); source of ORBIT_TOKEN
  app.key             # APP_KEY (base64:, 32 random bytes) for the laravel-rust encrypted columns
  nats.seed           # ORBIT_NATS_SEED (base64:, 32 random bytes): the Gateway's NATS user and the auth callout's issuer
runtime/
  current -> 758fe8b
  758fe8b/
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

Read the token on Beast with `cat ~/omega-standing/etc/gateway.token`; never print it into logs or chat. Keep `app.key` and
`nats.seed` with every backup: encrypted columns cannot be read without `app.key`, and without `nats.seed` every node needs new
credentials. Never rotate `app.key` without re-encrypting.

Current version: `758fe8b` (origin/main `758fe8b`), built and started 2026-12-07 14:14 UTC by the move below. `0d83c11`,
`10230fb` and `ed9bcf9` stay in `runtime/`, but none of them speaks to the new agents (see "To roll back" below).

## Update

On Beast, after the new commit passed on a dev copy:

```
V=$(~/omega-standing/bin/stage)        # or: stage <branch>
~/omega-standing/bin/update "$V"
```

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
      Migration `2026_12_08_000000_backfill_node_role_settings` (and startup backfill for any unbackfilled node) populates Sabre
      and Shark's `nodes.settings` from their stored `node.add` inputs (`{"caddy_http_port":8480,"caddy_https_port":8443}`),
      keeping firewall protection on `8480`/`8443` and delivering `8480`/`8443` on `node:converge`.
   2. **Stage and restart the new `orbit-agent` on Sabre and Shark.** On first startup with `role-settings.json` absent, the
      agent seeds `/var/lib/orbit-omega/agent/role-settings.json` once from the `ORBIT_*` variables in
      `/etc/orbit-omega/agent.env` (omitting values equal to Orbit defaults), preserving `8480`/`8443` immediately across the
      restart.
   3. **Converge Sabre and Shark** (`POST /api/v1/nodes/sabre/converge`, `POST /api/v1/nodes/shark/converge`), then confirm
      `GET /api/v1/nodes/sabre` and `GET /api/v1/nodes/shark` show `"settings":{"caddy_http_port":8480,"caddy_https_port":8443}`
      and `"health":"healthy"`.
   4. **Enroll Beast** following `dev/beast-node.md`.
6. **Optional order inputs and agent `features`.** Agents built from `0e40689` up to this change refuse any order
   parameter they do not know (`deny_unknown_fields`), and the Gateway has since added optional parameters to actions they
   already run. A current agent names the ones it takes in its heartbeat (`features`, `orbit_proto::feature`); an agent
   that names none (every standing agent before this change) gets orders without them. Upgrade in this order:
   1. **Upgrade the standing Gateway first.** Right after its start it has no heartbeat yet and treats every agent as old
      until the next heartbeat (5 seconds).
   2. **Update each agent** with `node:converge` (the canary rollout: one node first, the rest after it). The converge
      that carries the agent update sends the old agent only the parameters it knows, so it runs.
   3. **Converge `app-dev` nodes once more with `{"roles": ["app-dev"], "full": true}`** so the now-current agent gets
      `instances` and pins each running container's address.

   While a node still runs an old agent (also indefinitely, when its canary update fails), this degrades on that node:
   - Wake (visits, `instance:wake`, and every wake before setup, deploy, clone, rename or transfer) sends one
     `instance.wake` without `hold_marker` and `address`. The stale Process units render after the wake, so a visit can
     reach a unit rendered for an old domain until its render ends, and a failed render leaves an Instance recorded
     asleep but serving. A booted container is not held to its recorded address.
   - Sleep sends no `route` and no `address`: the node always checks the wake handler (an Instance without a Route fails
     its sleep with `instance.sleep_route_unready`), and reserves no address.
   - `node:converge` sends no `database_servers` and no `instances`: the node does not narrow its watched database
     servers to the `active` ones, and pins no container address.
   - A preset Process unit renders without `UnsetEnvironment=VITE_DEV_SERVER_CERT VITE_DEV_SERVER_KEY`; a docker
     `process:update` rollback checks the restored container without its earlier health check; a Tool write does not
     restart or check Processes in production releases.
   - Refused with `node.agent_outdated` (nothing is sent): a production Instance's `instance:logs`, an `instance:transfer`
     of a web Project to that node, and an environment write that must remove a line (a Route rollback that withdraws
     an `APP_URL` the Instance never stored).

   Field by field, with the old agent's behavior without it:

   | Action | Field | Sent when | Without the feature |
   | --- | --- | --- | --- |
   | `instance.wake` | `hold_marker` | always (current agent) | one wake, render after |
   | `instance.wake` | `address` | recorded | left out |
   | `instance.sleep` | `route` | `false` only | left out: wake handler checked |
   | `instance.sleep` | `address` | recorded | left out |
   | `node.converge` | `database_servers` | servers or a `database` role | left out |
   | `node.converge` | `instances` | `app-dev` converges | left out |
   | `instance.sync_environment` | `remove` | non-empty | `node.agent_outdated` |
   | `instance.transfer_import` | `web` | the Project serves web | `node.agent_outdated` at admission |
   | `instance.logs`, `log.streams_apply` | `flavor` | `production` only | `node.agent_outdated` |
   | `tool.install`/`update`/`converge` | `processes[].flavor` | `production` only | that Process left out |
   | `process.create`, `process.install_instance_definitions`, `instance.create`/`deploy` | `unset_environment` | preset units | left out |
   | `process.update` (docker) | `previous_health_check` | the previous spec had one | left out |
