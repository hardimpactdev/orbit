# host-default-migrates-with-first-seed

Run the stock `instance.migrate` case with `run-proof php` and the candidate with `run-proof rust`. The Rust leg takes rebuilt binaries from `MIG_MIGRATE_GATEWAY` and `MIG_MIGRATE_AGENT` and the pinned NATS executable from `MIG_MIGRATE_NATS`. Both use local Swamp in a disposable copy of the nested Gateway and an isolated database. The launcher holds `/run/lock/mig-instance-fleet-proof.lock` across setup, execution and cleanup, and checks root and inner pool usage before copying either Node.

For the wait-online regression, set `MIG_MIGRATE_STOCK_REVISION` to the checkout commit containing the provisioning fix when running the PHP leg. The observer reads the booted guest's mask link and systemd load state and requires `network-online.target` to become active within 30 seconds.

`run-proof` places the driver at `/run/orbit-instance-proof/<fixture>/driver` in the Gateway copy. The app Node copy uses its local Incus image and a fixture checkout in tmpfs, which permits the nested disk device's ID mapping. The copied checkout's origin is the fixture's own HTTPS Git repository on the private bridge. The driver receives the Operation suffix, phase and fixture ID as positional arguments.

- **setup** reserves the unique fixture, provisions its disposable resources and records baseline observations. Track each created resource so cleanup can settle partial setup.
- **act** submits once through the stock caller and polls the exact Operation kind to its expected terminal result within the workflow deadline.
- **observe** verifies the admitted owner, then compares HEAD, refs, index, stash and workspace bytes in the guest and the retained original. It reads the retention marker, checks the old host unit and new guest Process, lists the first Incus seed, and reads the new site over trusted HTTPS.
- **cleanup** settles in-flight work, deletes only this fixture's resources and verifies zero leftovers, including staging, vault copies, credentials, workload and isolated database.

The launcher removes both Node copies and the bridge even on failure. Evidence records the scenario, run and Operation IDs, stock owner and build, observed checks, elapsed time and fixture cleanup. [Paired evidence](evidence/host-default-pair.json)
