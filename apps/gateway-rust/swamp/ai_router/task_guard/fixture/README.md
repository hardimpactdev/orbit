# Task guard Gateway parity

Run from the migration instance after building the pinned candidate agent and worker with two Cargo jobs. The optional final argument `stock` or `rust` selects one owner for fixture diagnosis. Omit it for a paired proof.

```bash
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
spikes/laravel-rust-queue/swamp/ai_router/task_guard/fixture/stage \
  STOCK_COMMIT CANDIDATE_COMMIT "$CARGO_TARGET_DIR/debug/orbit-agent" \
  "$CARGO_TARGET_DIR/debug/orbit-gateway-laravel-rust-queue" "$CARGO_TARGET_DIR/wave1-assets"
```

Each leg uses a new private Gateway database, isolated router network and mount namespaces, and a separate Swamp witness network namespace connected to the router by a veth. The witness represents both the Gateway and the Swamp Node and uses two test source addresses, one inside the task VM range and one outside. The router runs a private systemd manager, SSH server and UFW. The stock leg submits the real stock Swamp workflow. The candidate uses the actual worker and two executor processes with distinct Node identities and isolated journals.

The outer persistent workflow submits apply and remove through the ordinary Gateway HTTP route, verifies terminal state and replay, compares results, and tests credential redaction and lock release. Independent host checks verify the firewall order, a source in the task range, an external source, a local authenticated request, protected file metadata, and removal. Every leg has a cleanup job, and staging independently checks that both cgroups, the private namespaces and scratch directories are gone.
