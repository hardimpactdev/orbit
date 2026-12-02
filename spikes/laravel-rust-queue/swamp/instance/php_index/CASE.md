# php-index-retakes-same-commit-seed

Phase 1 scaffold for `instance.php_index`. Run with local Swamp in the disposable nested Gateway, using one unique `p1-<16 lowercase hex>` fixture, its own run directory and an isolated Gateway database. Hold the outer `/run/lock/mig-instance-fleet-proof.lock` across setup, the workflow, and final cleanup. Check disk on all participants before provisioning. Each must be below 80%.

Provisioning and wiring the fixture driver to stock PHP and the Nodes are pending. Place it at `/run/orbit-instance-proof/<fixture>/driver`. It receives the Operation suffix, phase, and fixture ID as positional arguments.

- **setup** reserves the unique fixture, provisions its disposable resources and records baseline observations. Track each created resource so cleanup can settle partial setup.
- **act** submits once through the stock caller and polls the exact Operation kind to its expected terminal result within the workflow deadline.
- **observe** verifies effects independently of the Operation response. Run php artisan instances:php-index <id> and poll the printed Operation ID. Resolve a known symbol from the refreshed non-nested seed, verify unchanged HEAD, refs and checkout bytes, resumed units, an agent-owned recorded stamp, and absence of the pending stamp.
- **cleanup** settles in-flight work, deletes only this fixture's resources and verifies zero leftovers, including staging, vault copies, credentials, workload and isolated database.

Run the idempotent cleanup again on interruption. Remove the driver directory after verifying cleanup. Use only disposable authentication inside the driver. Store no raw requests, environment values or logs. For an executed case, save only the scenario ID, run ID, Operation ID, stock owner/build, checks, timings and cleanup verdict.

The executor exposes `incus.snapshot.rename` for one snapshot identified by its creation timestamp. This covers promotion of a staged instance snapshot on a non-nested default without dependent disks. The Rust operation still needs a bounded Phpactor build as the guest agent and an atomic pending-fingerprint promotion by that account. The proof driver remains pending.
