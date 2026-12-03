# Retained AppProd rollback

The fixture gives AppProd two releases of one checkout. Live B serves a unique HTTPS Route and runs the worker. Retained A starts stopped. A rollback through `POST /api/v1/instances/{id}/rollback` must select A, retire B, and commit the same selection in the public Operation, deployment history, and Node inventory.

Run `./run-stock` on Shark for the stock PHP leg. `./run-pair` also requires the rebuilt `MIG_ROLLBACK_WORKER` and `MIG_ROLLBACK_AGENT` and the verified `MIG_ROLLBACK_NATS` binary. Set `MIG_GATEWAY_REVISION` to pin the PHP tree used by both legs. The launcher holds the shared nested fleet lock from preparation through teardown and checks the 75% disk limit on each participating filesystem.

The fixture verifies the public HTTPS response and independently checks the live selector, upstream, worker, inventory and stopped former live container. Cleanup removes both guests, the preparer, their shared volume, the disposable Route and its certificate, and the private Gateway and executor state.

The stock run is recorded in [retained-stock.json](evidence/retained-stock.json).
