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
  current -> ed9bcf9
  ed9bcf9/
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

Current version: `ed9bcf9` (origin/main `ed9bcf922c4dde23b519939d4bce0496078610ab`), built 2026-12-07.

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
