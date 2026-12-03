# Router Unset record-only parity

Build the writer from the candidate revision and run the paired proof from an Orbit Instance with a nested Gateway.

```bash
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2 ORBIT_CHECK_PROCESSES=1
cargo build --locked --manifest-path ../../../src/families/node_tool/Cargo.toml
./pair "$CARGO_TARGET_DIR/debug/orbit-node-tool-writer"
```

Both legs default to the current commit. Set `STOCK_REF` and `CANDIDATE_REF` to use other commits with the nested Gateway's installed Composer lock. Both legs stage fresh application copies, databases, WireGuard peers and private Swamp repositories. The Rust leg starts the writer and configures `ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET` for the ordinary Gateway.

The workflow sends the keyed DELETE and replay across disposable WireGuard. Independent reads check the Operation input and response, exact assignment deletion, neighboring assignments, Activity, ordered notices, and private network configuration. The Rust leg verifies that the flock and SQLite reservation survive the sender's close and roll back on disconnect. It also interrupts request-time notice delivery after the response. A fresh Gateway consumer drains the committed notices on an idle tick with the writer offline and the socket setting absent.

The cleanup job verifies the namespace exits and removes the private application copy. The outer runner removes the Swamp repository and staging files. Successful runs print only allowlisted evidence.
