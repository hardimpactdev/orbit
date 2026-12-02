# development-mail-delivers-through-socket

Phase 1 scaffold for `instance.mail_update`. Run with local Swamp in the disposable nested Gateway, using one unique `p1-<16 lowercase hex>` fixture, its own run directory and an isolated Gateway database. Hold the outer `/run/lock/mig-instance-fleet-proof.lock` across setup, the workflow, and final cleanup. Check disk on all participants before provisioning. Each must be below 80%.

Provisioning and wiring the fixture driver to stock PHP and the Nodes are pending. Place it at `/run/orbit-instance-proof/<fixture>/driver`. It receives the Operation suffix, phase, and fixture ID as positional arguments.

- **setup** reserves the unique fixture, provisions its disposable resources and records baseline observations. Track each created resource so cleanup can settle partial setup.
- **act** submits once through the stock caller and polls the exact Operation kind to its expected terminal result within the workflow deadline.
- **observe** verifies effects independently of the Operation response. Use orbit instance:mail:update <id> --json. Verify delivery of a unique synthetic SMTP marker to scoped Mailpit, both socket owners, unrelated .env bytes and changed-only refresh of an eligible running unit.
- **cleanup** settles in-flight work, deletes only this fixture's resources and verifies zero leftovers, including staging, vault copies, credentials, workload and isolated database.

Run the idempotent cleanup again on interruption. Remove the driver directory after verifying cleanup. Use only disposable authentication inside the driver. Store no raw requests, environment values or logs. For an executed case, save only the scenario ID, run ID, Operation ID, stock owner/build, checks, timings and cleanup verdict.
