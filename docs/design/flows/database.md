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

Original 2026-12-07 scope notes (operations & user-facing contracts). **Implementation mechanics are governed by [../architecture-charter.md](../architecture-charter.md)** (Docker via `bollard`, tmpfs init secrets, no UFW bridge rules, no shared-host DB paranoia).

1. **Server create against the role.** Decided: as Orbit. The `database` role installs Docker only; `database:server:create`
   runs the server container.
2. **Where the server listens.** Decided: Orbit's shape. The server binds the node's private address and the Instance
   bridge gateway, and attach adds the container's ACL rule. This replaces the Incus proxy device that the attach code uses
   now as a stopgap.
3. **Write `.env` on add or on `env:sync`.** Decided: write on add (built), for database and websocket attach. The stored
   keys stay the source, so a later sync or clone writes the same values.
4. **Credentials in orders.** Decided: no plaintext. Port Orbit's sealing of each secret to a per-node key, now that Beast
   is a real node in slice 2 and NATS has authentication. Until sealing lands, no real credentials travel in orders.

## Built code compared

`origin/main` (`crates/agent/src/executor/database.rs`, `roles/database.rs`, `roles/access.rs`,
`executor/instance/attach.rs`; Gateway `api/databases.rs`, `api/instances/attachments.rs`, `operations/attach.rs`):

- **Matches:** the `database` role installs Docker only; `database:server:create` runs the server. Every order's
  credentials are sealed to the target node's X25519 seal key (`Order::sealed`) over the auth-callout NATS bus (open
  question 4 is resolved). The Gateway generates the admin password and keeps it encrypted (`database_servers.root_password`);
  the node gets it for the first start in a 0600 file on its tmpfs that the agent removes once the container exists, then
  checks an admin login over TCP, makes the container again without the password and checks again. The server publishes on
  the node's private address (its `host`, which must be a private IPv4 address) and on the Instance bridge's address, never
  on `127.0.0.1`. `instance:database:add` writes the Instance's own network ACL with an `allow` rule to the server's address
  and port and puts it on the container's NIC; `instance:database:remove` drops the rule, and the ACL with the last one.
  Every container NIC also carries the guard ACL, which keeps the node's server ports closed to it otherwise.
  `database.create` refuses a database owned by another role or a privileged role (`database.name_conflict`), creates the
  owner and database, revokes `PUBLIC`, and checks the owner login in one repeatable action; `database_user.create` checks
  `pg_authid` for unknown users (`database.name_conflict`), needs `wal_level=logical` for replication, sets exact grants and
  default privileges, and checks login and grants. The first start uses `--auth-local=peer --auth-host=scram-sha-256`.
  `database_server.create`, `database_server.destroy`, `database.create`, `database.destroy`, and `database_user.create`
  resume across Gateway restarts (`database_user.create` stores its password in `operation_secrets` while in flight).
- **Differs:**
  - `DB_HOST` is the Instance bridge's address when the server runs on the Instance's node, else the server node's private
    address. Orbit always uses the server's WireGuard address.
  - The guard ACL allows all other egress (there is no egress proxy yet); Orbit's NICs reject all egress but the proxy.
  - `database.create` runs its guard and owner upsert in one SQL batch without a separate `database.owner.read` check for
    an existing non-privileged foreign role.
  - No pre-created test databases for an Instance owner.
  - No restore of the old password on a failed `database_user.create` rotation.
