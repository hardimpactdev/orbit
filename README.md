# Orbit

A fresh start for Orbit: a Rust Gateway and a Rust node agent that talk over NATS. Core families (node, project, instance, process, route) come first; extensions come later.

```
crates/gateway   HTTP API, MCP, SQLite (WAL), auth; runs on the gateway node's host
crates/agent     orbit-agent: observer/ and executor/ in one binary
crates/proto     NATS subjects (<prefix>.agent.<node>.*) and shared message types
crates/incus, crates/host, crates/git, crates/docker
                 executor libraries ported from the old Orbit agent; the agent's actions call them
swamp/           node bootstrap over SSH; proofs later
node/            files the agent installs on a node
docs/            Mintlify docs site
dev/             sync, build and restart scripts
```

The stage plan lives in the Orbit Omega panel (hardimpactdev/orbit-omega-panel).

## Run it locally

Put a `nats-server` binary (any recent release) in the git-ignored `.local/` folder. Start it and the Gateway:

```sh
.local/nats-server -js -sd .local/nats -a 127.0.0.1 -p 4222 &
cargo build
APP_KEY=base64:$(head -c 32 /dev/urandom | base64) ORBIT_TOKEN=devtoken ORBIT_DB=.local/orbit.db ORBIT_LISTEN=127.0.0.1:8080 ./target/debug/orbit-gateway &
```

Configuration comes from environment variables:

| Variable | Read by | Default |
| --- | --- | --- |
| `ORBIT_NATS_URL` | Gateway, agent | `nats://127.0.0.1:4222` |
| `ORBIT_SUBJECT_PREFIX` | Gateway, agent (must match) | `orbit` |
| `ORBIT_TOKEN` | Gateway | required |
| `APP_KEY` | Gateway | required; encrypts every stored secret (see "Gateway database") |
| `APP_PREVIOUS_KEYS` | Gateway | none; old keys during a rotation, comma-separated |
| `ORBIT_DB` | Gateway | `orbit.db` |
| `ORBIT_LISTEN` | Gateway | `127.0.0.1:8080` |
| `ORBIT_NODE_ADD_TIMEOUT_SECS` | Gateway | `600` |
| `ORBIT_NODE` | agent | required |
| `ORBIT_AGENT_UNIT` | agent | `orbit-agent.service` |
| `ORBIT_AGENT_JOURNAL` | agent | `/var/lib/<ORBIT_NAME_PREFIX>/agent/journal` |

Agents publish heartbeats on `<prefix>.agent.<node>.heartbeat` and their node state on `<prefix>.agent.<node>.state` (see `dev/converge-contract.md`). Actions travel over NATS JetStream (start `nats-server` with `-js`): the Gateway publishes one order per action on `<prefix>.agent.<node>.orders` and the agent answers with a receipt on `<prefix>.agent.<node>.receipts`. The agent keeps a results journal (`ORBIT_AGENT_JOURNAL`, default `journal` in its state folder), so a resent order never runs twice.

Add the node first. The Gateway ignores heartbeats from node names it does not know. Then start its agent:

```sh
A='Authorization: Bearer devtoken'; J='Content-Type: application/json'; B=localhost:8080/api/v1
curl -H "$A" -H "$J" -d '{"name":"local","host":"127.0.0.1","roles":["app-dev"]}' $B/nodes
ORBIT_NODE=local ./target/debug/orbit-agent &
```

Calls that start work answer 202 with an Operation. Poll it with `GET $B/operations/<id>` until `poll_after_seconds` is null. `node.add` succeeds on the node's first heartbeat (every 5 s). Then:

```sh
curl -H "$A" $B/gateway/status
curl -H "$A" $B/nodes                      # ?limit=&cursor= (meta.next_cursor)
curl -H "$A" $B/nodes/local
curl -H "$A" -H "$J" -d '{"role":"database"}' $B/nodes/local/roles
curl -H "$A" $B/nodes/local/roles
curl -X DELETE -H "$A" $B/nodes/local/roles/database
curl -H "$A" $B/operations                 # ?node=&kind=&status=&limit=&cursor=
curl -X POST -H "$A" $B/nodes/local/converge                     # only what differs; {"full":true} runs all
curl -X POST -H "$A" $B/fleet/converge                           # every node at once
curl -H "$A" -H "$J" -d '{"kind":"ping"}' $B/nodes/local/actions   # debugging
curl -X DELETE -H "$A" $B/nodes/local
```

Processes are systemd units on a node, created and controlled through Operations:

```sh
curl -H "$A" -H "$J" -d '{"target_type":"node","target_id":"local","name":"ticker","runtime":"systemd","command":["/bin/sh","-c","while :; do date; sleep 1; done"]}' $B/processes
curl -H "$A" "$B/processes?target_type=node&target_id=local"
curl -X POST -H "$A" $B/processes/1/restart   # also start, stop
curl -H "$A" "$B/processes/1/logs?lines=20"
curl -X DELETE -H "$A" $B/processes/1
```

With `"target_type":"instance","target_id":<id>` the unit runs inside that Instance's container as `www-data`. `instance:create` records one Process per development Project process and starts it; `process:*` then acts on each one alone.

Roles are gateway, app-dev, app-prod, database, websocket and vpn. In slice 1, the agent only acknowledges `role.add` and `role.remove`. `node.remove` sends the agent `node.remove`; under systemd the agent then stops and disables its unit (`ORBIT_AGENT_UNIT`), and outside systemd it keeps running.

Tools are optional host packages (`apt`) and binary releases such as the Conn Server (`release`); the agent actions are `tool.install`, `tool.update`, `tool.remove`, `tool.converge`, `tool.apt_repository_add`, `tool.apt_repository_remove`, `tool.scan` and `tool.manager_list` (see `docs/concepts/tools.mdx`). Host primitives the actions call live in `crates/host`.

The Cluster Router's node work is `tls.certificate_request`, `cluster.router_prepare`, `cluster.router_publish`, `cluster.router_probe` and `cluster.router_withdraw`; the Gateway's order and the DNS handoff are in `dev/cluster-contract.md`.

To add an agent action, write one function in `crates/agent/src/executor/` and add one arm to `executor::dispatch`. Role installs go in `crates/agent/src/executor/role.rs`.

## Gateway database

The Gateway keeps its state in the SQLite file `ORBIT_DB`, in WAL mode, through laravel-rust. Its schema lives in
`crates/gateway/database/migrations`; the Gateway runs the migrations the file has not seen each time it starts and
records them in the `migrations` table.

Migrations only add: new tables, new columns, new indexes. A migration never drops or renames a table or column in place.
Then a rollback to the previous Gateway binary still runs on the current database file. The baseline migration replaced
the earlier rusqlite migrations once, before any real data existed.

### Secrets and APP_KEY

The Gateway never stores a password or other secret as plain text. Database passwords, database user passwords,
WebSocket app secrets, Instance `.env` values and Process and Project process specs (they hold environment values) are
laravel-rust `Encrypted<T>` columns: AES-256-CBC with a MAC, encrypted with `APP_KEY`, in Laravel's format. A token the
Gateway only checks is not stored at all (`ORBIT_TOKEN` lives in the environment); a stored token would be kept as a
SHA-256 hash. Operations never hold a secret: their input, result and error leave passwords and `.env` values out.

- **Where it lives.** `APP_KEY` is `base64:` followed by 32 random bytes, generated once
  (`echo "base64:$(head -c 32 /dev/urandom | base64)"`). It sits in the Gateway's environment file next to `ORBIT_TOKEN`
  (`/etc/orbit/gateway.env`, root, mode 0600), with a protected copy wherever the Gateway's other keys are kept. Never
  print it or put it in a command line.
- **Losing it loses every secret.** Without the key no stored password, app secret or `.env` value can be read again, and
  the Gateway fails on the first query that reads one. The key travels with the database: every backup, copy or move of
  the SQLite file (with its `-wal` and `-shm`) takes `APP_KEY` along, or the copy is useless.
- **Rotation.** Generate a new key. Put it in `APP_KEY` and move the old one to `APP_PREVIOUS_KEYS` (comma-separated
  when there are several), then restart the Gateway. Values the old key encrypted still read, and at start the Gateway
  encrypts each of them again with the new key (it logs how many). After that start the old key can leave
  `APP_PREVIOUS_KEYS`; keep it with the backups made before the rotation.

## Running next to the current Orbit

On nodes shared with the running Orbit, this Orbit uses these config values so no name clashes:

- Install prefix, user and unit names: `orbit-omega` (agent unit `orbit-omega-agent.service`, so `ORBIT_AGENT_UNIT=orbit-omega-agent.service`).
- NATS subjects: `ORBIT_SUBJECT_PREFIX=omega` on the Gateway and every agent.
- Instance domain suffix: `.omega`.
- nftables table: the agent derives it from the install prefix, so `orbit-omega` gives `inet orbit_omega_firewall`. It never touches the running Orbit's tables.

When this Orbit replaces the current one, only these values change.
