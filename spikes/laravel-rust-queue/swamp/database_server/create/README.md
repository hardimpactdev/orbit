# Stock PHP database proofs

From the Orbit task copy, run `./run-proof database_server/create` from this directory. The same runner accepts `database_server/destroy`, `database_server/close` and `database_user/create`. Run serially on one nested fleet so that stock Swamp capacity remains available for setup, Operations and cleanup.

The runner stages the selected `proof.yaml` and the fixture adapter in a private Swamp repository on `nested-gateway`. The fleet must have the stock PHP Gateway, its stock Swamp worker and Docker on `app-dev`. HTTPS uses the nested CA and normal WireGuard Node authorization. Fixture inspection uses the Gateway's existing pinned SSH identity. The runner prints native Swamp JSON with the run ID and sanitized assertion outputs. The private repository remains available for native run history.

Each case uses a fresh random slug and high port. The cleanup job removes the case's connection when present, its Server and Process, and its own named volume. It verifies those records and Docker resources are absent. Durable Operation history and Docker's image cache follow the stock fleet lifecycle. The close setup puts only its own Valkey default user in the open state and sets only its own Server record to match. The PostgreSQL proof generates its reader password in memory and supplies it to the API and client through request bodies or stdin.
