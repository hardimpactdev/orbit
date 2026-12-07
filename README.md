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

Start a NATS server (any recent `nats-server`; the official release binary works), then the Gateway and an agent:

```sh
nats-server -a 127.0.0.1 -p 4222 &
cargo build
OMEGA_TOKEN=devtoken OMEGA_DB=.local/omega.db OMEGA_LISTEN=127.0.0.1:8080 ./target/debug/orbit-omega-gateway &
OMEGA_NODE=local ./target/debug/orbit-omega-agent &
```

Both read `OMEGA_NATS_URL` (default `nats://127.0.0.1:4222`). The node shows up after its first heartbeat (every 5 s):

```sh
curl localhost:8080/health
curl -H 'Authorization: Bearer devtoken' localhost:8080/api/v1/nodes
curl -H 'Authorization: Bearer devtoken' -H 'Content-Type: application/json' \
  -d '{"kind":"ping"}' localhost:8080/api/v1/nodes/local/actions
curl -H 'Authorization: Bearer devtoken' localhost:8080/api/v1/operations/<id>
```

To add an agent action, write one function in `crates/agent/src/executor/` and add one arm to `executor::dispatch`.
