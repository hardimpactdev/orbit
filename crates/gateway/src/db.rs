//! SQLite state (WAL mode) and the queries the Gateway runs.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use uuid::Uuid;

/// Migrations run in order; `PRAGMA user_version` records how many have run. Only append.
const MIGRATIONS: &[&str] = &["CREATE TABLE nodes (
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
    CREATE INDEX operations_node ON operations (node, created_at);"];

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

#[derive(Debug, Serialize)]
pub struct Node {
    pub name: String,
    pub version: String,
    pub last_seen: DateTime<Utc>,
}

pub fn upsert_node(
    conn: &Connection,
    name: &str,
    version: &str,
    seen: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO nodes (name, version, last_seen) VALUES (?1, ?2, ?3)
         ON CONFLICT (name) DO UPDATE SET version = excluded.version, last_seen = excluded.last_seen",
        params![name, version, seen],
    )?;
    Ok(())
}

pub fn list_nodes(conn: &Connection) -> rusqlite::Result<Vec<Node>> {
    let mut stmt = conn.prepare("SELECT name, version, last_seen FROM nodes ORDER BY name")?;
    stmt.query_map([], |r| {
        Ok(Node {
            name: r.get(0)?,
            version: r.get(1)?,
            last_seen: r.get(2)?,
        })
    })?
    .collect()
}

pub fn node_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM nodes WHERE name = ?1", [name], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Succeeded,
    Failed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "succeeded" => Status::Succeeded,
            "failed" => Status::Failed,
            _ => Status::Running,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Operation {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub params: serde_json::Value,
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
            op.params.to_string(),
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

pub fn get_operation(conn: &Connection, id: Uuid) -> rusqlite::Result<Option<Operation>> {
    conn.query_row(
        "SELECT id, node, kind, params, status, result, error, created_at, finished_at
         FROM operations WHERE id = ?1",
        [id.to_string()],
        |r| {
            let json = |s: String| serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s));
            Ok(Operation {
                id,
                node: r.get(1)?,
                kind: r.get(2)?,
                params: json(r.get(3)?),
                status: Status::parse(&r.get::<_, String>(4)?),
                result: r.get::<_, Option<String>>(5)?.map(json),
                error: r.get(6)?,
                created_at: r.get(7)?,
                finished_at: r.get(8)?,
            })
        },
    )
    .optional()
}
