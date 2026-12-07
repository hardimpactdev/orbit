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
node records with app-dev `active`; they show offline. Start the agents again only once NATS auth is live (see "When NATS auth
lands" below).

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

### When NATS auth lands

1. The agent reads a credentials file (for example `ORBIT_NATS_CREDENTIALS=/etc/<p>/nats.creds`) and connects with it. Its
   subscriptions and publishes must fit its permissions: `omega.<node>` orders in, its own receipts, acks and heartbeats out.
2. node-bootstrap gets an input naming the credentials file on the machine that runs Swamp, a `@swamp/cfgmgmt/copy_file` step
   that installs it as `/etc/<p>/nats.creds` (root, 0600; Swamp records only its path and SHA-256), the
   `ORBIT_NATS_CREDENTIALS` line in agent.env, and the file in the restart condition.
3. The order: the Gateway issues the node's credentials at node add, and node add waits up to `ORBIT_NODE_ADD_TIMEOUT_SECS`
   (600) for the first heartbeat, so the operator must get the file in that window (or the issue moves before the wait).
   Sabre and Shark already have Gateway records without credentials: remove and add them again, or give an existing node
   its credentials.
4. Stage the new main, run `~/omega-standing/bin/update`, copy the new agent to both nodes (the "To roll a new agent out" steps above, without
   the restart), run node-bootstrap with the credentials file, then call role add app-dev again on both so `current` gets a
   PHP version carrying the new agent. Check `GET /api/v1/nodes` (online, app-dev active) and repeat the Instance proof.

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
4. **NATS authentication (decided, not landed yet).** When it lands, `nats.conf` refuses anonymous connections: the
   Gateway connects with its own credentials (kept next to its token and `APP_KEY`), and each node gets its own
   credentials at `node:add`, delivered into a root-only file that `agent.env` names. Process 2972 then needs the new
   `nats.conf` and a restart, and Sabre and Shark join only once their credentials are in place; until then they cannot
   connect at all.
