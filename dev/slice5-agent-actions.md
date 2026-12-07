# Slice 5: agent actions for databases and websockets

The agent side and the Gateway endpoints of slice 5 are built and proven (`crates/gateway/src/api/databases*` and
`websockets.rs`; the API pages are under `docs/api/database` and `docs/api/websocket`). This page is the contract between
them.

Every action goes over `<prefix>.agent.<node>.action` as `{"id", "kind", "params"}` and answers
`{"id", "ok", "output", "error"}`. A refusal is `ok: false` with `error` = `"<code>: <message>"`. The Gateway takes
the code before the first `: ` as the Operation's `error_code`. No action answers a password or secret.

The default action timeout (30 s) fits every kind below. `database.import` stays short because the load runs on its
own thread.

## Database

The login for `database.import`, `database.read` and `database.write` is the connection's own owner login
(`username`, `password`). The agent never uses `postgres` for these. It connects to `<address>:<ORBIT_POSTGRES_PORT>`:
`address` is the node's private IPv4 address the server publishes on, which the Gateway recorded at
`database_server.create` and sends in every `database.import`, `database.read` and `database.write`. The server never
publishes on 127.0.0.1. Names follow `DatabaseStatements::NAME` (`[A-Za-z0-9_]{1,63}`). Passwords are one
line of at most 1024 bytes.

### `database_server.destroy`

- Params: `{"driver": "pgsql"}`.
- Output: `{"container", "removed", "volume", "backend": "absent"}`. `removed` is false when the container was already
  gone.
- Errors: `database.server_remove_failed`, `database.server_remove_incomplete`.
- The data volume stays, as in Orbit. A later `database_server.create` on the node finds the old cluster and sets the
  new admin password over the socket, as a SCRAM verifier, in one transaction with statement logging off, and reads
  it back before its login check (Orbit's `postgres_create.rs` guard and read-back, branch `feat/gateway-rust-migration`). The Gateway refuses with `database.server_in_use` while a connection points to
  the server, and deletes the server record on success.

### `database.import` and `database.import_read`

How the dump reaches the agent:

1. The caller uploads the dump to the Gateway, as a plain `.sql` or `.sql.gz` file (`pg_dump` plain format).
2. The Gateway streams it into the JetStream object store bucket `<prefix>-database-dumps-<node>` of the server's node
   (only that node's NATS user may read it), as object
   `<import key>.sql[.gz]`. The Gateway computes the SHA-256 while it streams.
3. The Gateway sends `database.import`. The agent streams the object through the statement splitter into one
   transaction. Nothing is held in memory or written to disk on the node. A 199 MB dump peaked at 89 MiB agent RSS.
4. After the import ends, the Gateway deletes the object.

Limits:

- A dump holds 1 byte to 4 GiB (`DUMP_MAX`). These are the stored bytes, compressed or not.
- The load, its rollback and recount included, ends within 3600 s.
- One statement is at most 256 MiB.

`database.import` params:

```json
{"import": "<32 lowercase hex>", "address": "10.0.0.5", "database": "shop", "username": "shop", "password": "…",
 "dump": {"bucket": "<prefix>-database-dumps-<node>", "name": "<import>.sql.gz", "size": 198671543, "sha256": "<64 hex>"}}
```

`database.import` output, one of:

- `{"state": "loading"}`
- `{"state": "finished", "result": {…}}` for a refusal before the load

`database.import_read` params are `{"import"}`. Its output is one of:

- `{"state": "running"}`
- `{"state": "finished", "result": {…}}`
- `{"state": "lost"}`: no agent holds the load. The Gateway fails the Operation with `database_state: unknown`.

Poll every 2 s. Results are kept for 7 days in `<state>/database-imports`, so a read after an agent restart still
finds them.

`result` follows Orbit's `DatabaseImport::outcome`:

| `outcome` | `database_state` | Operation |
| --- | --- | --- |
| `ok` | `done` | succeeded, result `{"exit_code": 0, "bytes_read", "tables"}` |
| `not_empty` | `unchanged` | `database.not_empty` (with `tables`) |
| `login_failed` | `unchanged` | `database.import_login_failed` |
| `file_refused` | `unchanged` | `database.import_file_refused` (object missing or size differs) |
| `failed` | `empty`, `partial` or `unknown` | `database.import_failed` (with `exit_code`, `bytes_read`, `tables`, `error`) |

`error` holds only a kind and a line, such as `ERROR 42P01 at line 7`, `meta command at line 3` or `read failed`.
A size or digest mismatch shows as `read failed` and is rolled back.

The splitter refuses these, and nothing of the dump runs:

- every psql meta-command except the dump's own `\restrict`/`\unrestrict` pair;
- transaction control;
- `COPY` other than `FROM stdin`;
- a client encoding other than UTF-8.

Start errors (`ok: false`): input errors, `database.import_too_large`, `database.import_login_failed` (the checks took
longer than 20 s) and `database.import_start_failed`.

### `database.read`

- Params: `{"mode", "address", "database", "username", "password", "sql"?, "table"?}`. `mode` is `query`, `tables`, `schema` or
  `describe`. `sql` is only for `query`; `table` is only for `describe`.
- Output is Orbit's `DatabaseRead::result`:
  - query: `{"columns", "rows", "row_count", "truncated"}`
  - tables: `{"tables": [...]}`
  - describe: `{"table", "columns": [{"name", "type", "nullable", "default", "primary"}]}`
  - schema: `{"tables": [{"name", "columns"}]}`
- Values are text or null. The password is replaced by `[REDACTED]` in every key and value.
- Limits: 500 rows, 64 KiB of values from the server, 11,000 bytes of rows JSON and 15,000 bytes of result JSON
  (PHP-encoded length). The statement limit is 25 s, inside a `READ ONLY` transaction that is rolled back.
- Errors:
  - `validation.failed` (empty or longer than 16,384 bytes)
  - `database.sql_multiple_statements`
  - `database.write_required`
  - `database.query_refused` (Orbit's read allowlist)
  - `database.connect_failed`
  - `database.query_failed`
  - `database.table_missing`

The SQL rules live on the agent only. The Gateway passes the SQL through and does not check it again.

### `database.write`

- Params: `{"address", "database", "username", "password", "sql"}`.
- Output: `{"row_count", "truncated": false}`. Rows never come back.
- The statement limit is 25 s.
- Errors: the same validation codes as a read (no read allowlist), `database.query_failed: ERROR <SQLSTATE>` and
  `database.write_outcome_unknown`.

### Not agent actions

- `database:update` and `database:user:list` need no agent action. Orbit records `database.update` for PostgreSQL
  without a run. Only a Valkey index change runs, and the Omega database role has no Valkey. The user list reads the
  Gateway's rows (`ListDatabaseUsersAction`).
- `database_server.close` exists in Orbit only for adopted Valkey servers (`ACL SETUSER default`). The Omega database
  role runs PostgreSQL only, so there is nothing to close. Add it with a Valkey role.

## Websocket

### `websocket.app_rotate`

The Gateway does the same as Orbit's `ChangeWebSocketRegistryAction` for `rotate`:

1. Issue `Str::random(40)` as the new secret and increment `credential_generation`.
2. Store the attached Instances' `REVERB_*` keys (they then need `env:sync`).
3. Advance the revision.
4. Send this action to each websocket node.

- Params:

  ```json
  {"snapshot": {"schema_version": 1, "epoch", "revision", "apps": [...]},
   "check": {"app_id", "key", "secret": "<new>", "previous_secret": "<old>"}}
  ```

- The snapshot must list the app with exactly the new `key` and `secret`.
- Output: `{"revision", "app_id", "rotated": true, "new_secret_status": 200, "previous_secret_status": 401}`.
- The agent publishes the snapshot, hints Reverb, and waits up to 25 s until a Pusher request signed with the new
  secret answers 200 and one signed with the previous secret does not.

### `websocket:registry:snapshot`, `websocket:runtime:boot` and `websocket:runtime:report`

The node's Caddy is Reverb's registry endpoint:

- `GET /websocket-registry` serves the snapshot from `registry_apply` or `app_rotate`.
- Caddy proxies `POST …/processes/<id>/boots` and `PUT …/processes/<id>` (after its bearer check) to the agent's
  socket `<lib>/websocket-registry/runtime.sock` (root, Caddy's group, mode 0660).

The agent applies Orbit's rules (`ReportWebSocketRuntimeAction`) against the snapshot it serves:

- 204 when the boot or report is accepted;
- 409 `websocket.boot_superseded`, `websocket.report_conflict` or `websocket.report_regressed`;
- 422 for invalid input.

Each accepted change is written to `<state>/websocket-runtime.json` and published on
`<prefix>.agent.<node>.websocket_runtime`:

```json
{"boot_id", "epoch", "applied_revision", "report_sequence", "state": "starting|serving", "error", "app_count",
 "connections", "reported_at"}
```

The Gateway subscribes to `<prefix>.agent.*.websocket_runtime` to keep its `websocket_runtimes` row. It can also pull
the same state with `websocket.runtime_read` (no params). The registry snapshot itself stays the Gateway's
(`db::websockets::snapshot`). The node never builds one.
