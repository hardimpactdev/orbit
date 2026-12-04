# Stock PHP database proofs

From the outer Orbit Instance, run one case at a time with the disposable nested Gateway and app-dev Node already running. Reserve an unused app-dev port for this invocation. The runner generates a fresh fixture slug independently of the port.

```bash
./apps/gateway-rust/swamp/database/create/run-stock create 47636
./apps/gateway-rust/swamp/database/create/run-stock destroy 24362
./apps/gateway-rust/swamp/database/create/run-stock import 47635
```

The runner stages the selected workflow in a private Swamp repository on nested-gateway and uses that Gateway's installed Swamp account and trusted SSH identity in place. The helper submits ordinary stock PHP API requests over the nested WireGuard network and polls known Operation IDs every two seconds for at most 180 seconds per Operation, or 360 seconds for server provisioning. Independent PostgreSQL reads run over the pinned SSH connection to app-dev. The import fixture is a plain dump made by pg_dump from a sibling database in the same disposable server.

Each final job waits for setup, candidate admission and stock execution and verifies removal of the fixture Connection records, server, container and volume, plus the import file when applicable. The launcher attempts the same cleanup if the workflow is interrupted. When cleanup fails it prints the retained private stage and fixture name. Retry that fixture's cleanup with the staged helper, using its original case, fixture and port, then remove the private stage after the helper reports zero leftovers. Gateway Operation history and the node's cached stock image are shared infrastructure.

Standard output is the sanitized evidence JSON. Run metadata and observations contain only fixture names, numeric counts, admitted Operation IDs, statuses, and elapsed times. The workflow runner stores the temporary repository under the fixture directory and removes it with the staging files.

## Paired Rust admission and PHP execution

Build the integrated spike with Rust 1.99 and `CARGO_TARGET_DIR=/home/agent/cargo-target`. Pass the built executable as the third runner argument.

```bash
./apps/gateway-rust/swamp/database/create/run-stock create 47636 /home/agent/cargo-target/debug/orbit-gateway
```

The runner starts an isolated Unix listener as `orbit` on nested-gateway. It uses the nested Gateway SQLite file in place, stages no credentials, and leaves public routing on PHP. The proof sends a valid request through the Rust listener, checks authorization, validation and refusal without SQLite or PostgreSQL effects, then runs the stock case. It also checks replay and conflict against the actual stock Operation. The paired run records an executor-unavailable admission result alongside the stock execution result.

## Paired public PHP admission

Run the public pair from the outer Instance with the nested fleet running:

```bash
./apps/gateway-rust/swamp/database/create/run-public-pair database/create 29131 47591 47592
```

The runner accepts `database/create`, `database/import`, `database_server/create`, `database_server/close`, and `database_user/create`. Give it one free nested Gateway listener port and two distinct reserved app-dev fixture ports. Run one case at a time.

The first arm uses the installed HTTPS Gateway. The second uses a private staging directory with an isolated PHP listener serving the checkout's database routes. It configures all three Rust database family sockets to an absent path and requires a routed sibling to return 503 before starting Swamp. Each arm uses a separate fixture and verifies the accepted Operation, terminal result, and host effects. The selected Operation also checks that PHP owns execution. Both teardown jobs verify zero leftovers. The runner prints sanitized evidence JSON for this PHP ownership case.

## Paired signed PostgreSQL create

Run `run-signed-pair WORKER EXECUTOR NATS STOCK_PORT CANDIDATE_PORT NATS_PORT` from the outer Instance with the nested fleet running. Supply matching Rust Gateway and executor builds, the pinned NATS 2.15.2 binary, and three free nested Gateway ports. The stock setup requires the PostgreSQL 18 image on nested app-dev.

The [Swamp workflow](signed.yaml) creates separate PostgreSQL servers for the two arms. The candidate listener selects Rust only for create requests targeting its fixture server. The workflow compares the public result, idempotency, SQL ownership and ACLs, owner login, and the unchanged sibling database. It checks the Rust worker's signed action receipts and verifies fixture cleanup. The runner removes its private Swamp repository, Gateway listeners, bus, and transient executor, and prints sanitized workflow evidence.

The Rust arm forces failures before role commit, before database creation, and during ACL checks after database creation. It uses ordinary routed Rust removal for each failed reservation. Before database creation, the signed removal confirms database absence. For the partial role, the proof changes its attempt comment, confirms removal refuses without touching the role, restores its original comment, and verifies the signed retry removes the role and reservation.

During the retry, a fixture-only SQLite trigger discards the persisted result of the real role-create receipt and ages its replay window. The fault is limited to the retry's idempotency key. A fresh signed recovery step must return the original OID, and the proof independently reads the PostgreSQL role and its attempt identity. The workflow removes the trigger and its audit table before completing.

The signed pair subscribes to the nested Gateway’s authorized Reverb channel and checks that each successful PostgreSQL creation emits one `database.created` event with the same data as the public connection read. The nested Gateway must have the Rust broadcast outbox migration applied and Reverb enabled.
