# Signed managed PostgreSQL import proof

This case captures the guarded executor implementation. Use the [public database query and import proof](../query-import/README.md) for the full streaming route.

Run the [shared staging runner](../../database_server/destroy/run-proof) with `import`, the built Rust Gateway, and two unused private Gateway ports. Set `MDBD_NATS_BIN`, `MDBD_EXECUTOR_BIN`, and `MDBD_NATS_PORT` as for [the destroy proof](../destroy/README.md). The runner enables the private import socket on one PHP listener and uses a separate PostgreSQL server per leg.

The workflow creates a plain dump with `pg_dump`, compares the public import result and restored rows, and verifies that the dump and a sibling database retain their contents. It checks refusal of a client directive and a nonempty destination. The final job removes the fixture records, containers, volumes and dumps. The runner removes its staging and executor service after Swamp exits.
