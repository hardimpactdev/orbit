# Public-entry proof for fleet.peer_dns

Run the stock PHP split-policy baseline from the outer development Instance.

```bash
spikes/laravel-rust-queue/swamp/instance/unregister/run-stock peer_dns
```

Run the same private peer through the Rust receipt worker with the Gateway, executor, and pinned NATS binaries built or staged for this revision.

```bash
MIG_UNREGISTER_RUST=/path/to/orbit-gateway-laravel-rust-queue \
MIG_UNREGISTER_EXECUTOR=/path/to/orbit-executor \
MIG_UNREGISTER_NATS=/path/to/nats-server \
spikes/laravel-rust-queue/swamp/instance/unregister/run-stock peer_dns-rust
```

The Rust leg requires the signed hook, marker, and link writes and both signed resolver reads to settle on their first send. It checks the public Operation response, terminal fence release, and the same independent effects and replay as stock.

The runner uses `nested-gateway` as `orbit` and stages the Gateway source and stock workflows from `HEAD` by default. It installs the pinned `@swamp/ssh` and `@swamp/cfgmgmt` extensions in a private Swamp repo. Each run owns a SQLite database, Swamp identity, and a Linux checkout or peer in private namespaces and an overlay root. The runner holds `/run/lock/mig-instance-fleet-proof.lock` through teardown and checks that disk use is below 75% before staging.

The peer starts without a WireGuard DNS hook and with a stale live resolver policy. The stock workflow inserts the hook, writes the marker, and converges the live policy. Independent checks compare the complete hook and marker, check the marker’s ownership and mode, and resolve uncached private and public names over the WireGuard and uplink interfaces respectively. A different-key write while the first Operation is queued must return HTTP 409 with `vpn.peer_dns_busy`. A same-key replay must return the original Operation while the native run count and observed files hold steady.

The final Swamp job verifies that the scope, namespaces, private database, and guest are gone. The outer runner removes the disposable repo and emits sanitized JSON with the proof and native run IDs, step timings, and cleanup result. The same runner accepts `register` and `unregister` for the two checkout cases.
