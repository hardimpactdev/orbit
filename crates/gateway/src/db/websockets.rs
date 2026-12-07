//! WebSocket apps and the registry Reverb loads them from: one epoch and a revision that
//! every app change advances (Orbit's `websocket_registry` and `websocket_apps`).

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

/// Orbit's limit on apps in one registry.
pub const APP_LIMIT: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct App {
    pub id: i64,
    pub name: String,
    pub app_id: String,
    pub key: String,
    #[serde(skip)]
    pub secret: String,
    pub credential_generation: i64,
    pub created_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, name, app_id, key, secret, credential_generation, created_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<App> {
    Ok(App {
        id: r.get(0)?,
        name: r.get(1)?,
        app_id: r.get(2)?,
        key: r.get(3)?,
        secret: r.get(4)?,
        credential_generation: r.get(5)?,
        created_at: r.get(6)?,
    })
}

/// The registry version: epoch and revision.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub epoch: String,
    pub revision: i64,
}

pub fn version(conn: &Connection) -> rusqlite::Result<Version> {
    conn.query_row(
        "SELECT epoch, revision FROM websocket_registry WHERE id = 1",
        [],
        |r| {
            Ok(Version {
                epoch: r.get(0)?,
                revision: r.get(1)?,
            })
        },
    )
}

#[derive(Debug, PartialEq)]
pub enum CreateRefused {
    NameTaken,
    Limit,
}

/// Stores an app and advances the registry revision, in one transaction.
pub fn create(
    conn: &Connection,
    name: &str,
    app_id: &str,
    key: &str,
    secret: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<Result<Version, CreateRefused>> {
    let tx = conn.unchecked_transaction()?;
    if get(&tx, name)?.is_some() {
        return Ok(Err(CreateRefused::NameTaken));
    }
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM websocket_apps", [], |r| r.get(0))?;
    if count >= APP_LIMIT {
        return Ok(Err(CreateRefused::Limit));
    }
    tx.execute(
        "INSERT INTO websocket_apps (name, app_id, key, secret, credential_generation, created_at)
         VALUES (?1, ?2, ?3, ?4, 1, ?5)",
        params![name, app_id, key, secret, now],
    )?;
    let v = advance(&tx)?;
    tx.commit()?;
    Ok(Ok(v))
}

/// Deletes an app and advances the registry revision. Returns None when the app is gone.
pub fn delete(conn: &Connection, name: &str) -> rusqlite::Result<Option<Version>> {
    let tx = conn.unchecked_transaction()?;
    if tx.execute("DELETE FROM websocket_apps WHERE name = ?1", [name])? == 0 {
        return Ok(None);
    }
    let v = advance(&tx)?;
    tx.commit()?;
    Ok(Some(v))
}

fn advance(conn: &Connection) -> rusqlite::Result<Version> {
    conn.execute(
        "UPDATE websocket_registry SET revision = revision + 1 WHERE id = 1",
        [],
    )?;
    version(conn)
}

pub fn get(conn: &Connection, name: &str) -> rusqlite::Result<Option<App>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM websocket_apps WHERE name = ?1"),
        [name],
        row,
    )
    .optional()
}

/// Apps by name, after `after`.
pub fn list(conn: &Connection, after: Option<&str>, limit: usize) -> rusqlite::Result<Vec<App>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM websocket_apps WHERE ?1 IS NULL OR name > ?1 ORDER BY name LIMIT ?2"
    ))?;
    stmt.query_map(params![after, limit as i64], row)?.collect()
}

/// The Instances that attach an app. The instance family records attachments
/// (instance:websocket:add); until it does, none exist.
pub fn attached_instance_ids(_conn: &Connection, _app: i64) -> rusqlite::Result<Vec<i64>> {
    Ok(Vec::new())
}

/// The whole registry as Reverb loads it, with secrets (Orbit's `WebSocketRegistry::snapshot`).
pub fn snapshot(conn: &Connection) -> rusqlite::Result<Value> {
    let tx = conn.unchecked_transaction()?;
    let v = version(&tx)?;
    let mut stmt = tx.prepare(&format!(
        "SELECT {COLUMNS} FROM websocket_apps ORDER BY app_id"
    ))?;
    let apps = stmt
        .query_map([], row)?
        .map(|a| {
            a.map(|a| {
                json!({
                    "app_id": a.app_id, "key": a.key, "secret": a.secret,
                    "credential_generation": a.credential_generation,
                    "allowed_origins": ["*"], "ping_interval": 60, "activity_timeout": 30,
                    "max_message_size": 10000, "max_connections": null,
                    "accept_client_events_from": "members", "rate_limiting": null, "options": {},
                })
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"schema_version": 1, "epoch": v.epoch, "revision": v.revision, "apps": apps}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn changes_advance_the_revision_and_the_snapshot_holds_secrets() {
        let conn = db::open(":memory:").unwrap();
        let start = version(&conn).unwrap();
        assert_eq!(start.revision, 1);
        assert_eq!(start.epoch.len(), 32);
        let v = create(&conn, "app", "id1", "key1", "sec1", Utc::now())
            .unwrap()
            .unwrap();
        assert_eq!(v.revision, 2);
        assert_eq!(
            create(&conn, "app", "id2", "key2", "sec2", Utc::now()).unwrap(),
            Err(CreateRefused::NameTaken)
        );
        let snap = snapshot(&conn).unwrap();
        assert_eq!(snap["revision"], 2);
        assert_eq!(snap["apps"][0]["secret"], "sec1");
        assert_eq!(snap["apps"][0]["accept_client_events_from"], "members");
        assert!(
            !serde_json::to_string(&get(&conn, "app").unwrap())
                .unwrap()
                .contains("sec1")
        );
        assert_eq!(delete(&conn, "app").unwrap().unwrap().revision, 3);
        assert!(delete(&conn, "app").unwrap().is_none());
        assert_eq!(snapshot(&conn).unwrap()["apps"], json!([]));
    }
}
