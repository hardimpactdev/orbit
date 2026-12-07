# Standing Omega Gateway (Beast)

Status on 2026-12-07: **running**. The standing Omega Gateway and its NATS server run on Beast's host (Node 9) as two
Processes of the running Orbit, as user `nckrtl`, without sudo. Slice 5 moves them to the gateway node.

## Reach it

| What | Address | Auth |
| --- | --- | --- |
| Gateway HTTP API | `http://10.44.0.7:8452` (`/health`, `/api/v1/...`) | `Authorization: Bearer <token>` on `/api/v1` |
| NATS | `nats://10.44.0.7:4252` | none (WireGuard only) |

Both listen only on Beast's WireGuard address. Gateway settings: `ORBIT_SUBJECT_PREFIX=omega`, `ORBIT_DOMAIN_SUFFIX=omega`.
An Omega agent joins with `ORBIT_NATS_URL=nats://10.44.0.7:4252` and `ORBIT_SUBJECT_PREFIX=omega` (README "Running next to the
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
  nats.conf           # listen 10.44.0.7:4252, JetStream in data/nats
  gateway.env         # ORBIT_LISTEN, ORBIT_NATS_URL, ORBIT_SUBJECT_PREFIX, ORBIT_DOMAIN_SUFFIX, ORBIT_DB, ORBIT_TOKEN, APP_KEY
  gateway.token       # the bearer token (hex, 32 random bytes); source of ORBIT_TOKEN
  app.key             # APP_KEY (base64:, 32 random bytes) for the laravel-rust encrypted columns
runtime/
  current -> 0d83c11
  0d83c11/
    VERSION           # commit, build time, NATS version
    bin/orbit-gateway
    bin/orbit-agent
    bin/nats-server   # v2.15.2, Orbit's version, checked against the release SHA256SUMS
data/                 # mode 0700
  gateway.db          # SQLite, WAL (header bytes 18-19 are 2; -wal and -shm present)
  nats/               # JetStream store
backups/              # one folder per update: gateway.db (+ -wal/-shm) and app.key
src/
  orbit-omega/        # clone of hardimpactdev/orbit-omega, detached at the staged commit
  target/             # cargo target folder
  nats/               # nats-server download and SHA256SUMS
```

Read the token on Beast with `cat ~/omega-standing/etc/gateway.token`; never print it into logs or chat. The Gateway does not
read `APP_KEY` yet; it is in the env file so the laravel-rust move (`dev/laravel-rust-move.md`) finds it. Keep `app.key` with every
backup: encrypted columns cannot be read without it. Never rotate it without re-encrypting.

Current version: `0d83c11` (origin/main `0d83c11`), built and swapped in 2026-12-07 12:08 UTC. `ed9bcf9` and `10230fb` stay in
`runtime/` for rollback.

## Update

On Beast, after the new commit passed on a dev copy:

```
V=$(~/omega-standing/bin/stage)        # or: stage <branch>
~/omega-standing/bin/update "$V"
```

`update <version>`:

1. Stops Process 2973 through `orbit process:stop` and checks that `/health` no longer answers.
2. Backs up `data/gateway.db`, `-wal` and `-shm` with `etc/app.key` to `backups/<UTC time>-<old>-to-<new>/` and runs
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

## Sabre and Shark (2026-12-07 12:26 UTC): prepared, agents stopped

Sabre (`10.44.0.10`) and Shark (`10.44.0.11`) were enrolled at 12:06 to 12:12 UTC, got app-dev and passed the Instance proof
below. Their agents were then stopped and disabled (`systemctl disable --now orbit-omega-agent.service`), because Omega's NATS
must require per-node credentials before they join (Recall `orbit-omega-nats-auth`, move step 4). The Gateway still has both
node records with app-dev `active`; they show offline. Start the agents again only once NATS auth is live (see "Move to NATS
authentication and sealed orders" below).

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
- Proof: a default Instance and a copy were created and destroyed on each node (Projects `enroll-proof-*`, since removed).

To roll a new agent out: `~/omega-standing/bin/stage`, then copy `runtime/<sha>/bin/orbit-agent` to
`/opt/orbit-omega-runtime/<sha>/bin/` on each node, flip `current` to it, restart `orbit-omega-agent.service`, and at once
call role add app-dev again: it builds a new app-dev version carrying the new agent and flips `current` back to a folder
with PHP. Until it does, Instances see no PHP in the runtime folder. Open: let the agent update path build the full version
itself, so there is no such gap.

### Move to NATS authentication and sealed orders

Not done yet: the standing Gateway still runs `0d83c11` with an open NATS. These steps move it to the version with NATS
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
   Add `etc/nats.seed` to the files `bin/update` copies into each backup, next to `app.key`: without it a restored database
   still works, but every node needs new credentials.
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
   Instance proof below. `orbit process:logs 2973` shows `seal key recorded` once per node.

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
