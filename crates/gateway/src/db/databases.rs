//! Database servers, the databases on them (database connections) and their users.
//!
//! Passwords are stored for the Instance work that writes them into an Instance's `.env`;
//! no view serializes them.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Server {
    pub id: i64,
    pub slug: String,
    pub driver: String,
    pub node: String,
    pub tag: String,
    pub port: i64,
    /// `pending`, `active` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const SERVER_COLUMNS: &str = "id, slug, driver, node, tag, port, status, created_at, updated_at";

fn server_row(r: &rusqlite::Row) -> rusqlite::Result<Server> {
    Ok(Server {
        id: r.get(0)?,
        slug: r.get(1)?,
        driver: r.get(2)?,
        node: r.get(3)?,
        tag: r.get(4)?,
        port: r.get(5)?,
        status: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

/// Why a server could not be recorded.
#[derive(Debug, PartialEq)]
pub enum ServerTaken {
    Slug,
    Node,
}

/// Records a pending server, or resets a failed one with the same slug and node for a retry.
pub fn upsert_server(
    conn: &Connection,
    slug: &str,
    driver: &str,
    node: &str,
    tag: &str,
    port: i64,
    now: DateTime<Utc>,
) -> rusqlite::Result<Result<i64, ServerTaken>> {
    let tx = conn.unchecked_transaction()?;
    if let Some(s) = get_server(&tx, slug)? {
        if s.status != "failed" || s.node != node {
            return Ok(Err(ServerTaken::Slug));
        }
        tx.execute(
            "UPDATE database_servers SET driver = ?2, tag = ?3, port = ?4, status = 'pending', updated_at = ?5 WHERE id = ?1",
            params![s.id, driver, tag, port, now],
        )?;
        tx.commit()?;
        return Ok(Ok(s.id));
    }
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM database_servers WHERE node = ?1)",
        [node],
        |r| r.get(0),
    )?;
    if taken {
        return Ok(Err(ServerTaken::Node));
    }
    tx.execute(
        "INSERT INTO database_servers (slug, driver, node, tag, port, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6)",
        params![slug, driver, node, tag, port, now],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Ok(id))
}

pub fn get_server(conn: &Connection, slug: &str) -> rusqlite::Result<Option<Server>> {
    conn.query_row(
        &format!("SELECT {SERVER_COLUMNS} FROM database_servers WHERE slug = ?1"),
        [slug],
        server_row,
    )
    .optional()
}

pub fn get_server_by_id(conn: &Connection, id: i64) -> rusqlite::Result<Option<Server>> {
    conn.query_row(
        &format!("SELECT {SERVER_COLUMNS} FROM database_servers WHERE id = ?1"),
        [id],
        server_row,
    )
    .optional()
}

/// Servers by slug, after `after`.
pub fn list_servers(
    conn: &Connection,
    after: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<Server>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SERVER_COLUMNS} FROM database_servers WHERE ?1 IS NULL OR slug > ?1 ORDER BY slug LIMIT ?2"
    ))?;
    stmt.query_map(params![after, limit as i64], server_row)?
        .collect()
}

pub fn set_server_status(
    conn: &Connection,
    id: i64,
    status: &str,
    port: Option<i64>,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE database_servers SET status = ?2, port = COALESCE(?3, port), updated_at = ?4 WHERE id = ?1",
        params![id, status, port, now],
    )?;
    Ok(())
}

// ---- databases (database connections) ----

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Database {
    pub id: i64,
    pub slug: String,
    pub driver: String,
    pub server_id: i64,
    /// The Instance that owns the database. The instance family sets it.
    pub owner_instance_id: Option<i64>,
    pub database: String,
    pub locale: Option<String>,
    pub username: String,
    #[serde(skip)]
    pub password: String,
    /// `pending`, `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const DATABASE_COLUMNS: &str = "id, slug, driver, server_id, owner_instance_id, database, locale, \
     username, password, status, created_at, updated_at";

fn database_row(r: &rusqlite::Row) -> rusqlite::Result<Database> {
    Ok(Database {
        id: r.get(0)?,
        slug: r.get(1)?,
        driver: r.get(2)?,
        server_id: r.get(3)?,
        owner_instance_id: r.get(4)?,
        database: r.get(5)?,
        locale: r.get(6)?,
        username: r.get(7)?,
        password: r.get(8)?,
        status: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

pub struct NewDatabase<'a> {
    pub slug: &'a str,
    pub driver: &'a str,
    pub server_id: i64,
    pub database: &'a str,
    pub locale: Option<&'a str>,
    pub username: &'a str,
    pub password: &'a str,
}

/// Why a database could not be recorded.
#[derive(Debug, PartialEq)]
pub enum DatabaseTaken {
    Slug,
    /// The server already has a database or login with the derived name.
    Name,
}

pub fn insert_database(
    conn: &Connection,
    d: &NewDatabase,
    now: DateTime<Utc>,
) -> rusqlite::Result<Result<i64, DatabaseTaken>> {
    let tx = conn.unchecked_transaction()?;
    if get_database(&tx, d.slug)?.is_some() {
        return Ok(Err(DatabaseTaken::Slug));
    }
    let name_taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND (database = ?2 OR username = ?3))
             OR EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                        WHERE c.server_id = ?1 AND u.username = ?3)",
        params![d.server_id, d.database, d.username],
        |r| r.get(0),
    )?;
    if name_taken {
        return Ok(Err(DatabaseTaken::Name));
    }
    tx.execute(
        "INSERT INTO database_connections (slug, driver, server_id, database, locale, username, password, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8)",
        params![d.slug, d.driver, d.server_id, d.database, d.locale, d.username, d.password, now],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Ok(id))
}

pub fn get_database(conn: &Connection, slug: &str) -> rusqlite::Result<Option<Database>> {
    conn.query_row(
        &format!("SELECT {DATABASE_COLUMNS} FROM database_connections WHERE slug = ?1"),
        [slug],
        database_row,
    )
    .optional()
}

pub fn list_databases(
    conn: &Connection,
    server_id: Option<i64>,
    after: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<Database>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {DATABASE_COLUMNS} FROM database_connections
         WHERE (?1 IS NULL OR server_id = ?1) AND (?2 IS NULL OR slug > ?2) ORDER BY slug LIMIT ?3"
    ))?;
    stmt.query_map(params![server_id, after, limit as i64], database_row)?
        .collect()
}

pub fn count_databases(conn: &Connection, server_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM database_connections WHERE server_id = ?1",
        [server_id],
        |r| r.get(0),
    )
}

pub fn set_database_status(
    conn: &Connection,
    id: i64,
    status: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE database_connections SET status = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, status, now],
    )?;
    Ok(())
}

/// How many Instance attachments (`instance:database:add`) name the database.
pub fn instance_attachments(conn: &Connection, connection_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM database_connection_targets WHERE database_connection_id = ?1",
        [connection_id],
        |r| r.get(0),
    )
}

// ---- Instance attachments (Orbit's database_connection_targets) ----

/// A database an Instance attaches under a key prefix.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub prefix: String,
    pub database: Database,
}

/// The Instance's attachments by prefix.
pub fn targets(conn: &Connection, instance_id: i64) -> rusqlite::Result<Vec<Target>> {
    let columns = DATABASE_COLUMNS
        .split(", ")
        .map(|c| format!("c.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    // The prefix comes last, so the database's columns keep the indices `database_row` reads.
    let mut stmt = conn.prepare(&format!(
        "SELECT {columns}, t.prefix FROM database_connection_targets t
         JOIN database_connections c ON c.id = t.database_connection_id
         WHERE t.instance_id = ?1 ORDER BY t.prefix"
    ))?;
    stmt.query_map([instance_id], |r| {
        Ok(Target {
            prefix: r.get(12)?,
            database: database_row(r)?,
        })
    })?
    .collect()
}

/// Records the attachment under `prefix`, replacing whatever the prefix named.
pub fn set_target(
    conn: &Connection,
    instance_id: i64,
    prefix: &str,
    connection_id: i64,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO database_connection_targets (instance_id, prefix, database_connection_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT (instance_id, prefix) DO UPDATE SET
             database_connection_id = excluded.database_connection_id, updated_at = excluded.updated_at",
        params![instance_id, prefix, connection_id, now],
    )?;
    Ok(())
}

/// Removes the attachment of `connection_id` under `prefix`. Returns false when there was none.
pub fn delete_target(
    conn: &Connection,
    instance_id: i64,
    prefix: &str,
    connection_id: i64,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "DELETE FROM database_connection_targets
         WHERE instance_id = ?1 AND prefix = ?2 AND database_connection_id = ?3",
        params![instance_id, prefix, connection_id],
    )?;
    Ok(n > 0)
}

/// Deletes a database and (by cascade) its users.
pub fn delete_database(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM database_connections WHERE id = ?1", [id])?;
    Ok(())
}

// ---- users ----

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct User {
    pub username: String,
    #[serde(skip)]
    pub password: String,
    pub read_only: bool,
    pub replication: bool,
    pub created_at: DateTime<Utc>,
}

pub fn list_users(conn: &Connection, connection_id: i64) -> rusqlite::Result<Vec<User>> {
    let mut stmt = conn.prepare(
        "SELECT username, password, read_only, replication, created_at FROM database_users
         WHERE connection_id = ?1 ORDER BY username",
    )?;
    stmt.query_map([connection_id], |r| {
        Ok(User {
            username: r.get(0)?,
            password: r.get(1)?,
            read_only: r.get(2)?,
            replication: r.get(3)?,
            created_at: r.get(4)?,
        })
    })?
    .collect()
}

/// Whether `username` is a login another database on the same server owns or uses.
pub fn username_elsewhere(
    conn: &Connection,
    server_id: i64,
    connection_id: i64,
    username: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND username = ?3)
             OR EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                        WHERE c.server_id = ?1 AND c.id <> ?2 AND u.username = ?3)",
        params![server_id, connection_id, username],
        |r| r.get(0),
    )
}

/// Records a user, or updates its password and privileges.
pub fn upsert_user(conn: &Connection, connection_id: i64, user: &User) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO database_users (connection_id, username, password, read_only, replication, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (connection_id, username) DO UPDATE SET password = excluded.password,
             read_only = excluded.read_only, replication = excluded.replication",
        params![
            connection_id,
            user.username,
            user.password,
            user.read_only,
            user.replication,
            user.created_at
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn one_server_per_node_and_failed_servers_retry() {
        let conn = db::open(":memory:").unwrap();
        let now = Utc::now();
        db::insert_node(&conn, "n1", "h", &[], now).unwrap();
        let id = upsert_server(&conn, "pg", "pgsql", "n1", "18", 5432, now)
            .unwrap()
            .unwrap();
        assert_eq!(
            upsert_server(&conn, "pg", "pgsql", "n1", "18", 5432, now).unwrap(),
            Err(ServerTaken::Slug)
        );
        assert_eq!(
            upsert_server(&conn, "pg2", "pgsql", "n1", "18", 5432, now).unwrap(),
            Err(ServerTaken::Node)
        );
        set_server_status(&conn, id, "failed", None, now).unwrap();
        assert_eq!(
            upsert_server(&conn, "pg", "pgsql", "n1", "18", 5432, now).unwrap(),
            Ok(id)
        );
        assert_eq!(get_server(&conn, "pg").unwrap().unwrap().status, "pending");
    }

    #[test]
    fn database_names_and_logins_are_unique_per_server() {
        let conn = db::open(":memory:").unwrap();
        let now = Utc::now();
        db::insert_node(&conn, "n1", "h", &[], now).unwrap();
        let server = upsert_server(&conn, "pg", "pgsql", "n1", "18", 5432, now)
            .unwrap()
            .unwrap();
        let new = |slug, database, username| NewDatabase {
            slug,
            driver: "pgsql",
            server_id: server,
            database,
            locale: None,
            username,
            password: "secret",
        };
        let id = insert_database(&conn, &new("app", "app", "app"), now)
            .unwrap()
            .unwrap();
        assert_eq!(
            insert_database(&conn, &new("app", "x", "x"), now).unwrap(),
            Err(DatabaseTaken::Slug)
        );
        assert_eq!(
            insert_database(&conn, &new("other", "app", "x"), now).unwrap(),
            Err(DatabaseTaken::Name)
        );
        let user = User {
            username: "reader".into(),
            password: "p".into(),
            read_only: true,
            replication: false,
            created_at: now,
        };
        upsert_user(&conn, id, &user).unwrap();
        upsert_user(
            &conn,
            id,
            &User {
                read_only: false,
                ..user
            },
        )
        .unwrap();
        let users = list_users(&conn, id).unwrap();
        assert_eq!(users.len(), 1);
        assert!(!users[0].read_only);
        assert_eq!(
            insert_database(&conn, &new("other", "other", "reader"), now).unwrap(),
            Err(DatabaseTaken::Name)
        );
        assert!(username_elsewhere(&conn, server, 999, "reader").unwrap());
        assert!(!username_elsewhere(&conn, server, id, "reader").unwrap());
        assert!(username_elsewhere(&conn, server, id, "app").unwrap());
        // The secrets never reach a view.
        let json = serde_json::to_string(&get_database(&conn, "app").unwrap()).unwrap();
        assert!(!json.contains("secret"));
        delete_database(&conn, id).unwrap();
        assert!(list_users(&conn, id).unwrap().is_empty());
    }
}
