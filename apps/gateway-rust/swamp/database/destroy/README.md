# Public unmanaged database removal proof

Run `public-paired.yaml` in a private Swamp repository on `nested-gateway`.
Provide the path to `public-paired.py` as `helper`, a fresh
`mdb-record-<12 hex digits>` as `fixture`, and the URLs of two isolated PHP
listeners bound to the Gateway WireGuard address. Both listeners use the nested
Gateway database. Set `ORBIT_RUST_DATABASE_SOCKET` to an empty string on
`stock` and to a deliberately absent private socket on `routed`.

The workflow registers two unmanaged Valkey connection records through the
stock public endpoint. Through each listener it patches the record, checks
the stored fields, then deletes the record and compares the HTTP 200
projection. A repeat routed DELETE must return the PHP 404 even with the
configured socket unavailable. The final job removes any surviving fixture
record and checks both slugs. No Valkey server or executor order is needed for record-only removal.

# Signed managed PostgreSQL removal proof

Run the [shared staging runner](../../database_server/destroy/run-proof) with `managed`, the built Rust Gateway, and two unused private Gateway ports. Set `MDBD_NATS_BIN` to the pinned NATS server, `MDBD_EXECUTOR_BIN` to the built executor, and `MDBD_NATS_PORT` to a third unused port. The runner starts the PHP listeners and isolated JetStream and Rust consumer on `nested-gateway`. It stages the executor, its journal and an ephemeral recipient key on `nested-app-dev`.

Each leg provisions a disposable PostgreSQL server with a target and a sibling. The workflow holds a live session, verifies the in-use refusal and restoration of the database's connection setting, and then compares successful removal, public replay, and the sibling's sentinel row.

The Rust leg also holds a role-catalog lock until the database drop succeeds and the role drop fails. It verifies that the Gateway preserves the connection record and that a replacement database with the same name blocks the role retry. Once the fixture removes that replacement, a new request settles the exact previously attested role and deletes the record. Signed receipts must preserve the original Docker run and PostgreSQL identity. The final job removes the fixture connections, servers, containers and volumes. The runner removes the staged binaries, keys, journal and services.
