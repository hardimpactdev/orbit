# Held Fleet Reboot proof

Run this case on an Orbit development Instance with a nested Gateway and inner Incus storage. It uses two disposable Linux Nodes for each run. Each Node has an administrator hold. The first Node has a reboot-required marker with a fixed UTC modification time and the second has no marker.

The runner submits the ordinary PHP public `POST /api/v1/fleet/reboot` for both runs. It compares stock PHP and Swamp at `aeabf1f6fa` with the Rust worker selected by `ORBIT_RUST_HELD_FLEET_REBOOT=true`. Each public result must contain `deferred/operator_hold` and `not_due` in the admitted order. The proof checks the marker time, the running kernel, the boot and service invocation identifiers, and the absence of drain and reboot commands. It exercises only explicit passes on held ordinary Nodes with the four executor read capabilities.

## Run the paired proof

Build the executor and worker. Use a NATS 2.15.2 Linux x86-64 release archive and extract the packaged `vmlinuz-$(uname -r)` for the running release. The stock boot assessment enumerates installed kernel images. The fixture puts that image in `/boot` and boots its Incus containers through their normal systemd entry point.

```bash
export CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2 CARGO_TARGET_DIR=/home/agent/cargo-target
export PATH=/home/agent/.cargo/bin:$PATH
(cd apps/agent && cargo build --locked -p orbit-agent)
cargo build --locked --manifest-path spikes/laravel-rust-queue/Cargo.toml
spikes/laravel-rust-queue/swamp/fleet/reboot/nested/stage "$nats_archive" "$kernel_image"
```

The runner holds `/run/lock/mig-instance-fleet-proof.lock` across both runs and teardown. It checks disk usage against 75%, creates independent SQLite databases, Swamp repositories, keys and worker identities, and connects the Gateway and Nodes through a private bridge without a default route. It stages the Node filesystem from the nested Linux fixture's distribution binaries and libraries and creates the fixture accounts and configuration separately.

The authenticated Swamp processes run inside `nested-gateway` as `orbit`, with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`. The workflow cleanup runs even after a failure. The outer trap checks the namespace, instances, storage volumes, private files and bridge after each run. The runner prints sanitized run identifiers and observations after verification.
