//! SQLite state (WAL mode) and the queries the Gateway runs.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use uuid::Uuid;

pub mod databases;
pub mod instances;
pub mod processes;
pub mod projects;
pub mod routes;
pub mod websockets;

/// Migrations run in order; `PRAGMA user_version` records how many have run. Only append.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE nodes (
        name      TEXT PRIMARY KEY,
        version   TEXT NOT NULL,
        last_seen TEXT NOT NULL
    );
    CREATE TABLE operations (
        id          TEXT PRIMARY KEY,
        node        TEXT NOT NULL,
        kind        TEXT NOT NULL,
        params      TEXT NOT NULL,
        status      TEXT NOT NULL,
        result      TEXT,
        error       TEXT,
        created_at  TEXT NOT NULL,
        finished_at TEXT
    );
    CREATE INDEX operations_node ON operations (node, created_at);",
    // Nodes join through node:add (host, created_at); version and last_seen stay null until
    // the first heartbeat. Skeleton nodes joined by heartbeat alone, so they are dropped.
    "DROP TABLE nodes;
    CREATE TABLE nodes (
        name       TEXT PRIMARY KEY,
        host       TEXT NOT NULL,
        version    TEXT,
        last_seen  TEXT,
        created_at TEXT NOT NULL
    );
    CREATE TABLE node_roles (
        node       TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        role       TEXT NOT NULL,
        status     TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (node, role)
    );
    CREATE INDEX operations_status ON operations (status);",
    // Projects (found by slug) and their process definitions. A generic Project may name the
    // node it is about; removing that node clears it.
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
    );
    CREATE TABLE process_definitions (
        id           TEXT PRIMARY KEY,
        project_id   INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name         TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec         TEXT NOT NULL,
        created_at   TEXT NOT NULL,
        updated_at   TEXT NOT NULL,
        UNIQUE (project_id, name)
    );",
    // Records that say which process every new Instance of a Project gets are Project processes.
    "ALTER TABLE process_definitions RENAME TO project_processes;",
    // Instances: a Project's containers on an app-dev node. The default is the Project's seed; every other Instance
    // is a copy of it. Ids are never reused: a container, Route or database names its Instance by id. A Project
    // with Instances cannot go; a removed node takes its Instances' records with it.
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
        environment        TEXT NOT NULL,
        created_at         TEXT NOT NULL,
        updated_at         TEXT NOT NULL,
        UNIQUE (project_id, name)
    );
    CREATE INDEX instances_node ON instances (node);
    CREATE TABLE project_setup_steps (
        project_id      INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position        INTEGER NOT NULL,
        name            TEXT NOT NULL,
        command         TEXT NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        PRIMARY KEY (project_id, name)
    );",
    // Routes: a domain one node's Caddy serves. An app Route names its Instance (the instance
    // family keeps Instances); a custom proxy names an upstream URL.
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
    );
    CREATE INDEX routes_node ON routes (node, domain);",
    // Database servers (one per database node), their databases and users.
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
    );
    CREATE TABLE database_connections (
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
    );
    CREATE TABLE database_users (
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        username      TEXT NOT NULL,
        password      TEXT NOT NULL,
        read_only     INTEGER NOT NULL,
        replication   INTEGER NOT NULL,
        created_at    TEXT NOT NULL,
        PRIMARY KEY (connection_id, username)
    );",
    // WebSocket apps and the registry revision Reverb follows.
    "CREATE TABLE websocket_registry (
        id       INTEGER PRIMARY KEY CHECK (id = 1),
        epoch    TEXT NOT NULL,
        revision INTEGER NOT NULL
    );
    INSERT INTO websocket_registry VALUES (1, lower(hex(randomblob(16))), 1);
    CREATE TABLE websocket_apps (
        id                    INTEGER PRIMARY KEY,
        name                  TEXT NOT NULL UNIQUE,
        app_id                TEXT NOT NULL UNIQUE,
        key                   TEXT NOT NULL UNIQUE,
        secret                TEXT NOT NULL,
        credential_generation INTEGER NOT NULL,
        created_at            TEXT NOT NULL
    );",
    // Processes: running units on a node, owned by an Instance or (instance_id null) by the
    // node itself. A removed node or Instance takes its Process records with it.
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
    );
    CREATE UNIQUE INDEX processes_node_name ON processes (node, name) WHERE instance_id IS NULL;
    CREATE UNIQUE INDEX processes_instance_name ON processes (instance_id, name)
        WHERE instance_id IS NOT NULL;",
    // What an Instance attaches (Orbit's `database_connection_targets` and `websocket_app_targets`): a database under a
    // key prefix, and at most one websocket app. A destroyed Instance takes its attachments along; an attached database
    // or app cannot go.
    "CREATE TABLE database_connection_targets (
        instance_id            INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        prefix                 TEXT NOT NULL,
        database_connection_id INTEGER NOT NULL REFERENCES database_connections (id),
        created_at             TEXT NOT NULL,
        updated_at             TEXT NOT NULL,
        PRIMARY KEY (instance_id, prefix)
    );
    CREATE INDEX database_connection_targets_connection ON database_connection_targets (database_connection_id);
    CREATE TABLE websocket_app_targets (
        instance_id      INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
        websocket_app_id INTEGER NOT NULL REFERENCES websocket_apps (id),
        created_at       TEXT NOT NULL,
        updated_at       TEXT NOT NULL
    );
    CREATE INDEX websocket_app_targets_app ON websocket_app_targets (websocket_app_id);",
];

pub fn open(path: &str) -> rusqlite::Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    migrate(&mut conn)?;
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let done: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
        tracing::info!(migration = i + 1, "applied migration");
    }
    Ok(())
}

pub fn ping(conn: &Connection) -> rusqlite::Result<()> {
    conn.query_row("SELECT 1", [], |_| Ok(()))
}

// ---- nodes ----

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    pub name: String,
    pub host: String,
    pub version: Option<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub roles: Vec<Role>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Role {
    pub role: String,
    /// `pending` (being added), `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
}

/// Records a new node with its roles as `pending`. Returns false when the name is taken.
pub fn insert_node(
    conn: &Connection,
    name: &str,
    host: &str,
    roles: &[String],
    now: DateTime<Utc>,
) -> rusqlite::Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let added = tx.execute(
        "INSERT INTO nodes (name, host, created_at) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
        params![name, host, now],
    )?;
    if added == 0 {
        return Ok(false);
    }
    for role in roles {
        tx.execute(
            "INSERT INTO node_roles (node, role, status, created_at) VALUES (?1, ?2, 'pending', ?3)",
            params![name, role, now],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// Stores a heartbeat for a known node. Returns false when the Gateway does not know the node.
pub fn record_heartbeat(
    conn: &Connection,
    name: &str,
    version: &str,
    seen: DateTime<Utc>,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE nodes SET version = ?2, last_seen = ?3 WHERE name = ?1",
        params![name, version, seen],
    )?;
    Ok(n > 0)
}

fn node_row(r: &rusqlite::Row) -> rusqlite::Result<Node> {
    Ok(Node {
        name: r.get(0)?,
        host: r.get(1)?,
        version: r.get(2)?,
        last_seen: r.get(3)?,
        created_at: r.get(4)?,
        roles: Vec::new(),
    })
}

pub fn get_node(conn: &Connection, name: &str) -> rusqlite::Result<Option<Node>> {
    let node = conn
        .query_row(
            "SELECT name, host, version, last_seen, created_at FROM nodes WHERE name = ?1",
            [name],
            node_row,
        )
        .optional()?;
    match node {
        Some(mut n) => {
            n.roles = list_roles(conn, name)?;
            Ok(Some(n))
        }
        None => Ok(None),
    }
}

/// Nodes ordered by name, starting after `after`.
pub fn list_nodes(
    conn: &Connection,
    after: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<Node>> {
    let mut stmt = conn.prepare(
        "SELECT name, host, version, last_seen, created_at FROM nodes
         WHERE ?1 IS NULL OR name > ?1 ORDER BY name LIMIT ?2",
    )?;
    let mut nodes = stmt
        .query_map(params![after, limit as i64], node_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for n in &mut nodes {
        n.roles = list_roles(conn, &n.name)?;
    }
    Ok(nodes)
}

/// (total, seen since `online_since`).
pub fn node_counts(conn: &Connection, online_since: DateTime<Utc>) -> rusqlite::Result<(i64, i64)> {
    conn.query_row(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE last_seen >= ?1) FROM nodes",
        [online_since],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// Deletes a node and (by cascade) its roles.
pub fn delete_node(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    Ok(conn.execute("DELETE FROM nodes WHERE name = ?1", [name])? > 0)
}

// ---- roles ----

pub fn list_roles(conn: &Connection, node: &str) -> rusqlite::Result<Vec<Role>> {
    let mut stmt = conn
        .prepare("SELECT role, status, created_at FROM node_roles WHERE node = ?1 ORDER BY role")?;
    stmt.query_map([node], |r| {
        Ok(Role {
            role: r.get(0)?,
            status: r.get(1)?,
            created_at: r.get(2)?,
        })
    })?
    .collect()
}

pub fn get_role(conn: &Connection, node: &str, role: &str) -> rusqlite::Result<Option<Role>> {
    conn.query_row(
        "SELECT role, status, created_at FROM node_roles WHERE node = ?1 AND role = ?2",
        [node, role],
        |r| {
            Ok(Role {
                role: r.get(0)?,
                status: r.get(1)?,
                created_at: r.get(2)?,
            })
        },
    )
    .optional()
}

/// Inserts the role or updates its status. A no-op when the node is gone.
pub fn set_role(
    conn: &Connection,
    node: &str,
    role: &str,
    status: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO node_roles (node, role, status, created_at)
         SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM nodes WHERE name = ?1)
         ON CONFLICT (node, role) DO UPDATE SET status = excluded.status",
        params![node, role, status, now],
    )?;
    Ok(())
}

pub fn delete_role(conn: &Connection, node: &str, role: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM node_roles WHERE node = ?1 AND role = ?2",
        [node, role],
    )?;
    Ok(())
}

// ---- operations ----

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Succeeded,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "running" => Some(Status::Running),
            "succeeded" => Some(Status::Succeeded),
            "failed" => Some(Status::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Operation {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub input: serde_json::Value,
    pub status: Status,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

pub fn insert_operation(conn: &Connection, op: &Operation) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO operations (id, node, kind, params, status, result, error, created_at, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            op.id.to_string(),
            op.node,
            op.kind,
            op.input.to_string(),
            op.status.as_str(),
            op.result.as_ref().map(|v| v.to_string()),
            op.error,
            op.created_at,
            op.finished_at,
        ],
    )?;
    Ok(())
}

pub fn finish_operation(conn: &Connection, op: &Operation) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE operations SET status = ?2, result = ?3, error = ?4, finished_at = ?5 WHERE id = ?1",
        params![
            op.id.to_string(),
            op.status.as_str(),
            op.result.as_ref().map(|v| v.to_string()),
            op.error,
            op.finished_at,
        ],
    )?;
    Ok(())
}

const OPERATION_COLUMNS: &str =
    "rowid, id, node, kind, params, status, result, error, created_at, finished_at";

/// Returns (rowid, operation); the rowid orders operations and backs list cursors.
fn operation_row(r: &rusqlite::Row) -> rusqlite::Result<(i64, Operation)> {
    let json = |s: String| serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s));
    let id: String = r.get(1)?;
    Ok((
        r.get(0)?,
        Operation {
            id: id.parse().unwrap_or_default(),
            node: r.get(2)?,
            kind: r.get(3)?,
            input: json(r.get(4)?),
            status: Status::parse(&r.get::<_, String>(5)?).unwrap_or(Status::Failed),
            result: r.get::<_, Option<String>>(6)?.map(json),
            error: r.get(7)?,
            created_at: r.get(8)?,
            finished_at: r.get(9)?,
        },
    ))
}

pub fn get_operation(conn: &Connection, id: Uuid) -> rusqlite::Result<Option<Operation>> {
    conn.query_row(
        &format!("SELECT {OPERATION_COLUMNS} FROM operations WHERE id = ?1"),
        [id.to_string()],
        operation_row,
    )
    .optional()
    .map(|o| o.map(|(_, op)| op))
}

#[derive(Debug, Default)]
pub struct OperationFilter<'a> {
    pub node: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub status: Option<Status>,
    /// Only operations older than this rowid (the list cursor).
    pub before: Option<i64>,
}

/// Newest first.
pub fn list_operations(
    conn: &Connection,
    f: &OperationFilter,
    limit: usize,
) -> rusqlite::Result<Vec<(i64, Operation)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {OPERATION_COLUMNS} FROM operations
         WHERE (?1 IS NULL OR node = ?1) AND (?2 IS NULL OR kind = ?2)
           AND (?3 IS NULL OR status = ?3) AND (?4 IS NULL OR rowid < ?4)
         ORDER BY rowid DESC LIMIT ?5"
    ))?;
    stmt.query_map(
        params![
            f.node,
            f.kind,
            f.status.map(Status::as_str),
            f.before,
            limit as i64
        ],
        operation_row,
    )?
    .collect()
}

pub fn running_operations(conn: &Connection) -> rusqlite::Result<Vec<Operation>> {
    list_operations(
        conn,
        &OperationFilter {
            status: Some(Status::Running),
            ..Default::default()
        },
        10_000,
    )
    .map(|ops| ops.into_iter().map(|(_, op)| op).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_skeleton_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO nodes VALUES ('old', '0.1.0', ?1)",
            [Utc::now()],
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        assert!(get_node(&conn, "old").unwrap().is_none());
        assert!(insert_node(&conn, "new", "h", &[], Utc::now()).unwrap());
    }

    #[test]
    fn renames_project_process_table_and_keeps_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..3] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 3).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'Orbit', 'orbit', 'orb', 'generic', 'none', 't', 't');
             INSERT INTO process_definitions VALUES ('p1', 1, 'web', '[]', '{}', 't', 't');",
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let name: String = conn
            .query_row(
                "SELECT name FROM project_processes WHERE id = 'p1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name, "web");
        let old: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE '%process_definitions%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, 0);
    }

    #[test]
    fn heartbeat_only_updates_known_nodes() {
        let conn = open(":memory:").unwrap();
        assert!(!record_heartbeat(&conn, "ghost", "0.1.0", Utc::now()).unwrap());
        assert!(get_node(&conn, "ghost").unwrap().is_none());
        assert!(insert_node(&conn, "a", "h", &["database".into()], Utc::now()).unwrap());
        assert!(!insert_node(&conn, "a", "h", &[], Utc::now()).unwrap());
        assert!(record_heartbeat(&conn, "a", "0.1.0", Utc::now()).unwrap());
        let n = get_node(&conn, "a").unwrap().unwrap();
        assert!(n.last_seen.is_some());
        assert_eq!(n.roles[0].status, "pending");
        assert!(delete_node(&conn, "a").unwrap());
        assert!(list_roles(&conn, "a").unwrap().is_empty());
    }
}
