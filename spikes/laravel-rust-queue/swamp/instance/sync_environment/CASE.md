# development-host-sync-publishes-exact-env

Run `./run-stock` from checkout to exercise `instance.sync_environment` through the public stock Gateway endpoint. The launcher holds `/run/lock/mig-instance-fleet-proof.lock` through cleanup, checks the root and inner pool usage against 75%, and stages a unique `p1-<16 lowercase hex>` fixture with its own Gateway database and Swamp repo on the disposable nested Gateway.

The launcher uses the shared driver under `/home/orbit/mig-env-<fixture>/driver`. It receives the Operation suffix, phase, and fixture ID as positional arguments.

- **setup** reserves the unique fixture, provisions its disposable resources and records baseline observations. Track each created resource so cleanup can settle partial setup.
- **act** submits once through the stock caller and polls the exact Operation kind to its expected terminal result within the workflow deadline.
- **observe** verifies the independently computed digest, UID, numeric `orbit-env` group, mode 0640, key-only projection, and absence of testing or runtime refresh work.
- **cleanup** settles in-flight work, deletes only this fixture's resources and verifies zero leftovers, including staging, vault copies, credentials, workload and isolated database.

On interruption the launcher stops the fixture unit and checks that its cgroup and work directory are gone. It removes the temporary egress relay. Authentication and environment values stay in the disposable fixture, and emitted evidence contains the scenario and run IDs, Operation ID, owner/build, checks, timings and cleanup verdict.

`./run-pair <worker> <nats-server> <orbit-agent> <branch|overlay>` runs both owners at the same PHP revision and compares their public result. The Rust run starts `orbit-agent execute serve`, requires the signed receipt graph, verifies the executor has no on-disk blob cache, and tears down its disposable NATS store. The first overlay proof used the standalone `orbit-executor` entry point. Overlay evidence uses temporary entries in the family registry and worker capability list while the tracked branch awaits those entries.
