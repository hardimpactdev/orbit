//! Processes: running units on a node, each owned by an Instance or by the node itself.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

/// A Process record. `spec` holds environment values, which are secrets: never log it.
#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub id: i64,
    /// The node that runs the unit.
    pub node: String,
    /// The owning Instance; `None` for a Process the node itself owns.
    pub instance_id: Option<i64>,
    /// The Project process this Process was installed from.
    pub project_process_id: Option<String>,
    pub name: String,
    pub runtime: String,
    pub spec: Map<String, Value>,
    /// `running` or `stopped`: what Orbit intends.
    pub desired_state: String,
    /// `creating`, `active` or `failed`: where the record is in its life.
    pub status: String,
    /// What the agent last reported for the unit, such as `active` or `failed`.
    pub runtime_status: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The fields a create writes. The id, status and timestamps belong to the database.
#[derive(Debug, Clone, PartialEq)]
pub struct NewProcess {
    pub node: String,
    pub instance_id: Option<i64>,
    pub project_process_id: Option<String>,
    pub name: String,
    pub runtime: String,
    pub spec: Map<String, Value>,
    pub desired_state: String,
}

const COLUMNS: &str = "id, node, instance_id, project_process_id, name, runtime, spec, \
     desired_state, status, runtime_status, created_at, updated_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Process> {
    let spec: String = r.get(6)?;
    Ok(Process {
        id: r.get(0)?,
        node: r.get(1)?,
        instance_id: r.get(2)?,
        project_process_id: r.get(3)?,
        name: r.get(4)?,
        runtime: r.get(5)?,
        spec: serde_json::from_str(&spec).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, e.into())
        })?,
        desired_state: r.get(7)?,
        status: r.get(8)?,
        runtime_status: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

/// Who owns a Process: an Instance, or the node itself.
#[derive(Debug, Clone, PartialEq)]
pub enum Owner {
    Node(String),
    Instance(i64),
}

/// The node an Instance runs on, when the Instance exists.
pub fn instance_node(conn: &Connection, instance_id: i64) -> rusqlite::Result<Option<String>> {
    Ok(crate::db::instances::get(conn, instance_id)?.map(|i| i.node))
}

pub fn get_process(conn: &Connection, id: i64) -> rusqlite::Result<Option<Process>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM processes WHERE id = ?1"),
        [id],
        row,
    )
    .optional()
}

/// The owner's Process named `name`.
pub fn find_by_name(
    conn: &Connection,
    owner: &Owner,
    name: &str,
) -> rusqlite::Result<Option<Process>> {
    let (node, instance) = owner_params(owner);
    conn.query_row(
        &format!(
            "SELECT {COLUMNS} FROM processes
             WHERE name = ?3 AND ((?2 IS NULL AND instance_id IS NULL AND node = ?1)
                OR (?2 IS NOT NULL AND instance_id = ?2))"
        ),
        params![node, instance, name],
        row,
    )
    .optional()
}

fn owner_params(owner: &Owner) -> (Option<&str>, Option<i64>) {
    match owner {
        Owner::Node(n) => (Some(n.as_str()), None),
        Owner::Instance(i) => (None, Some(*i)),
    }
}

/// The owner's Processes ordered by id, starting after `after`.
pub fn list_processes(
    conn: &Connection,
    owner: &Owner,
    after: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<Process>> {
    let (node, instance) = owner_params(owner);
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM processes
         WHERE ((?2 IS NULL AND instance_id IS NULL AND node = ?1)
                OR (?2 IS NOT NULL AND instance_id = ?2))
           AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4"
    ))?;
    stmt.query_map(params![node, instance, after, limit as i64], row)?
        .collect()
}

/// Records a new Process as `creating`.
pub fn insert_process(
    conn: &Connection,
    p: &NewProcess,
    now: DateTime<Utc>,
) -> rusqlite::Result<Process> {
    conn.execute(
        "INSERT INTO processes (node, instance_id, project_process_id, name, runtime, spec,
             desired_state, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'creating', ?8, ?8)",
        params![
            p.node,
            p.instance_id,
            p.project_process_id,
            p.name,
            p.runtime,
            Value::Object(p.spec.clone()).to_string(),
            p.desired_state,
            now
        ],
    )?;
    Ok(get_process(conn, conn.last_insert_rowid())?.expect("inserted process"))
}

/// Records an outcome: the status, and the desired and observed state when known. A no-op
/// when the Process is gone.
pub fn set_state(
    conn: &Connection,
    id: i64,
    status: &str,
    desired_state: Option<&str>,
    runtime_status: Option<&str>,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE processes SET status = ?2, desired_state = COALESCE(?3, desired_state),
             runtime_status = COALESCE(?4, runtime_status), updated_at = ?5
         WHERE id = ?1",
        params![id, status, desired_state, runtime_status, now],
    )?;
    Ok(())
}

pub fn delete_process(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM processes WHERE id = ?1", [id])?;
    Ok(())
}

/// After a Gateway restart: a Process whose create was cut off is `failed`.
pub fn fail_unfinished(conn: &Connection, now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE processes SET status = 'failed', updated_at = ?1 WHERE status = 'creating'",
        [now],
    )?;
    Ok(())
}

/// Whether a running Operation holds the Process (its input names it as `process`).
pub fn process_busy(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
             AND kind LIKE 'process.%' AND json_extract(params, '$.process') = ?1)",
        [id],
        |r| r.get(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{insert_node, open};

    fn new(node: &str, instance: Option<i64>, name: &str) -> NewProcess {
        NewProcess {
            node: node.into(),
            instance_id: instance,
            project_process_id: None,
            name: name.into(),
            runtime: "systemd".into(),
            spec: Map::new(),
            desired_state: "running".into(),
        }
    }

    /// Node n1 with Instance 4 of Project 1.
    fn with_instance() -> Connection {
        let conn = open(":memory:").unwrap();
        insert_node(&conn, "n1", "h", &[], Utc::now()).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, environment, created_at, updated_at)
             VALUES (4, 1, 'n1', 'default', 'active', '{}', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn names_are_unique_per_owner() {
        let conn = with_instance();
        assert_eq!(instance_node(&conn, 4).unwrap().as_deref(), Some("n1"));
        assert_eq!(instance_node(&conn, 5).unwrap(), None);
        let p = insert_process(&conn, &new("n1", None, "web"), Utc::now()).unwrap();
        assert_eq!(p.status, "creating");
        assert!(insert_process(&conn, &new("n1", None, "web"), Utc::now()).is_err());
        // An Instance's Process may share a name with the node's own.
        let i = insert_process(&conn, &new("n1", Some(4), "web"), Utc::now()).unwrap();
        assert!(insert_process(&conn, &new("n1", Some(4), "web"), Utc::now()).is_err());
        let owner = Owner::Node("n1".into());
        assert_eq!(
            find_by_name(&conn, &owner, "web").unwrap().unwrap().id,
            p.id
        );
        assert_eq!(
            find_by_name(&conn, &Owner::Instance(4), "web")
                .unwrap()
                .unwrap()
                .id,
            i.id
        );
        assert_eq!(
            list_processes(&conn, &owner, None, 10).unwrap(),
            vec![p.clone()]
        );
        assert!(
            list_processes(&conn, &owner, Some(p.id), 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn state_changes_and_restart_cleanup() {
        let conn = open(":memory:").unwrap();
        insert_node(&conn, "n1", "h", &[], Utc::now()).unwrap();
        let p = insert_process(&conn, &new("n1", None, "web"), Utc::now()).unwrap();
        set_state(
            &conn,
            p.id,
            "active",
            Some("stopped"),
            Some("inactive"),
            Utc::now(),
        )
        .unwrap();
        let got = get_process(&conn, p.id).unwrap().unwrap();
        assert_eq!(
            (
                got.status.as_str(),
                got.desired_state.as_str(),
                got.runtime_status.as_deref()
            ),
            ("active", "stopped", Some("inactive"))
        );
        set_state(&conn, p.id, "active", None, None, Utc::now()).unwrap();
        let got = get_process(&conn, p.id).unwrap().unwrap();
        assert_eq!(got.desired_state, "stopped");
        let q = insert_process(&conn, &new("n1", None, "queue"), Utc::now()).unwrap();
        fail_unfinished(&conn, Utc::now()).unwrap();
        assert_eq!(get_process(&conn, q.id).unwrap().unwrap().status, "failed");
        assert_eq!(get_process(&conn, p.id).unwrap().unwrap().status, "active");
        // Removing the node removes its Process records.
        crate::db::delete_node(&conn, "n1").unwrap();
        assert!(get_process(&conn, p.id).unwrap().is_none());
    }
}
