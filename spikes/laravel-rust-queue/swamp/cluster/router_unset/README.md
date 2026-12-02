# Router Unset record-only parity

Run the PHP baseline with `./run` on `mig-node-tool`. Build the family-local writer and pass it to `./pair` for the PHP and Rust comparison.

```bash
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target
cargo build --locked --manifest-path ../../../src/families/node_tool/Cargo.toml
./pair "$CARGO_TARGET_DIR/debug/orbit-node-tool-writer"
```

The stock leg stages Gateway PHP from `origin/main`. The Rust leg stages the merged migration Gateway at `80cf3908b7` and applies the two-phase PHP handoff to that private copy. Both legs check the Composer lock against the nested Gateway's installed dependencies. Each leg runs `proof.yaml` in a fresh private Swamp repository on `nested-gateway` as `orbit`, using the managed Swamp API key file.

The caller sends the ordinary keyed DELETE and replay across disposable WireGuard with no default route. The workflow compares the complete Operation input and response after normalizing fixture SSH pins and timestamps. Independent SQLite reads verify the exact role deletion, preserved neighboring assignment, two Activity rows, ordered notice delivery, an empty outbox after the request and zero executor receipts. The Rust leg also verifies that the transferred flock and SQLite reservation survive the sender's close, then roll back on disconnect.

The proof stages the PHP lock handoff and request-time outbox relay. Production Gateway selection and idle relay are separate integration gaps. The live host observation covers the private network configuration.

The cleanup job verifies the namespace exits and removes the private application copy. The outer runner removes the Swamp repository and all staged material. Successful runs print only allowlisted evidence.
