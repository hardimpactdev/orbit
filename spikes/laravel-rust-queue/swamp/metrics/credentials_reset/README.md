# Grafana credential-reset transport proof

The transport workflow runs the compiled `metrics_credentials_reset` integration test on `nested-gateway` as `orbit`. The test starts its own loopback HTTP listener and uses disposable credentials. It verifies the bound source address, old-password guard, confirmation after a lost PUT response, and redirect handling.

From the spike directory, compile the transport test and read its executable path from the `compiler-artifact` record.

```bash
CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2 \
  cargo test --locked --offline --test metrics_credentials_reset \
  --no-run --message-format=json -- --test-threads=2
```

Pass that executable to `swamp/metrics/credentials_reset/stage-transport`. The launcher stages the executable in a unique fixture, validates and runs the workflow, and checks that the fixture directory is removed.

The full credential-reset comparison requires the durable Metrics role and credential fence, protected setting promotion, and the admitted Gateway WireGuard path. The ledger records those gates and the transport result.
