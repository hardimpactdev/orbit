# Seed copy on the nested fleet

The [Swamp workflow](proof.yaml) invokes `ProofSeeds::admit`, the Gateway's internal seed-copy entry point. It uses an isolated Gateway database, one source default and one eligible CI Node. It polls the ordinary Operation endpoint and independently inspects the Incus holder and stored seed row. The [Gateway tests](../../../../../apps/gateway/tests/Feature/NestedFleetHostingTest.php) cover the Node convergence and ci-runner role callbacks separately.

Run `./run-stock` from the workspace. It acquires `/run/lock/mig-instance-fleet-proof.lock`, checks that the launcher and all participants are below 75% disk usage, and creates a fixture identified by `p1-<16 lowercase hex>`. The default owner is stock PHP at `845c1e18a2`. Set `MIG_GATEWAY_REVISION` to select the pinned stock source.

For the Rust leg, set `MIG_SEED_COPY_OWNER=rust` and give `MIG_SEED_COPY_RUST`, `MIG_SEED_COPY_EXECUTOR` and `MIG_SEED_COPY_NATS` the rebuilt worker, executor and pinned NATS executable paths. The isolated bus starts two signed executors. The Gateway admits the copy only when the worker and both Nodes report the bound contracts.

Run both owners with the same `MIG_SEED_COPY_SCENARIO`. The `fresh` default checks the first copy. The `refresh` case populates an older matching snapshot on both Nodes, renames the source pair to its base name and takes the newer seed. It also checks that the destination base names preserve both creation times and that the source releases both bases.

`./run-pair fresh` and `./run-pair refresh` run and compare both owners. The launcher emits sanitized observations after disposing of the fixture and checking zero leftovers. Keep raw requests, private identities, configuration values and logs in the disposable fixture.

The paired refresh passed both owners. See [the recorded observations](evidence/refresh-pair.json).
