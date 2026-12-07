# Database server, database and user

Four flows on a node with the `database` role: create the PostgreSQL server, create a database with its owner, create a user,
and attach a database to an Instance (`instance:database:add`). Slice 2 uses PostgreSQL 18 only.

The charts are Orbit's database charts, copied. On branch `feat/gateway-rust-migration` Orbit already moved this family off
Swamp onto signed NATS orders (`apps/gateway-rust/src/families/database/engine.rs`), so those charts are the base and their
order names are reused. Changes are marked `deviation:`.

Orbit sources read:

- main: `docs/cli/database/server-create.mmd`, `create.mmd`, `user-create.mmd`, `docs/reference/database-servers.md`,
  `database-connections.md`, `docs/cli/instance/database-add.mdx`
- branch `feat/gateway-rust-migration`: the same charts rewritten for NATS orders; `apps/gateway-rust/database-design-105c6b09/`
  (`server-create`, `create-r2`, `user-create-r2`, `source-evidence.md`); `src/families/database/{engine.rs,
  engine/receipt.rs, server_create.rs, create.rs, user_create.rs}`
- `apps/agent` on main: `docker.*` and `postgres.*` primitives
- `/Users/nckrtl/apps/orbit-omega-panel-old/charts/target/instance/database-add.mmd`

Secrets rule, kept from Orbit: a password never travels in argv, a file or a log. Gateway-rust seals each credential to the
receiving node per order. Omega has no sealing yet; see open question 4.

## Server create

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/database/server-create.mmd (gateway-rust branch version).
  %% kind: database_server.create
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as database agent
  C->>G: POST database server<br/>SLUG --node
  Note over G: Validate and qualify<br/>Node executor
  %%> requirements: the Node is active with Docker; the slug is free or the same request; no other Process publishes the port; no removal of this server is open
  %%> deviation: no node-access check by WireGuard identity, no WireGuard address requirement for the bind (see open question 2)
  Note over G: Reserve Server and Process<br/>Record Operation
  %%> generates the admin password, stored encrypted on the server record; records the Docker Node Process with image postgres:18 and volume orbit-SLUG-data; takes the server lock
  G-->>C: HTTP 202 and Operation ID
  G->>B: Pull image
  B->>A: docker.image.pull
  A-->>G: Pinned image receipt
  G->>B: Start with the first-start env
  B->>A: docker.container.configured.create
  %%> POSTGRES_PASSWORD and POSTGRES_INITDB_ARGS=--auth-local=peer --auth-host=scram-sha-256; the port bound only on private addresses; never 0.0.0.0 or a public address
  G->>B: Check health and login
  B->>A: docker.container.health (60 s) · database.admin.login.read (SELECT 1)
  G->>B: Recreate on same volume<br/>remove startup password
  B->>A: scrub-container · docker.container.health · database.admin.login.read
  %%> the volume keeps the password; docker inspect no longer holds it; skipped on a retry of an active server
  alt every order passes
    Note over G: Server active · Process running
  else an order fails
    Note over G: Server failed, with its step
    %%> container and volume stay; a rerun reuses the recorded password, Process and volume
  end
```

| # | Order (gateway-rust name) | On the node | Check | Repeat |
| --- | --- | --- | --- | --- |
| 1 | `docker.image.pull` | Pull `postgres:18` (by digest) | Image present | Yes |
| 2 | `docker.container.configured.create` | Run `orbit-<slug>` with the volume, health probe, private port binds and first-start env | Container exists | Yes; an existing container is kept |
| 3 | `docker.container.health` | Wait up to 60 s for `healthy` | `healthy` | Yes |
| 4 | `database.admin.login.read` | Admin login over TCP, `SELECT 1` | Answer `1` | Yes (read) |
| 5 | scrub (`scrub-container`) | Recreate without env on the same volume | — | Yes |
| 6–7 | `docker.container.health`, `database.admin.login.read` | Recheck | `healthy`, `1` | Yes |

## Database create

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/database/create.mmd (gateway-rust branch version). Registration-only flags left out.
  %% kind: database.create
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as database agent
  C->>G: database:create SLUG --server
  %%> deviation: only the --server path; registering an existing database (R1, no run) is not in slice 2's families
  Note over G: Validate, reserve the name<br/>Operation
  %%> the slug is free (database.slug_conflict); the server is active; no database removal on the server
  opt --instance
    Note over G: Use the Instance owner
    %%> reuse the Instance's owner on this server; add the test databases (8 by default) to the batch; attach under DB after success
  end
  opt --locale
    Note over G: Set PostgreSQL locale (C or C.UTF-8, template0)
  end
  G-->>C: 202 Accepted
  G->>B: Read the server run
  B->>A: docker.container.read
  G->>B: Check the names
  B->>A: database.owner.read
  %%> a name the server holds for something else refuses database.name_conflict before any change
  G->>B: Create the owner
  B->>A: database.owner.create
  G->>B: Create the databases
  B->>A: database.schema.create
  %%> revokes PUBLIC, grants the public schema to the owner
  G->>B: Check the owner login
  B->>A: database.login.read
  alt every order passes
    Note over G: Connection active
  else an order fails
    Note over G: Keep the connection reserved<br/>rerun after a fix
  end
```

## User create

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/database/user-create.mmd (gateway-rust branch version).
  %% kind: database_user.create
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as database agent
  C->>G: Create or rotate a user
  Note over G: Validate and lock<br/>one request per server
  %%> refuses the admin login and system roles (database.user_reserved), another connection's owner or user (database.name_conflict)
  G->>B: Inspect Docker run · role ownership read
  B->>A: docker.container.read · database.role.read
  alt foreign role
    G-->>C: 409 name taken
  else admitted
    G-->>C: 202 Accepted
    G->>B: Ensure the role
    B->>A: database.role.ensure
    %%> --replication needs wal_level=logical (database.wal_level_not_logical, nothing changes); sets the credential and exactly the requested grants; verifies login and grants
    alt login verified
      Note over G: Store user and encrypted password
    else verification failed
      Note over G: Operation failed<br/>database.user_login_failed
      %%> on a rotation the old verifier is restored
    end
  end
```

## Attach to an Instance (`instance:database:add`)

Orbit's add writes only the Instance's stored configuration (no node contact, no Operation; the panel's target chart keeps
that). `env:sync` then writes `.env`.

```mermaid
sequenceDiagram
  %% Copied from Orbit's instance:database:add (docs/cli/instance/database-add.mdx; target chart in orbit-omega-panel-old).
  %% kind: instance.database_add
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-dev agent
  C->>G: PUT instances/ID/database-connections/SLUG
  Note over G: Check access and keys<br/>prefix DB · replace · network
  %%> database.environment_conflict without --replace; an unchanged add answers database.attachment_unchanged
  G->>G: Write the stored keys<br/>DB_CONNECTION … DB_PASSWORD
  G->>B: Write .env and open the path
  %%> deviation: slice 2 asks the add to write DB_* into .env itself, so it starts a short Operation instead of waiting for env:sync
  B->>A: incus.acl.ensure (rule to the server's address and port) · file.ensure(at) hosts line · dotenv.ensure(at) DB_* keys
  G-->>C: Attachment (key names, host, port; never values)
```

Production Instances get the keys at their next deploy (the release plan renders `.env`).

## Deviations

- HTTP/MCP caller; no node-access check by WireGuard identity.
- Only `--server` database creation; registration of existing databases and Valkey are not in slice 2.
- `instance:database:add` writes `.env` and the container access path in a short Operation (slice 2 decision); Orbit stores
  and leaves the write to `env:sync`.

## Review notes on Orbit's charts

1. Main's `create.mmd` and the branch version both draw no container access step: a dev container needs an ACL rule to reach
   the server, which shows up only as an admission refusal in `create-default.mmd`. The attach chart should draw it.
2. Main's `server-create.mmd` says "a rerun keeps an existing container and continues from it" but never checks that the kept
   container runs the recorded image and volume; a foreign container of the same name passes. Gateway-rust's
   `source-evidence.md` says the same for databases: a matching name or count must never authorize adoption.
3. Gateway-rust's `create-r2.mmd` proposes a Swamp fallback and per-resource orders (`postgres.database.ensure`, a separate
   SCRAM order); the code refuses without an executor (`database.executor_unavailable`) and uses composite owner and schema
   orders. The chart and code disagree; the code is the simpler, proven shape.
4. Gateway-rust's server-create chart proposes `docker.image.ensure` and a dedicated volume step; the code uses
   `docker.image.pull` and no volume step. The chart should match the code.
5. Main's `user-create.mmd` says nothing about restoring the old password on a failed rotation; the branch chart adds it.

## Open questions

1. **Server create against the role.** Omega's `database` role starts one PostgreSQL container; `database_server.create` only
   checks it. Orbit's role installs Docker and `database:server:create` runs the container. Recommendation: follow Orbit.
2. **Where the server listens.** Orbit binds the WireGuard (and LAN) address. Omega binds `127.0.0.1`, which an Instance
   container cannot reach, also on the same node. Recommendation: bind the node's private address and the Instance bridge
   gateway, and add the container's ACL rule on attach. Omega has no WireGuard yet, so use the node address the fleet routes.
3. **Write `.env` on add or on `env:sync`.** Recommendation: write on add, as slice 2 says, and keep the stored keys as the
   source, so a later sync or clone writes the same values.
4. **Credentials in orders.** Gateway-rust seals each credential to the node's key. Omega sends them in the order body over an
   unauthenticated NATS. Recommendation: accept for slice 2 inside the nested fleet; seal before Beast's real node carries
   database work.

## Built code compared

Omega working tree (`executor/database.rs`, `roles/database.rs`, `api/databases.rs`; role committed, the rest uncommitted):

- **Matches:** `database.create` creates the owner (upsert), the database (guarded), revokes `PUBLIC`, then checks the owner
  login, in one repeatable action; `database_user.create` needs `wal_level=logical` for replication, sets exact grants and
  default privileges, then checks login and grants. The first start uses `--auth-local=peer --auth-host=scram-sha-256` and
  then recreates the container without the password, as Orbit's scrub does.
- **Differs:**
  - The server is made by `role.add database`, not by `database:server:create`; the admin password sits in
    `/etc/<p>/postgres/root.env` on disk.
  - The port is published on `127.0.0.1` (open question 2).
  - No name check before the owner create (`database.owner.read`); the batch upserts, so a foreign role of the same name is
    adopted, which Orbit's review forbids.
  - No test databases for an Instance owner.
  - No restore of the old password on a failed rotation.
  - `instance:database:add` does not exist; `instance_attachments` is a stub returning 0.
