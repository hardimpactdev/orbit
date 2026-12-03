# Stock PHP start · conn-owned-stopped-clone

Existing-target launch against an eligible physically stopped kept-fleet clone with a tunnel-ready seed. Wait for the child Operation independently of the parent.

Issue `POST /api/v1/conn/launches` once with a fixture idempotency key and poll the admitted Operation through `GET /api/v1/operations/{id}`. Use the stock PHP Gateway built at `f9f06d2cb1`.

`proof.yaml` is a scaffold. It requires a fixture driver staged at `/home/orbit/instance-phase1/driver` on nested-gateway. Its three arguments are the operation, unique fixture ID and workflow step. Implement the driver against the disposable private namespaces, database and Nodes before registering the workflow. Each step emits exactly the fixed verdict specified in its assertion after checking the actual state. The request step must capture admission and public terminal projection. The observation step must read the Node effects independently. Keep credentials and control output private. The cleanup step must be idempotent and verify absence even after partial setup.

Use a unique `ifp-start-<12 hex>` per invocation. Run inside the approved nested fleet under the outer `/run/lock/mig-instance-fleet-proof.lock` for the whole run and cleanup. Verify disk below 75% on the outer container and participating nested hosts before setup. If Swamp itself is interrupted, invoke the cleanup step under the same lock before releasing it. Use a disposable database and private directories per run. Retain only sanitized assertion evidence, run/job IDs, elapsed durations and cleanup results. Set `CARGO_TARGET_DIR=/home/agent/cargo-target` for any build.

The installed app-dev host has 1,000,000 mapped UIDs and GIDs. The kept-fleet guest requires 2,000,000 for a fresh runtime or 1,165,536 for a converted runtime. The host cgroup limits memory and swap to 5 GiB each, and the stock kept-fleet intent specifies 12 GiB guest memory and swap. The Conn-owned proof needs an enclosing fleet that can provide those resources and a tunnel-ready seed.

The gated Rust admission checks the stopped guest's complete nftables config for the current guard. Old images continue through the existing stock path, which upgrades their guard. After boot, the Rust planner checks the live output chain and the guard's position before granting supplementary groups. It uses Incus's last start time and change counts from the proxy file and manager environment writes when deciding whether to restart T3.

## Ordinary stopped boot

`run-ordinary-pair` runs the stock Ansible start phase and signed executor boot and postboot actions in [ordinary-proof.yaml](ordinary-proof.yaml). It uses disposable ordinary guests with an enabled Process, a disabled Process, and a stale PHP runtime INI file. The harness delivers a signed discard through the executor relay and passes its correlated receipt into the stock phase. Independent observations check the server drop-in, enabled units with empty jobs, the PHP link and settings, exactly one replacement of the enabled Process after boot, preservation of an unmanaged hosts line, and marker removal. The signed leg also checks the Btrfs root, egress configuration and stopped-only write guard.

Set `MIG_START_AGENT` to the rebuilt Agent binary and `MIG_START_BINARY_REVISION` to its exact source revision before running the pair. The live [postboot component evidence](evidence/ordinary-boot-postboot-components.json) records 25 correlated receipts. The PHP link points to a fixture executable. Stock Gateway admission reserves `instance.start` for kept-fleet clones, so the ordinary fixture invokes its shared phase and uses the signed relay rather than admitting and settling a Gateway Operation. The Conn wake slot, Club key delivery, old-image account convergence, inner fleet resume and Doctor still need coverage.

## Gateway NATS execution to the kept-fleet boundary

`run-ordinary-pair worker` runs [worker-proof.yaml](worker-proof.yaml) on nested-gateway. Set `MIG_START_AGENT`, `MIG_START_WORKER`, and `MIG_START_NATS` to the rebuilt Agent, rebuilt Gateway worker and verified NATS server. Set `MIG_START_BINARY_REVISION` to the exact checkout commit. The launcher checks the revision, takes the shared fleet lock, and reports both binary digests.

The fixture uses the Gateway's internal Operation admission and receipt binding against a private database. The Gateway publishes Start on a disposable JetStream bus, and its consumer calls the Rust worker. Public Rust admission stays disabled. The worker draws all live guest orders from the Start planner. The PHP executable and CLI module path are fixture stand-ins for file convergence.

The guest has the current nftables guard and both supplemental group paths. Independent reads check the restarted PHP Process, PHP settings, private names, manager environment and missing inner Incus socket. The proof requires the signed T3 restart and marker removal to finish first. It then expects terminal failure at the unavailable inner fleet, with the Operation fence released. This covers worker dispatch and settlement at that boundary. The kept-fleet seed is still required for a successful inner fleet resume and Doctor.

## Recall shutdown and checkout regression

`run-ordinary-pair outage` runs [outage-proof.yaml](outage-proof.yaml) on a disposable guest. It starts a unit whose process ignores SIGTERM, proves the process remains active, and sends the signed bounded stop. The fixture verifies the stopped state, delays the new boot, and submits signed checkout while the container is still stopped. It then verifies the checked-out branch and commit inside the guest, followed by fixture cleanup.
