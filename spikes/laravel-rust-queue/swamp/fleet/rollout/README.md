# Two-Node observer rollout proof

The runner uses the ordinary PHP `POST /api/v1/fleet/rollout` twice, with a fresh private fleet for each owner. Stock PHP and Swamp run from `47078b4aa4`. The candidate runs PHP from the integrated commit and uses the Rust worker for the two enrolled Nodes. The first Node starts on a preceding observer executable. The second runs the desired executable and has no recorded delivery, which makes it eligible for a visit.

The workflow checks the public rows in fleet order, matching disk and live digests, one service start beyond baseline on the changed Node, and zero on the unchanged Node. It checks that both executors keep their original invocations and that the CLI binary, profiles, and converge effects are absent. For Rust it also checks the signed-order receipt records and the boundary between the two Nodes. The test executables are small ELF observers with distinct digests. The desired artifact is padded to 2 MiB to exercise HTTPS artifact delivery outside the NATS content stream.

## Run in the main workspace

The proof requires the nested `nested-gateway` with Caddy, Swamp, its existing Club API key and extension caches, matching Composer vendor trees for the stock and candidate locks, the `inner` Incus pool, and the distribution files in `nested-app-dev`. The outer host needs passwordless sudo, `cc`, `objcopy`, and the NATS Server 2.15.2 Linux amd64 release archive. The runner checks the archive digest. All service identities, Node names, SSH keys, database files and TLS material belong to the run. The two Nodes connect to the Gateway over a private bridge without a default route.

```bash
cd /srv/workspace
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
df -P . "$CARGO_TARGET_DIR" /srv/inner-pool
(cd apps/gateway && vendor/bin/pest --compact tests/Feature/Domain/Fleet/FleetRolloutPlanTest.php)
(cd apps/agent && cargo build --locked -p orbit-agent)
(cd spikes/laravel-rust-queue && cargo build --locked)
spikes/laravel-rust-queue/swamp/fleet/rollout/nested/stage "$nats_archive"
```

Set `nats_archive` to the absolute path of the original release archive before running the last command. The runner holds `/run/lock/mig-instance-fleet-proof.lock` across both runs and verifies the absence of the transient unit, private files, namespace, Nodes, volumes and bridge before releasing it. Both work disks and the nested Gateway filesystem must stay below 75%. The runner prints sanitized observations and run IDs after proof and teardown.

Before enabling the Rust deployment selector, drain active native rollout, CLI converge and Node converge operations from the pre-lease Gateway. Apply the migration and enable `fleet.rollout` in `ORBIT_RUST_RECEIPT_PLANS`. List the two independently enrolled executor Node IDs in `ORBIT_RUST_OBSERVER_ROLLOUT_NODES` after confirming each executor stays up during an observer restart. The worker must share the PHP Gateway's SQLite store and signing identity. Stock PHP owns automatic release visits and other manual target sets.
