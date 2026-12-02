# Stock PHP proof for gateway.release

Run from the main workspace.

```sh
cd /srv/workspace
spikes/laravel-rust-queue/swamp/gateway/release/run-stock --validate
spikes/laravel-rust-queue/swamp/gateway/release/run-stock /absolute/path/to/fixture-driver
```

The launcher stages the driver inside a unique run directory on the disposable nested Gateway. The fixture driver and adopted release layout are pending.

Qualify a disposable isolated adopted container release layout with stable live, stopped old, pinned old commit whose two controller files exist in the mirror and whose stock guard refuses protocol compatibility and empty handover/preparation journals. Use a fresh fixture name with the prefix `mf-` and 24 random hex characters. The driver takes that name and a stage. Validate the name before using it. Create a private run directory, separate Gateway database and only run-owned resources. Record ownership before each creation so cleanup can run after partial setup. Verify the pinned PHP build and stock worker before admission.

- `create` provisions the fixture. `before` checks the preconditions independently of the Gateway and runs the installed stock dispatcher’s `check-recovery <old-sha> <positive-probe-id>`. Require the exact `gateway.release_recovery_incompatible:` diagnostic for the first incompatible file and establish that the Git read succeeded.
- `request` sends one ordinary authorized `POST /api/v1/gateway/releases/<id>/rollback` to the disposable Gateway, with a fresh idempotency key where supported. Save the returned identity privately. `terminal` polls only that identity under a deadline shorter than Swamp's step timeout.
- `observe` checks the actual host and Gateway effects. Emit one exact assertion token per line only after its corresponding check succeeds. Keep raw HTTP, SSH, workflow output and all credentials out of Swamp stdout and stderr.
- `cleanup` is idempotent and removes only run-owned resources, including the private database and temporary credentials. Leave the staging directory and driver in place for the launcher’s independent second cleanup. Verify absence independently and emit exactly `leftovers=0`. Use an outer exit trap to invoke cleanup after an interrupted Swamp run.

Coordinate with the parent before shared fleet mutation. Hold `/run/lock/mig-instance-fleet-proof.lock` on the outer container across setup, run and cleanup. Keep disk use below 75% on the outer and nested disks. Set `CARGO_TARGET_DIR=/home/agent/cargo-target` for builds. Persist only sanitized scenario, run, step, observations, timings and cleanup evidence.

The stock nested Gateway checkout has no adopted container release layout. Use an owned inner host or a private namespace for the fixed inventory, journal, Git mirror and `orbit-releases` project paths. Qualify an isolated release fixture before enabling this case. Verify that native failure detail preserves the specific refusal and that PHP publishes it on the release record.

## Host fixture qualification

From `/srv/workspace`, run the isolated host fixture before attempting either API leg.

```sh
spikes/laravel-rust-queue/swamp/gateway/release/check-stopped-old
```

The check requires passwordless sudo, the local Incus `inner` pool and the `nested-app-dev` distro root. The dispatcher uses the fixed `orbit-releases` project, so the check requires that project name to be vacant. The launcher owns the project and revision-derived containers, uses a private mount namespace for the stock fixed inventory, mirror and switch journal, and holds the outer lock until it verifies removal. The Git fixture uses the checked-in controller and activation workflow, with the retained workflow marked protocol 3. It exercises the stock `check-recovery` and `build-checked` guard and confirms that the retained release remains stopped. This host check does not serve the Gateway API.

For the paired proof, the driver still needs a private serving PHP Gateway with an adopted layout and active test peer, a stock Swamp service and worker pinned to its SSH host, and a second equivalent deployment with the Rust worker and executor. The Rust leg needs the fixture's old SHA in `ORBIT_RUST_RETAINED_RELEASE_SHA` and `gateway.release` in `ORBIT_RUST_RECEIPT_PLANS`. Its signed executor needs Host, Incus and Git and access to the private Gateway HTTPS endpoint with the stock Caddy CA path. The current R2 reader accepts an incompatible activation workflow from 12 to 16 KiB, after finding the controller's compatible marker in its first 4 KiB. No API parity evidence has been recorded.
