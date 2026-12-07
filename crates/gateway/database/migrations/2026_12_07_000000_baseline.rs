//! The Gateway schema as the nine rusqlite migrations and the Instance attachment tables left it, with an Instance's `.env` values
//! moved from `instances.environment` to one `instance_environment` row per key. Migrations after
//! this one only add tables and columns, so the previous binary still runs on the current file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE nodes (
        name       TEXT PRIMARY KEY,
        host       TEXT NOT NULL,
        version    TEXT,
        last_seen  TEXT,
        created_at TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE operations (
        id          TEXT PRIMARY KEY,
        node        TEXT NOT NULL,
        kind        TEXT NOT NULL,
        params      TEXT NOT NULL,
        status      TEXT NOT NULL,
        result      TEXT,
        error       TEXT,
        created_at  TEXT NOT NULL,
        finished_at TEXT
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX operations_node ON operations (node, created_at)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE node_roles (
        node       TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        role       TEXT NOT NULL,
        status     TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (node, role)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX operations_status ON operations (status)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE projects (
        id                  INTEGER PRIMARY KEY,
        name                TEXT NOT NULL,
        slug                TEXT NOT NULL UNIQUE,
        code                TEXT NOT NULL UNIQUE,
        type                TEXT NOT NULL,
        repository_url      TEXT,
        repository_identity TEXT UNIQUE,
        source_access       TEXT NOT NULL,
        default_branch      TEXT,
        root                TEXT,
        node                TEXT UNIQUE REFERENCES nodes (name) ON DELETE SET NULL,
        created_at          TEXT NOT NULL,
        updated_at          TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE project_processes (
        id           TEXT PRIMARY KEY,
        project_id   INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name         TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec         TEXT NOT NULL,
        created_at   TEXT NOT NULL,
        updated_at   TEXT NOT NULL,
        UNIQUE (project_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE instances (
        id                 INTEGER PRIMARY KEY AUTOINCREMENT,
        project_id         INTEGER NOT NULL REFERENCES projects (id),
        node               TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        name               TEXT NOT NULL,
        branch             TEXT,
        root               TEXT,
        domain             TEXT,
        status             TEXT NOT NULL,
        container          TEXT,
        address            TEXT,
        starting_commit    TEXT,
        source_instance_id INTEGER REFERENCES instances (id),
        seed_snapshot      TEXT,
        seed_commit        TEXT,
        created_at         TEXT NOT NULL,
        updated_at         TEXT NOT NULL,
        UNIQUE (project_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE instance_environment (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        key         TEXT NOT NULL,
        value       TEXT NOT NULL,
        PRIMARY KEY (instance_id, key)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX instances_node ON instances (node)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE project_setup_steps (
        project_id      INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position        INTEGER NOT NULL,
        name            TEXT NOT NULL,
        command         TEXT NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        PRIMARY KEY (project_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE routes (
        id          INTEGER PRIMARY KEY,
        domain      TEXT NOT NULL UNIQUE,
        publication TEXT NOT NULL,
        node        TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        instance_id INTEGER,
        web_root    TEXT,
        upstream    TEXT,
        status      TEXT NOT NULL,
        created_at  TEXT NOT NULL,
        updated_at  TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX routes_node ON routes (node, domain)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE database_servers (
        id         INTEGER PRIMARY KEY,
        slug       TEXT NOT NULL UNIQUE,
        driver     TEXT NOT NULL,
        node       TEXT NOT NULL UNIQUE REFERENCES nodes (name) ON DELETE CASCADE,
        tag        TEXT NOT NULL,
        port       INTEGER NOT NULL,
        status     TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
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
        UNIQUE (server_id, database)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE database_users (
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        username      TEXT NOT NULL,
        password      TEXT NOT NULL,
        read_only     INTEGER NOT NULL,
        replication   INTEGER NOT NULL,
        created_at    TEXT NOT NULL,
        PRIMARY KEY (connection_id, username)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE websocket_registry (
        id       INTEGER PRIMARY KEY CHECK (id = 1),
        epoch    TEXT NOT NULL,
        revision INTEGER NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "INSERT INTO websocket_registry VALUES (1, lower(hex(randomblob(16))), 1)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE websocket_apps (
        id                    INTEGER PRIMARY KEY,
        name                  TEXT NOT NULL UNIQUE,
        app_id                TEXT NOT NULL UNIQUE,
        key                   TEXT NOT NULL UNIQUE,
        secret                TEXT NOT NULL,
        credential_generation INTEGER NOT NULL,
        created_at            TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE processes (
        id                 INTEGER PRIMARY KEY AUTOINCREMENT,
        node               TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        instance_id        INTEGER REFERENCES instances (id) ON DELETE CASCADE,
        project_process_id TEXT REFERENCES project_processes (id) ON DELETE SET NULL,
        name               TEXT NOT NULL,
        runtime            TEXT NOT NULL,
        spec               TEXT NOT NULL,
        desired_state      TEXT NOT NULL,
        status             TEXT NOT NULL,
        runtime_status     TEXT,
        created_at         TEXT NOT NULL,
        updated_at         TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE UNIQUE INDEX processes_node_name ON processes (node, name) WHERE instance_id IS NULL",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE UNIQUE INDEX processes_instance_name ON processes (instance_id, name)
        WHERE instance_id IS NOT NULL",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE database_connection_targets (
        instance_id            INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        prefix                 TEXT NOT NULL,
        database_connection_id INTEGER NOT NULL REFERENCES database_connections (id),
        created_at             TEXT NOT NULL,
        updated_at             TEXT NOT NULL,
        PRIMARY KEY (instance_id, prefix)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX database_connection_targets_connection ON database_connection_targets (database_connection_id)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE websocket_app_targets (
        instance_id      INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
        websocket_app_id INTEGER NOT NULL REFERENCES websocket_apps (id),
        created_at       TEXT NOT NULL,
        updated_at       TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query("CREATE INDEX websocket_app_targets_app ON websocket_app_targets (websocket_app_id)")
        .statement()
        .await?;
    Ok(())
}
