//! Slice 6 prod-data adoption and Node service targets:
//!
//! - `nodes.lan_ip`: optional private IPv4 address for same-data-centre LAN traffic.
//! - `database_servers`: allows multiple servers per node (e.g. `services-postgres` and `services-valkey` on one node,
//!   unique per `(node, port)`), plus `lan_address`, `container_name`, `adopted` and `default_open`.
//! - `database_connections`: drops `UNIQUE (server_id, database)` so Valkey ACL connections and PostgreSQL alias
//!   connections can share a server, and adds `lan_host`, `acl_rules` and `adopted`.
//! - `processes`: adds `runtime_unit` (the existing Docker container or systemd unit of an adopted Process) and
//!   `adopted`.
//! - `schedules`: allows Node Schedules (`instance_id` nullable, `node` set) alongside Instance Schedules, plus
//!   `working_directory`, `user` and `replaced_timer` (the old timer disabled at adoption so rollback can restore it).
//! - `instance_node_service_targets`: explicit TCP Node Process attachments (`instance:node-service:*`).

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("PRAGMA defer_foreign_keys = ON")
        .statement()
        .await?;

    // 1. Node LAN IP.
    tx.query("ALTER TABLE nodes ADD COLUMN lan_ip TEXT")
        .statement()
        .await?;

    // 2. database_servers: multiple servers per node (unique by node + port), plus adoption fields.
    for statement in [
        "CREATE TABLE database_servers_new (
            id             INTEGER PRIMARY KEY,
            slug           TEXT NOT NULL UNIQUE,
            driver         TEXT NOT NULL,
            node           TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            tag            TEXT NOT NULL,
            port           INTEGER NOT NULL,
            status         TEXT NOT NULL,
            created_at     TEXT NOT NULL,
            updated_at     TEXT NOT NULL,
            root_password  TEXT,
            address        TEXT,
            bridge_address TEXT,
            lan_address    TEXT,
            container_name TEXT,
            adopted        INTEGER NOT NULL DEFAULT 0,
            default_open   INTEGER NOT NULL DEFAULT 0,
            UNIQUE (node, port)
        )",
        "INSERT INTO database_servers_new
            (id, slug, driver, node, tag, port, status, created_at, updated_at, root_password, address, bridge_address)
         SELECT id, slug, driver, node, tag, port, status, created_at, updated_at, root_password, address, bridge_address
         FROM database_servers",
        "DROP TABLE database_servers",
        "ALTER TABLE database_servers_new RENAME TO database_servers",
        "CREATE INDEX database_servers_node ON database_servers (node)",
    ] {
        tx.query(statement).statement().await?;
    }

    // 3. database_connections: drop UNIQUE (server_id, database) for Valkey ACLs & Postgres aliases; add adoption fields.
    for statement in [
        "CREATE TABLE database_connections_new (
            id                INTEGER PRIMARY KEY,
            slug              TEXT NOT NULL UNIQUE,
            driver            TEXT NOT NULL,
            server_id         INTEGER NOT NULL REFERENCES database_servers (id) ON DELETE CASCADE,
            owner_instance_id INTEGER,
            database          TEXT NOT NULL,
            locale            TEXT,
            username          TEXT NOT NULL,
            password          TEXT NOT NULL,
            status            TEXT NOT NULL,
            created_at        TEXT NOT NULL,
            updated_at        TEXT NOT NULL,
            lan_host          TEXT,
            acl_rules         TEXT,
            adopted           INTEGER NOT NULL DEFAULT 0
        )",
        "INSERT INTO database_connections_new
            (id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at)
         SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at
         FROM database_connections",
        "DROP TABLE database_connections",
        "ALTER TABLE database_connections_new RENAME TO database_connections",
        "CREATE INDEX database_connections_server ON database_connections (server_id)",
    ] {
        tx.query(statement).statement().await?;
    }

    // 4. processes: adopted runtime_unit and adopted flag.
    tx.query("ALTER TABLE processes ADD COLUMN runtime_unit TEXT")
        .statement()
        .await?;
    tx.query("ALTER TABLE processes ADD COLUMN adopted INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;

    // 5. schedules: nullable instance_id + node target + working_directory, user, replaced_timer.
    for statement in [
        "CREATE TABLE schedules_new (
            id                  TEXT PRIMARY KEY,
            instance_id         INTEGER REFERENCES instances (id) ON DELETE CASCADE,
            node                TEXT REFERENCES nodes (name) ON DELETE CASCADE,
            project_schedule_id TEXT REFERENCES project_schedules (id) ON DELETE SET NULL,
            name                TEXT NOT NULL,
            calendar            TEXT NOT NULL,
            command             TEXT NOT NULL,
            timeout_seconds     INTEGER NOT NULL,
            desired_timer_state TEXT NOT NULL,
            status              TEXT NOT NULL,
            failed_step         TEXT,
            error_code          TEXT,
            created_at          TEXT NOT NULL,
            updated_at          TEXT NOT NULL,
            last_run_at         TEXT,
            last_run_status     TEXT,
            last_run_exit_code  INTEGER,
            timer_state         TEXT,
            working_directory   TEXT,
            user                TEXT,
            replaced_timer      TEXT,
            CHECK ((instance_id IS NOT NULL AND node IS NULL) OR (instance_id IS NULL AND node IS NOT NULL))
        )",
        "INSERT INTO schedules_new
            (id, instance_id, project_schedule_id, name, calendar, command, timeout_seconds, desired_timer_state,
             status, failed_step, error_code, created_at, updated_at, last_run_at, last_run_status, last_run_exit_code,
             timer_state)
         SELECT id, instance_id, project_schedule_id, name, calendar, command, timeout_seconds, desired_timer_state,
                status, failed_step, error_code, created_at, updated_at, last_run_at, last_run_status,
                last_run_exit_code, timer_state
         FROM schedules",
        "DROP TABLE schedules",
        "ALTER TABLE schedules_new RENAME TO schedules",
        "CREATE UNIQUE INDEX schedules_instance_name ON schedules (instance_id, name) WHERE instance_id IS NOT NULL",
        "CREATE UNIQUE INDEX schedules_node_name ON schedules (node, name) WHERE instance_id IS NULL",
    ] {
        tx.query(statement).statement().await?;
    }

    // 6. Instance Node service targets (`instance:node-service:*`).
    for statement in [
        "CREATE TABLE instance_node_service_targets (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            instance_id  INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            node         TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            process_id   INTEGER NOT NULL REFERENCES processes (id),
            protocol     TEXT NOT NULL DEFAULT 'tcp',
            port         INTEGER NOT NULL,
            host_env_key TEXT NOT NULL,
            port_env_key TEXT NOT NULL,
            created_at   TEXT NOT NULL,
            updated_at   TEXT NOT NULL
        )",
        "CREATE INDEX instance_node_service_targets_instance ON instance_node_service_targets (instance_id, id)",
        "CREATE INDEX instance_node_service_targets_process ON instance_node_service_targets (process_id)",
    ] {
        tx.query(statement).statement().await?;
    }

    Ok(())
}
