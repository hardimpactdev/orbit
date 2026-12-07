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
