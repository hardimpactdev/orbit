//! Routes: a domain a node's Caddy serves, with what it forwards to.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// A Route as the Gateway stores it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Route {
    pub id: i64,
    pub domain: String,
    /// `private` (Orbit's own certificate authority; here Caddy's internal one) or `public` (ACME).
    pub publication: String,
    /// The node whose Caddy serves the Route.
    pub node: String,
    /// The Instance an app Route serves. The instance family sets it; null for a custom proxy.
    pub instance_id: Option<i64>,
    /// A folder inside the Instance's checkout to serve instead of its root.
    pub web_root: Option<String>,
    /// The http or https URL a custom proxy forwards to.
    pub upstream: Option<String>,
    /// `pending`, `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, domain, publication, node, instance_id, web_root, upstream, status, \
     created_at, updated_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Route> {
    Ok(Route {
        id: r.get(0)?,
        domain: r.get(1)?,
        publication: r.get(2)?,
        node: r.get(3)?,
        instance_id: r.get(4)?,
        web_root: r.get(5)?,
        upstream: r.get(6)?,
        status: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

/// What a create stores. The Route starts `pending`.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRoute {
    pub domain: String,
    pub publication: String,
    pub node: String,
    pub instance_id: Option<i64>,
    pub web_root: Option<String>,
    pub upstream: Option<String>,
}

/// Inserts a pending Route. Returns None when the domain is taken.
pub fn insert(
    conn: &Connection,
    r: &NewRoute,
    now: DateTime<Utc>,
) -> rusqlite::Result<Option<i64>> {
    let n = conn.execute(
        "INSERT INTO routes (domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7) ON CONFLICT (domain) DO NOTHING",
        params![r.domain, r.publication, r.node, r.instance_id, r.web_root, r.upstream, now],
    )?;
    Ok((n > 0).then(|| conn.last_insert_rowid()))
}

pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<Route>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM routes WHERE id = ?1"),
        [id],
        row,
    )
    .optional()
}

/// Newest first, starting below `before`.
pub fn list(conn: &Connection, before: Option<i64>, limit: usize) -> rusqlite::Result<Vec<Route>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM routes WHERE ?1 IS NULL OR id < ?1 ORDER BY id DESC LIMIT ?2"
    ))?;
    stmt.query_map(params![before, limit as i64], row)?
        .collect()
}

/// The Routes a node's Caddy serves: every Route on the node that is not being removed and
/// did not fail, by domain.
pub fn served_on(conn: &Connection, node: &str) -> rusqlite::Result<Vec<Route>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM routes WHERE node = ?1 AND status IN ('pending', 'active') ORDER BY domain"
    ))?;
    stmt.query_map([node], row)?.collect()
}

pub fn set_status(
    conn: &Connection,
    id: i64,
    status: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE routes SET status = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, status, now],
    )?;
    Ok(())
}

pub fn set_instance(
    conn: &Connection,
    id: i64,
    instance_id: i64,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE routes SET instance_id = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, instance_id, now],
    )?;
    Ok(())
}

/// What an app Route needs from the Instance it serves.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceTarget {
    pub id: i64,
    pub project_id: i64,
    pub node: String,
    pub active: bool,
    /// The container's address on the node's Instance bridge, once the create made it.
    pub address: Option<String>,
    /// The Route domain the Instance was created with.
    pub domain: Option<String>,
    /// FrankenPHP's port in the container; none for a Project that serves no web pages.
    pub web_port: Option<u16>,
}

/// FrankenPHP's port in every Instance container.
pub const WEB_PORT: u16 = 8080;

/// The Instance an app Route would serve, from the instances table.
pub fn instance_target(conn: &Connection, id: i64) -> rusqlite::Result<Option<InstanceTarget>> {
    conn.query_row(
        "SELECT i.id, i.project_id, i.node, i.status, i.address, i.domain, p.type
         FROM instances i JOIN projects p ON p.id = i.project_id WHERE i.id = ?1",
        [id],
        |r| {
            let status: String = r.get(3)?;
            let kind: String = r.get(6)?;
            Ok(InstanceTarget {
                id: r.get(0)?,
                project_id: r.get(1)?,
                node: r.get(2)?,
                active: status == crate::db::instances::status::ACTIVE,
                address: r.get(4)?,
                domain: r.get(5)?,
                web_port: crate::operations::instances::serves_web_kind(&kind).then_some(WEB_PORT),
            })
        },
    )
    .optional()
}

/// Every Route that serves the Instance.
pub fn for_instance(conn: &Connection, instance_id: i64) -> rusqlite::Result<Vec<Route>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM routes WHERE instance_id = ?1 ORDER BY id"
    ))?;
    stmt.query_map([instance_id], row)?.collect()
}

pub fn delete(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM routes WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn domains_are_unique_and_served_routes_skip_failed_and_removing() {
        let conn = db::open(":memory:").unwrap();
        let now = Utc::now();
        db::insert_node(&conn, "n1", "h", &[], now).unwrap();
        let new = |domain: &str| NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "n1".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
        };
        let a = insert(&conn, &new("b.orbit"), now).unwrap().unwrap();
        assert!(insert(&conn, &new("b.orbit"), now).unwrap().is_none());
        let b = insert(&conn, &new("a.orbit"), now).unwrap().unwrap();
        let c = insert(&conn, &new("c.orbit"), now).unwrap().unwrap();
        set_status(&conn, c, "failed", now).unwrap();
        set_status(&conn, a, "active", now).unwrap();
        let served: Vec<_> = served_on(&conn, "n1")
            .unwrap()
            .into_iter()
            .map(|r| r.domain)
            .collect();
        assert_eq!(served, ["a.orbit", "b.orbit"]);
        assert_eq!(list(&conn, None, 10).unwrap()[0].id, c);
        assert_eq!(list(&conn, Some(c), 10).unwrap()[0].id, b);
        // A removed node takes its Routes along.
        db::delete_node(&conn, "n1").unwrap();
        assert!(get(&conn, a).unwrap().is_none());
    }
}
