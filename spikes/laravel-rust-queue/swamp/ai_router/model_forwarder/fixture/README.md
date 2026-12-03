# Model forwarder Gateway parity

Run after building the pinned candidate worker and executor with two Cargo jobs.

```bash
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
spikes/laravel-rust-queue/swamp/ai_router/model_forwarder/fixture/stage \
  STOCK_COMMIT CANDIDATE_COMMIT "$CARGO_TARGET_DIR/debug/orbit-agent" \
  "$CARGO_TARGET_DIR/debug/orbit-gateway-laravel-rust-queue" "$CARGO_TARGET_DIR/wave1-assets"
```

Append `stock` or `rust` to diagnose one owner. The default runs both owners through the persistent Swamp workflow.

The proof starts with the task guard applied, then creates the first forwarder using the ordinary Gateway console command. A third Node runs a separate systemd manager, SSH daemon, executor and private bridge in the disposable fixture. The guard witness stays outside the task source range.

The verifier checks the terminal Operation and owner, guard fence release, credential redaction, service configuration and dependencies, bridge HTTP status, nftables counter increments, guard SSH reachability and probe cleanup. The final workflow job tears down both fixture legs even if an observation fails.

Both legs remove the guard through its stock Gateway workflow while the forwarder is still active. The verifier then withdraws the forwarder through the ordinary console and checks that the guard stays off, the forwarder listener closes, and the units, files, account and firewall state are removed.
