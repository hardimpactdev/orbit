//! Supports PostgreSQL, MySQL and Valkey servers on the same database node and Valkey ACL users:
//! - `database_servers`: replaces `UNIQUE (node)` with `UNIQUE (node, port)` so one node can run
//!   PostgreSQL, MySQL and Valkey servers on distinct ports, and adds `default_open` for Valkey's
//!   `default` user state.
//! - `database_connections`: adds `acl_rules` for Valkey ACL connections and replaces
//!   `UNIQUE (server_id, database)` with partial unique indexes so SQL connections stay unique per
//!   `(server_id, database)` while Valkey connections (which may share DB index `0`) stay unique
//!   per `(server_id, username)`.
//!
//! Because foreign keys are enabled inside the migration transaction, child tables are copied to
//! temporary tables, dropped child-before-parent, recreated, repopulated parent-before-child with
//! identical IDs, and the node-removal triggers on `database_servers` are restored.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TEMP TABLE _mig_db_targets AS SELECT * FROM database_connection_targets",
        "CREATE TEMP TABLE _mig_db_users AS SELECT * FROM database_users",
        "CREATE TEMP TABLE _mig_db_connections AS SELECT * FROM database_connections",
        "CREATE TEMP TABLE _mig_db_servers AS SELECT * FROM database_servers",
        "DROP TABLE database_connection_targets",
        "DROP TABLE database_users",
        "DROP TABLE database_connections",
        "DROP TABLE database_servers",
        "CREATE TABLE database_servers (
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
            default_open   INTEGER NOT NULL DEFAULT 0,
            UNIQUE (node, port)
        )",
        "CREATE TABLE database_connections (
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
            create_attempt    TEXT,
            acl_rules         TEXT
        )",
        "CREATE UNIQUE INDEX database_connections_sql_database
            ON database_connections (server_id, database)
            WHERE driver <> 'redis'",
        "CREATE UNIQUE INDEX database_connections_redis_username
            ON database_connections (server_id, username)
            WHERE driver = 'redis'",
        "CREATE TABLE database_users (
            connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
            username      TEXT NOT NULL,
            password      TEXT NOT NULL,
            read_only     INTEGER NOT NULL,
            replication   INTEGER NOT NULL,
            created_at    TEXT NOT NULL,
            PRIMARY KEY (connection_id, username)
        )",
        "CREATE TABLE database_connection_targets (
            instance_id            INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            prefix                 TEXT NOT NULL,
            database_connection_id INTEGER NOT NULL REFERENCES database_connections (id),
            created_at             TEXT NOT NULL,
            updated_at             TEXT NOT NULL,
            PRIMARY KEY (instance_id, prefix)
        )",
        "CREATE INDEX database_connection_targets_connection
            ON database_connection_targets (database_connection_id)",
        "INSERT INTO database_servers
            (id, slug, driver, node, tag, port, status, created_at, updated_at, root_password, address, bridge_address, default_open)
         SELECT id, slug, driver, node, tag, port, status, created_at, updated_at, root_password, address, bridge_address, 0
         FROM _mig_db_servers",
        "INSERT INTO database_connections
            (id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, create_attempt, acl_rules)
         SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, create_attempt, NULL
         FROM _mig_db_connections",
        "INSERT INTO database_users
            (connection_id, username, password, read_only, replication, created_at)
         SELECT connection_id, username, password, read_only, replication, created_at
         FROM _mig_db_users",
        "INSERT INTO database_connection_targets
            (instance_id, prefix, database_connection_id, created_at, updated_at)
         SELECT instance_id, prefix, database_connection_id, created_at, updated_at
         FROM _mig_db_targets",
        "CREATE TRIGGER database_servers_insert_removing_node BEFORE INSERT ON database_servers
         WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
         BEGIN SELECT RAISE(ABORT, 'node.removing'); END",
        "CREATE TRIGGER database_servers_update_removing_node BEFORE UPDATE OF node ON database_servers
         WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
         BEGIN SELECT RAISE(ABORT, 'node.removing'); END",
        "DROP TABLE _mig_db_targets",
        "DROP TABLE _mig_db_users",
        "DROP TABLE _mig_db_connections",
        "DROP TABLE _mig_db_servers",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
