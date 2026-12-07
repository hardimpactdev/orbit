# Orbit

A fresh start for Orbit: a Rust Gateway and a Rust node agent that talk over NATS. Core families (node, project, instance, process, route) come first; extensions come later.

```
crates/gateway   HTTP API, MCP, SQLite (WAL), auth; runs on the gateway node's host
crates/agent     orbit-agent: observer/ and executor/ in one binary
crates/proto     NATS subjects (<prefix>.agent.<node>.*) and shared message types
crates/host      host primitives the agent's actions call (package.ensure)
swamp/           node bootstrap over SSH; proofs later
node/            files the agent installs on a node
docs/            Mintlify docs site
dev/             sync, build and restart scripts
```

The stage plan lives in the Orbit Omega panel (hardimpactdev/orbit-omega-panel).

## Run it locally

Put a `nats-server` binary (any recent release) in the git-ignored `.local/` folder. Start it and the Gateway:

```sh
.local/nats-server -a 127.0.0.1 -p 4222 &
cargo build
ORBIT_TOKEN=devtoken ORBIT_DB=.local/orbit.db ORBIT_LISTEN=127.0.0.1:8080 ./target/debug/orbit-gateway &
```

Configuration comes from environment variables:

| Variable | Read by | Default |
| --- | --- | --- |
| `ORBIT_NATS_URL` | Gateway, agent | `nats://127.0.0.1:4222` |
| `ORBIT_SUBJECT_PREFIX` | Gateway, agent (must match) | `orbit` |
| `ORBIT_TOKEN` | Gateway | required |
| `ORBIT_DB` | Gateway | `orbit.db` |
| `ORBIT_LISTEN` | Gateway | `127.0.0.1:8080` |
| `ORBIT_NODE_ADD_TIMEOUT_SECS` | Gateway | `600` |
| `ORBIT_NODE` | agent | required |
| `ORBIT_AGENT_UNIT` | agent | `orbit-agent.service` |

Agents publish heartbeats on `<prefix>.agent.<node>.heartbeat` and answer actions on `<prefix>.agent.<node>.action`.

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

Roles are gateway, app-dev, app-prod, database and websocket. In slice 1, the agent only acknowledges `role.add` and `role.remove`. `node.remove` sends the agent `node.remove`; under systemd the agent then stops and disables its unit (`ORBIT_AGENT_UNIT`), and outside systemd it keeps running.

Tools are optional host packages (`apt`) and binary releases such as the Conn Server (`release`); the agent actions are `tool.install`, `tool.update`, `tool.remove`, `tool.converge`, `tool.apt_repository_add`, `tool.apt_repository_remove`, `tool.scan` and `tool.manager_list` (see `docs/concepts/tools.mdx`). Host primitives the actions call live in `crates/host`.

To add an agent action, write one function in `crates/agent/src/executor/` and add one arm to `executor::dispatch`. Role installs go in `crates/agent/src/executor/role.rs`.

## Gateway database

The Gateway keeps its state in the SQLite file `ORBIT_DB`, in WAL mode, through laravel-rust. Its schema lives in
`crates/gateway/database/migrations`; the Gateway runs the migrations the file has not seen each time it starts and
records them in the `migrations` table.

Migrations only add: new tables, new columns, new indexes. A migration never drops or renames a table or column in place.
Then a rollback to the previous Gateway binary still runs on the current database file. The baseline migration replaced
the earlier rusqlite migrations once, before any real data existed.

## Running next to the current Orbit

On nodes shared with the running Orbit, this Orbit uses these config values so no name clashes:

- Install prefix, user and unit names: `orbit-omega` (agent unit `orbit-omega-agent.service`, so `ORBIT_AGENT_UNIT=orbit-omega-agent.service`).
- NATS subjects: `ORBIT_SUBJECT_PREFIX=omega` on the Gateway and every agent.
- Instance domain suffix: `.omega`.
- nftables table: the agent derives it from the install prefix, so `orbit-omega` gives `inet orbit_omega_firewall`. It never touches the running Orbit's tables.

When this Orbit replaces the current one, only these values change.
