# Stock PHP start · conn-owned-stopped-clone

Existing-target launch against an eligible physically stopped kept-fleet clone with a tunnel-ready seed. Wait for the child Operation independently of the parent.

Issue `POST /api/v1/conn/launches` once with a fixture idempotency key and poll the admitted Operation through `GET /api/v1/operations/{id}`. Use the stock PHP Gateway built at `f9f06d2cb1`.

`proof.yaml` is a scaffold. It requires a fixture driver staged at `/home/orbit/instance-phase1/driver` on nested-gateway. Its three arguments are the operation, unique fixture ID and workflow step. Implement the driver against the disposable private namespaces, database and Nodes before registering the workflow. Each step emits exactly the fixed verdict specified in its assertion after checking the actual state. The request step must capture admission and public terminal projection. The observation step must read the Node effects independently. Keep credentials and control output private. The cleanup step must be idempotent and verify absence even after partial setup.

Use a unique `ifp-start-<12 hex>` per invocation. Run inside the approved nested fleet under the outer `/run/lock/mig-instance-fleet-proof.lock` for the whole run and cleanup. Verify disk below 80% on the outer container and participating nested hosts before setup. If Swamp itself is interrupted, invoke the cleanup step under the same lock before releasing it. Use a disposable database and private directories per run. Retain only sanitized assertion evidence, run/job IDs, elapsed durations and cleanup results. Set `CARGO_TARGET_DIR=/home/agent/cargo-target` for any build.

Status on the mission pin is planned.
