# host-env-import-adopts-owned-file

Phase 1 scaffold for `instance.env_import`. Run with local Swamp in the disposable nested Gateway, using one unique `p1-<16 lowercase hex>` fixture, its own run directory and an isolated Gateway database. Hold the outer `/run/lock/mig-instance-fleet-proof.lock` across setup, the workflow, and final cleanup. Check disk on all participants before provisioning. Each must be below 80%.

Provisioning and wiring the fixture driver to stock PHP and the Nodes are pending. Place it at `/run/orbit-instance-proof/<fixture>/driver`. It receives the Operation suffix, phase, and fixture ID as positional arguments.

- **setup** reserves the unique fixture, provisions its disposable resources and records baseline observations. Track each created resource so cleanup can settle partial setup.
- **act** submits once through the stock caller and polls the exact Operation kind to its expected terminal result within the workflow deadline.
- **observe** verifies effects independently of the Operation response. POST /api/v1/instances/<id>/environment/import in merge mode and require HTTP 202. Import one synthetic key from a regular Instance-owned .env. Verify unchanged file digest, encrypted storage, preservation of a previously stored key, value-free public results, and absence of staging and vault copies.
- **cleanup** settles in-flight work, deletes only this fixture's resources and verifies zero leftovers, including staging, vault copies, credentials, workload and isolated database.

Run the idempotent cleanup again on interruption. Remove the driver directory after verifying cleanup. Use only disposable authentication inside the driver. Store no raw requests, environment values or logs. For an executed case, save only the scenario ID, run ID, Operation ID, stock owner/build, checks, timings and cleanup verdict.
