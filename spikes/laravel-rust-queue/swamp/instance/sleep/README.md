# Stock PHP Sleep · signed routed guest

Run the proof from the outer development Instance.

```bash
spikes/laravel-rust-queue/swamp/instance/sleep/run-stock sleep
```

The runner validates and executes the committed workflow in a fresh authenticated Swamp repo on nested-gateway. It holds the fleet lock through teardown and checks disk usage on the outer Instance, nested-gateway, and nested-app-dev before staging. The output is sanitized JSON with the Swamp run ID, assertion statuses, Operation ID, elapsed time, and teardown checks.

The driver stages the stock PHP Gateway at `f9f06d2cb1` with a private SQLite database, signing key, Reverb tenant, worker, Caddy config, and network and mount namespaces. A fixture-only SSH identity connects Swamp to the driver on nested-app-dev. The driver uses an owned Ubuntu guest with an isolated link and the Node's installed executor. The observer checks the signed order and journal receipt, the public Operation and runtime, and the same guest init before and after the freeze. It checks the marker and loaded Caddy matcher without visiting the Route. [Workflow](proof.yaml)

The cleanup job stops the fixture processes, deletes the tagged guest, and removes the private database and runtime files. The outer runner repeats cleanup on exit and verifies that the SSH listener and both staging trees are gone.

The earlier paired stock and Rust proof used a different PHP revision and executor. [Archived workflow](../../instance-sleep/proof.yaml) · [Archived evidence](../../instance-sleep/evidence.json)

The stock PHP run passed all workflow assertions and teardown checks. [Native evidence](evidence/php-signed-routed.json)

Pass `php` or `rust` as the second argument to run matched public admissions. Set `MIG_POWER_GATEWAY_REVISION` and `MIG_POWER_EXECUTOR` to the same committed source and executor binary on both legs. The Rust leg also requires `MIG_POWER_RUST` and `MIG_POWER_NATS`, pointing to the locked Gateway build and pinned NATS server. The Rust leg uses the real executor NATS connection, PHP subscriber and Rust worker. The observer correlates the order nonce with the JetStream receipt header and journal record.

Both legs passed through the public endpoint using the same Gateway revision and executor binary. They froze the guest under the same init, kept the marker and published matcher, released the hold and left no resources behind. [PHP proof](evidence/php-public-pair.json) · [Rust proof](evidence/rust-public-pair.json)
