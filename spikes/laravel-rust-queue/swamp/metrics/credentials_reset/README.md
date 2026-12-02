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

## Paired operation workflow

Run from the same Orbit instance as `nested-gateway`. Fetch the pinned Linux AMD64 Grafana image and the Docker and NATS archives into an asset directory on the outer instance.

```bash
assets=/home/agent/cargo-target/wave1-assets
swamp/metrics/credentials_reset/nested/fetch-assets "$assets"
swamp/metrics/credentials_reset/nested/stage <stock-commit> <candidate-commit> \
  /home/agent/cargo-target/debug/orbit-gateway-laravel-rust-queue "$assets"
```

The runner invokes `paired.yaml` on `nested-gateway`. Each leg starts real Grafana 12.1.1 in a private Docker namespace and uses a separate Gateway checkout and SQLite database. The stock leg submits the original workflow to a private Swamp serve and worker. The candidate uses the private engine worker socket and a fixture-local NATS server. The candidate worker must advertise `metrics.credentials_reset` for the same database. Pass `stock-only` as the final argument to qualify just the PHP leg. The workflow verifies old and new logins independently and checks cleanup.
