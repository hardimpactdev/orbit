# Gateway Release stopped-old refusal proof

`run-pair` runs the same Swamp assertions for two fresh fixtures. The stock leg archives PHP, Swamp and the release dispatcher at `f9f06d2cb1917ed750371897a5805e0af5b797fe`. The candidate leg archives the current commit and enables the `gateway.release` receipt plan for the fixture's old SHA. Each fixture starts a private Gateway with a new SQLite database and an authorized peer. The stock leg starts a separate Swamp service and enrolled release worker. The candidate runs the Rust worker and signed executor with Host, Incus and Git enabled.

The qualifier and paired runner share the two-release provisioning. The live Incus candidate runs a distro sentinel with a revision marker and the old candidate stays stopped. The serving PHP process uses the same inventory bytes in the private nested Gateway network namespace. A second mount namespace holds the dispatcher, mirror, journal and executor's CA path. The executor checks the private Gateway HTTPS endpoint from that namespace. The old commit contains the compatible controller and an activation workflow marked protocol 3.

From a checkout containing the paired runner, with the nested fleet provisioned:

```bash
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
df -P . "$CARGO_TARGET_DIR" /srv/inner-pool
(cd apps/agent && cargo build --locked -p orbit-executor --bin orbit-executor)
(cd spikes/laravel-rust-queue && cargo build --locked --bin orbit-gateway-laravel-rust-queue)
spikes/laravel-rust-queue/swamp/gateway/release/run-pair "$nats_archive"
```

Set `nats_archive` to the absolute path of the original NATS Server 2.15.2 Linux amd64 release archive. The runner checks its hash. It uses the installed nested Swamp and Caddy, the Club API key, the pulled extensions and matching PHP vendor trees from `nested-gateway`. The `inner` Incus pool must contain `nested-app-dev` and the `orbit-releases` project name must be vacant. The runner holds `/run/lock/mig-instance-fleet-proof.lock` across both legs and checks both filesystems against the 75% limit.

Each leg checks the exact stock dispatcher refusal before admission. It submits one rollback through the ordinary PHP HTTP endpoint, checks the linked release record and polls the admitted Operation. It verifies the terminal `Build the release` failure and release record's prepare code, then checks the inventory, running unit, old container, journal and database. The native leg checks Swamp history and the Rust leg checks the completed signed reads. Swamp runs unconditional cleanup and the outer runner verifies teardown independently before printing each sanitized summary.

To rerun only the host guard qualification, use `spikes/laravel-rust-queue/swamp/gateway/release/check-stopped-old` while the nested fleet proof lock is free.
