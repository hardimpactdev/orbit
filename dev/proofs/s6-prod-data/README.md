# Slice 6 prod-data proof

Proves on a fan-out clone (`omega-sabre-1`, reusing `s6n-services` and `app-prod`) the in-place adoption of a services
node's data layer:

1. Read-only live inventory (`POST /nodes/s6n-services/data/inspect`).
2. Refusal of a database container bound to `0.0.0.0` (`database.public_bind_refused`).
3. In-place adoption (`POST /nodes/s6n-services/data/adopt`) of:
   - `services-postgres` (PostgreSQL 18 on port 5434, bound only on WG + LAN, with `hauzer`, `mealou`, `device-catalog`,
     `device-catalog-reader`, `mealou-food-catalog`, `powersync-storage-hauzer`, `powersync-storage-mealou`, and extra
     replication/reader users `ps_hauzer`, `ps_mealou`, `hauzer_device_catalog_reader`).
   - `services-valkey` (Valkey 8.1 on port 6379, bound only on WG + LAN, with protected `default` and ACL users
     `hauzer-prod-valkey`, `mealou-prod-valkey`, `horizon-new-dawn-prod-valkey`).
   - Live Docker (`powersync-hauzer`, `powersync-mealou`) and systemd (`mealou-import`) Processes on their current
     runtime.
   - Live systemd timers (a minute schedule plus 02:30 food import, 04:00 EPREL, and 03:17 PowerSync compaction) handed
     off to Omega Schedules while disabling the old timers in the same step.
4. Continuous persistent PostgreSQL client and Valkey queue producer/consumer (`RPUSH`/`BLPOP`) running across adoption,
   idempotent re-adoption, and rollback with zero errors, unchanged server start times, and unchanged PIDs.
5. Encrypted passwords in SQLite (`orbit.db`), `database:tables`, `database:query`, and `process:logs` on adopted
   resources.
6. Idempotent repeat (`POST /nodes/s6n-services/data/adopt` a second time answers `changed: false`).
7. `instance:node-service:attach`, `list`, duplicate attach, key conflict, Process stop/destroy guards, and
   `instance:node-service:detach` (`instance.node_service_detach`) for an Instance with `powersync-hauzer`.
8. Rollback (`POST /nodes/s6n-services/data/rollback`): re-enables the old timers and forgets Omega records without
   restarting any database server or Process, with zero missed or doubled minute ticks across the entire run.
