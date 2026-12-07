# Orbit Omega

A fresh start for Orbit: a Rust Gateway and a Rust node agent that talk over NATS. Core families (node, project, instance, process, route) come first; extensions come later.

```
crates/gateway   HTTP API, MCP, SQLite (WAL), auth; runs on the gateway node's host
crates/agent     orbit-omega-agent: observer/ and executor/ in one binary
crates/proto     NATS subjects (omega.>) and shared message types
swamp/           node bootstrap over SSH; proofs later
node/            files the agent installs on a node
docs/            Mintlify docs site
dev/             sync, build and restart scripts
```

Orbit Omega runs next to the old Orbit on the same nodes. Every name it uses on a node carries `orbit-omega`, and Instances use the `.omega` domain suffix.

The stage plan lives in the Orbit Omega panel (hardimpactdev/orbit-omega-panel).

## Run it locally

Put a `nats-server` binary (any recent release) in the git-ignored `.local/` folder. Start it and the Gateway:

```sh
.local/nats-server -a 127.0.0.1 -p 4222 &
cargo build
OMEGA_TOKEN=devtoken OMEGA_DB=.local/omega.db OMEGA_LISTEN=127.0.0.1:8080 ./target/debug/orbit-omega-gateway &
```

Both binaries read `OMEGA_NATS_URL` (default `nats://127.0.0.1:4222`). The Gateway also reads `OMEGA_NODE_ADD_TIMEOUT_SECS` (default 600).

Add the node first. The Gateway ignores heartbeats from node names it does not know. Then start its agent:

```sh
A='Authorization: Bearer devtoken'; J='Content-Type: application/json'; B=localhost:8080/api/v1
curl -H "$A" -H "$J" -d '{"name":"local","host":"127.0.0.1","roles":["app-dev"]}' $B/nodes
OMEGA_NODE=local ./target/debug/orbit-omega-agent &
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

Roles are gateway, app-dev, app-prod, database and websocket. In slice 1, the agent only acknowledges `role.add` and `role.remove`. `node.remove` sends the agent `node.remove`; under systemd the agent then stops and disables `orbit-omega-agent.service`, and outside systemd it keeps running.

To add an agent action, write one function in `crates/agent/src/executor/` and add one arm to `executor::dispatch`. Role installs go in `crates/agent/src/executor/role.rs`.
