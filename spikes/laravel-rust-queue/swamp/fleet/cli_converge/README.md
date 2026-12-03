# Paired Fleet CLI convergence proof

The runner makes one ordinary PHP `POST /api/v1/fleet/cli/converge` for each owner on a fresh two-Node fleet. Stock PHP and Swamp use `dc08612b6e`. The candidate uses the integrated commit and registers both eligible Linux CI Nodes with the Rust worker. The request names the Nodes in reverse order. PHP admits the already-current Node first and the stale Node second.

The two disposable Incus Nodes have signed executors, active app-dev and CI runner roles, SSH host pins, and a private bridge without a default route. A private HTTPS release fixture serves the pinned 2 MiB ELF CLI with a published version shape and SHA-256. The CLI test executables implement the fixed version and help probes and refuse root execution. Each leg verifies the same ordered public result, installed digest and mode, relative link and active version, root profile bytes and modes, and unchanged observer and executor invocations. The candidate also verifies the persisted step receipts and serial dispatch boundary.

## Run in the main workspace

The runner requires the nested `nested-gateway` with Caddy, Swamp, Club API key and extension caches, matching Composer vendor trees for the stock and candidate locks, the `inner` Incus pool, and distribution files from `nested-app-dev`. The outer host needs passwordless sudo, `cc`, `objcopy`, and the NATS Server 2.15.2 Linux amd64 release archive. The runner checks the archive digest and gives each run its own SSH keys, TLS material, database, network namespace, and service identities.

```bash
cd /srv/workspace
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
df -P . "$CARGO_TARGET_DIR" /srv/inner-pool
(cd apps/gateway && vendor/bin/pest --compact tests/Feature/Domain/Fleet/FleetRolloutPlanTest.php)
(cd apps/agent && cargo build --locked -p orbit-agent)
(cd spikes/laravel-rust-queue && cargo build --locked)
spikes/laravel-rust-queue/swamp/fleet/cli_converge/nested/stage "$nats_archive"
bin/task-check
```

Set `nats_archive` to the absolute path of the original release archive. The runner takes `/run/lock/mig-instance-fleet-proof.lock` across both legs, checks disk use stays below 75%, and verifies removal of the transient unit, private files, namespace, Nodes, volumes, and bridge. Swamp runs the cleanup job after either proof outcome. The outer trap covers setup failure and interrupted Swamp runs.

The runner prints sanitized operation and proof IDs after the workflow and verifies fixture teardown. Record successful paired results in the Fleet ledger only after both legs and cleanup pass.
