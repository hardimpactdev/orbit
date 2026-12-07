//! Database servers, the databases on them (database connections) and their users.
//!
//! Passwords are stored for the Instance work that writes them into an Instance's `.env`;
//! no view serializes them.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Encrypted, Result, encrypt, sql, time, ts};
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
    /// The node's private address the server publishes on, once it runs.
    pub address: Option<String>,
    /// The Instance bridge's address the server also publishes on, when its node has the bridge.
    pub bridge_address: Option<String>,
    /// Whether a Valkey server's `default` user accepts passwordless connections.
    pub default_open: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn server_row(r: &AnyRow) -> Result<Server> {
    Ok(Server {
        id: r.try_get(0)?,
        slug: r.try_get(1)?,
        driver: r.try_get(2)?,
        node: r.try_get(3)?,
        tag: r.try_get(4)?,
        port: r.try_get(5)?,
        status: r.try_get(6)?,
        address: r.try_get(7)?,
        bridge_address: r.try_get(8)?,
        default_open: r.try_get(9)?,
        created_at: time(r, 10)?,
        updated_at: time(r, 11)?,
    })
}

/// Why a server could not be recorded.
#[derive(Debug, PartialEq)]
pub enum ServerTaken {
    Slug,
    /// Another database server on the same node already uses this port; carries that server's slug.
    ServerPort(String),
    /// A docker Process on the node already publishes the port; it carries that Process's name.
    Port(String),
}

/// The node port a docker Process port string publishes (`[host_ip:]host_port:container_port[/proto]`), as Orbit's
/// `server_create::published_port` reads it.
pub fn published_port(spec: &str) -> Option<u16> {
    fn port(value: &str) -> Option<u16> {
        let value = value.trim().trim_start_matches('+');
        if value.starts_with('0') {
            return None;
        }
        value.parse::<u16>().ok().filter(|n| *n > 0)
    }
    let spec = spec.split('/').next()?;
    let (binding, container) = spec.rsplit_once(':')?;
    port(container)?;
    port(binding.rsplit(':').next()?)
}

/// The node's first docker Process (its own or an Instance's) that publishes `port`, as Orbit's server create guard
/// finds it.
async fn port_owner(node: &str, port: i64) -> Result<Option<String>> {
    let mut after = None;
    loop {
        let page = super::processes::list_all(Some(node), after, 200).await?;
        let Some(last) = page.last() else {
            return Ok(None);
        };
        after = Some(last.id);
        if let Some(owner) = page.iter().find(|p| {
            p.runtime == "docker"
                && p.spec
                    .get("ports")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|ports| {
                        ports.iter().any(|spec| {
                            spec.as_str()
                                .and_then(published_port)
                                .is_some_and(|published| i64::from(published) == port)
                        })
                    })
        }) {
            return Ok(Some(owner.name.clone()));
        }
    }
}

/// Records a pending server, or resets a failed one with the same slug and node for a retry.
pub async fn upsert_server(
    slug: &str,
    driver: &str,
    node: &str,
    tag: &str,
    port: i64,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, ServerTaken>> {
    laravel::db::transaction(async |_| {
        if let Some(s) = get_server(slug).await? {
            if s.status != "failed" || s.node != node {
                return Ok(Err(ServerTaken::Slug));
            }
            if let Some(other) = sql(
                "SELECT slug FROM database_servers WHERE node = ?1 AND port = ?2 AND id <> ?3 LIMIT 1",
            )?
            .bind(node)
            .bind(port)
            .bind(s.id)
            .select_one()
            .await?
            {
                return Ok(Err(ServerTaken::ServerPort(other.try_get(0)?)));
            }
            if let Some(owner) = port_owner(node, port).await? {
                return Ok(Err(ServerTaken::Port(owner)));
            }
            sql("UPDATE database_servers SET driver = ?2, tag = ?3, port = ?4, status = 'pending', updated_at = ?5 WHERE id = ?1")?
                .bind(s.id)
                .bind(driver)
                .bind(tag)
                .bind(port)
                .bind(ts(now))
                .update()
                .await?;
            return Ok(Ok(s.id));
        }
        if let Some(other) = sql(
            "SELECT slug FROM database_servers WHERE node = ?1 AND port = ?2 LIMIT 1",
        )?
        .bind(node)
        .bind(port)
        .select_one()
        .await?
        {
            return Ok(Err(ServerTaken::ServerPort(other.try_get(0)?)));
        }
        if let Some(owner) = port_owner(node, port).await? {
            return Ok(Err(ServerTaken::Port(owner)));
        }
        let id = sql("INSERT INTO database_servers (slug, driver, node, tag, port, status, default_open, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6) RETURNING id")?
            .bind(slug)
            .bind(driver)
            .bind(node)
            .bind(tag)
            .bind(port)
            .bind(ts(now))
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        Ok(Ok(id))
    })
    .await
}

pub async fn get_server(slug: &str) -> Result<Option<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, default_open, created_at, updated_at FROM database_servers WHERE slug = ?1")?.bind(slug).select_one().await?.as_ref().map(server_row).transpose()
}

pub async fn get_server_by_id(id: i64) -> Result<Option<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, default_open, created_at, updated_at FROM database_servers WHERE id = ?1")?.bind(id).select_one().await?.as_ref().map(server_row).transpose()
}

/// Servers by slug, after `after`.
pub async fn list_servers(after: Option<&str>, limit: usize) -> Result<Vec<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, default_open, created_at, updated_at FROM database_servers WHERE ?1 IS NULL OR slug > ?1 ORDER BY slug LIMIT ?2")?.bind(after).bind(limit as i64).select().await?.iter().map(server_row).collect()
}

/// The server's admin password: `password` the first time, the stored one on a retry, so a rerun logs in to the data
/// the first start made.
pub async fn root_password(id: i64, password: &str) -> Result<Encrypted<String>> {
    sql("UPDATE database_servers SET root_password = ?2 WHERE id = ?1 AND root_password IS NULL")?
        .bind(id)
        .bind(&encrypt(password.to_owned()).await?)
        .update()
        .await?;
    sql("SELECT root_password FROM database_servers WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("database server {id} is gone")))?
        .try_get::<Encrypted<String>>(0)
}

/// The server's admin password, once [`root_password`] set it.
pub async fn admin_password(id: i64) -> Result<Option<Encrypted<String>>> {
    sql("SELECT root_password FROM database_servers WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .map(|r| r.try_get::<Option<Encrypted<String>>>(0))
        .transpose()
        .map(Option::flatten)
}

/// Records a running server and the addresses it publishes on.
pub async fn set_server_active(
    id: i64,
    address: &str,
    bridge_address: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE database_servers SET status = 'active', address = ?2, bridge_address = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(address)
        .bind(bridge_address)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn set_server_status(
    id: i64,
    status: &str,
    port: Option<i64>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE database_servers SET status = ?2, port = COALESCE(?3, port), updated_at = ?4 WHERE id = ?1")?.bind(id).bind(status).bind(port).bind(ts(now)).update().await?;
    Ok(())
}

/// Records whether a Valkey server's `default` user accepts passwordless connections.
pub async fn set_server_default_open(
    id: i64,
    default_open: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE database_servers SET default_open = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(default_open)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Why a server cannot be removed (Orbit's `DestroyDatabaseServerAction`).
#[derive(Debug, PartialEq)]
pub enum ServerRemovalRefused {
    /// A database still lives on the server.
    InUse,
    /// The server is still being created or removed.
    Busy(String),
}

/// Marks a server `removing` when no database lives on it and it is not changing. Answers the status it had.
pub async fn begin_server_removal(
    id: i64,
    now: DateTime<Utc>,
) -> Result<std::result::Result<String, ServerRemovalRefused>> {
    laravel::db::transaction(async |_| {
        let Some(server) = get_server_by_id(id).await? else {
            return Err(laravel::Error::msg(format!("database server {id} is gone")));
        };
        if count_databases(id).await? > 0 {
            return Ok(Err(ServerRemovalRefused::InUse));
        }
        if matches!(server.status.as_str(), "pending" | "removing") {
            return Ok(Err(ServerRemovalRefused::Busy(server.status)));
        }
        set_server_status(id, "removing", None, now).await?;
        Ok(Ok(server.status))
    })
    .await
}

pub async fn delete_server(id: i64) -> Result<()> {
    sql("DELETE FROM database_servers WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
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
    /// Encrypted with `APP_KEY`; never shown.
    #[serde(skip)]
    pub password: Encrypted<String>,
    /// `pending`, `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// The tag (32 lower-case hex digits) the create puts on the owner login it makes; destroy drops only an owner
    /// with this tag. A connection recorded before tags existed has none, so its owner is never proven.
    #[serde(skip)]
    pub create_attempt: Option<String>,
    /// The rendered Valkey ACL rule string (`on ~... resetchannels -@all +...`) for `driver = "redis"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acl_rules: Option<String>,
}

fn database_row(r: &AnyRow) -> Result<Database> {
    Ok(Database {
        id: r.try_get(0)?,
        slug: r.try_get(1)?,
        driver: r.try_get(2)?,
        server_id: r.try_get(3)?,
        owner_instance_id: r.try_get(4)?,
        database: r.try_get(5)?,
        locale: r.try_get(6)?,
        username: r.try_get(7)?,
        password: r.try_get::<Encrypted<String>>(8)?,
        status: r.try_get(9)?,
        created_at: time(r, 10)?,
        updated_at: time(r, 11)?,
        create_attempt: r.try_get(12)?,
        acl_rules: r.try_get(13)?,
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
    pub acl_rules: Option<&'a str>,
}

/// Why a database could not be recorded.
#[derive(Debug, PartialEq)]
pub enum DatabaseTaken {
    Slug,
    /// The server already has a database or login with the derived name.
    Name,
}

pub async fn insert_database(
    d: &NewDatabase<'_>,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, DatabaseTaken>> {
    laravel::db::transaction(async |_| {
        if get_database(d.slug).await?.is_some() {
            return Ok(Err(DatabaseTaken::Slug));
        }
        let name_taken: bool = if d.driver == "redis" {
            sql("SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND username = ?2)")?
                .bind(d.server_id)
                .bind(d.username)
                .scalar()
                .await?
                .ok_or_else(|| laravel::Error::msg("query returned no row"))?
        } else {
            sql("SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND (database = ?2 OR username = ?3))
                 OR EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                            WHERE c.server_id = ?1 AND u.username = ?3)")?
                .bind(d.server_id)
                .bind(d.database)
                .bind(d.username)
                .scalar()
                .await?
                .ok_or_else(|| laravel::Error::msg("query returned no row"))?
        };
        if name_taken {
            return Ok(Err(DatabaseTaken::Name));
        }
        let id = sql("INSERT INTO database_connections (slug, driver, server_id, database, locale, username, password, status, created_at, updated_at, create_attempt, acl_rules)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8, ?9, ?10) RETURNING id")?
            .bind(d.slug)
            .bind(d.driver)
            .bind(d.server_id)
            .bind(d.database)
            .bind(d.locale)
            .bind(d.username)
            .bind(&encrypt(d.password.to_owned()).await?)
            .bind(ts(now))
            .bind(uuid::Uuid::new_v4().simple().to_string())
            .bind(d.acl_rules)
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        Ok(Ok(id))
    })
    .await
}

pub async fn get_database(slug: &str) -> Result<Option<Database>> {
    sql("SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, create_attempt, acl_rules FROM database_connections WHERE slug = ?1")?.bind(slug).select_one().await?.as_ref().map(database_row).transpose()
}

pub async fn list_databases(
    server_id: Option<i64>,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<Database>> {
    sql("SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, create_attempt, acl_rules FROM database_connections
         WHERE (?1 IS NULL OR server_id = ?1) AND (?2 IS NULL OR slug > ?2) ORDER BY slug LIMIT ?3")?.bind(server_id).bind(after).bind(limit as i64).select().await?.iter().map(database_row).collect()
}

/// Recorded Valkey ACL users on `server_id` (pending or active, excluding `exclude_id`), ordered by
/// username for deterministic `users.acl` publication.
pub async fn valkey_acl_users(
    server_id: i64,
    exclude_id: Option<i64>,
) -> Result<Vec<(String, Encrypted<String>, String)>> {
    sql(
        "SELECT username, password, acl_rules FROM database_connections
         WHERE server_id = ?1 AND driver = 'redis' AND acl_rules IS NOT NULL
           AND status IN ('pending', 'active') AND (?2 IS NULL OR id <> ?2)
         ORDER BY username",
    )?
    .bind(server_id)
    .bind(exclude_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok((
            r.try_get::<String>(0)?,
            r.try_get::<Encrypted<String>>(1)?,
            r.try_get::<String>(2)?,
        ))
    })
    .collect()
}

/// Whether any connection on `server_id` holds an empty password (refusing `database:server:update`
/// from closing a Valkey server's `default` user).
pub async fn has_passwordless_connection(server_id: i64) -> Result<bool> {
    let connections = list_databases(Some(server_id), None, 10_000).await?;
    Ok(connections.iter().any(|c| c.password.is_empty()))
}

pub async fn count_databases(server_id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM database_connections WHERE server_id = ?1")?
        .bind(server_id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

pub async fn set_database_status(id: i64, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE database_connections SET status = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// How many Instance attachments (`instance:database:add`) name the database.
pub async fn instance_attachments(connection_id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM database_connection_targets WHERE database_connection_id = ?1")?
        .bind(connection_id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("COUNT returned no row"))
}

// ---- Instance attachments (Orbit's database_connection_targets) ----

/// A database an Instance attaches under a key prefix.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub prefix: String,
    pub database: Database,
}

/// The Instance's attachments by prefix.
pub async fn targets(instance_id: i64) -> Result<Vec<Target>> {
    // The prefix comes last, so the database's columns keep the indices `database_row` reads.
    sql("SELECT c.id, c.slug, c.driver, c.server_id, c.owner_instance_id, c.database, c.locale, c.username,
                c.password, c.status, c.created_at, c.updated_at, c.create_attempt, c.acl_rules, t.prefix
         FROM database_connection_targets t
         JOIN database_connections c ON c.id = t.database_connection_id
         WHERE t.instance_id = ?1 ORDER BY t.prefix")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Target {
            prefix: r.try_get(14)?,
            database: database_row(r)?,
        })
    })
    .collect()
}

/// Records the attachment under `prefix`, replacing whatever the prefix named.
pub async fn set_target(
    instance_id: i64,
    prefix: &str,
    connection_id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("INSERT INTO database_connection_targets (instance_id, prefix, database_connection_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT (instance_id, prefix) DO UPDATE SET
             database_connection_id = excluded.database_connection_id, updated_at = excluded.updated_at")?
    .bind(instance_id)
    .bind(prefix)
    .bind(connection_id)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Removes the attachment of `connection_id` under `prefix`. Returns false when there was none.
pub async fn delete_target(instance_id: i64, prefix: &str, connection_id: i64) -> Result<bool> {
    let n = sql("DELETE FROM database_connection_targets
         WHERE instance_id = ?1 AND prefix = ?2 AND database_connection_id = ?3")?
    .bind(instance_id)
    .bind(prefix)
    .bind(connection_id)
    .delete()
    .await?;
    Ok(n > 0)
}

/// Deletes a database and (by cascade) its users.
pub async fn delete_database(id: i64) -> Result<()> {
    sql("DELETE FROM database_connections WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

// ---- users ----

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct User {
    pub username: String,
    /// Encrypted with `APP_KEY`; never shown.
    #[serde(skip)]
    pub password: Encrypted<String>,
    pub read_only: bool,
    pub replication: bool,
    pub created_at: DateTime<Utc>,
}

pub async fn list_users(connection_id: i64) -> Result<Vec<User>> {
    sql(
        "SELECT username, password, read_only, replication, created_at FROM database_users
         WHERE connection_id = ?1 ORDER BY username",
    )?
    .bind(connection_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(User {
            username: r.try_get(0)?,
            password: r.try_get::<Encrypted<String>>(1)?,
            read_only: r.try_get(2)?,
            replication: r.try_get(3)?,
            created_at: time(r, 4)?,
        })
    })
    .collect()
}

/// Whether `username` is a login another database on the same server owns or uses.
pub async fn username_elsewhere(
    server_id: i64,
    connection_id: i64,
    username: &str,
) -> Result<bool> {
    sql("SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND username = ?3)
             OR EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                        WHERE c.server_id = ?1 AND c.id <> ?2 AND u.username = ?3)")?.bind(server_id).bind(connection_id).bind(username).scalar().await?.ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// Records a user, or updates its password and privileges.
pub async fn upsert_user(connection_id: i64, user: &User) -> Result<()> {
    sql("INSERT INTO database_users (connection_id, username, password, read_only, replication, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (connection_id, username) DO UPDATE SET password = excluded.password,
             read_only = excluded.read_only, replication = excluded.replication")?.bind(connection_id).bind(&user.username).bind(&user.password).bind(user.read_only).bind(user.replication).bind(ts(user.created_at)).update().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn published_ports_read_as_orbit_reads_them() {
        assert_eq!(published_port("10.0.0.7:5432:5432"), Some(5432));
        assert_eq!(published_port("[::1]:16379:6379/tcp"), Some(16379));
        assert_eq!(published_port("16379:6379"), Some(16379));
        assert_eq!(published_port("6379"), None);
        assert_eq!(published_port("05432:5432"), None);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_port_a_docker_process_publishes_is_refused() {
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let process =
            |name: &str, runtime: &str, ports: serde_json::Value| db::processes::NewProcess {
                node: "n1".into(),
                instance_id: None,
                project_process_id: None,
                name: name.into(),
                runtime: runtime.into(),
                spec: serde_json::json!({"ports": ports})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            };
        db::processes::insert_process(
            &process("cache", "docker", serde_json::json!(["10.0.0.7:6379:6379"])),
            now,
        )
        .await
        .unwrap();
        db::processes::insert_process(
            &process("web", "systemd", serde_json::json!(["5432:5432"])),
            now,
        )
        .await
        .unwrap();
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 6379, now)
                .await
                .unwrap(),
            Err(ServerTaken::Port("cache".into()))
        );
        assert!(
            upsert_server("pg", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap()
                .is_ok()
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn multiple_engines_share_a_node_on_distinct_ports_and_failed_servers_retry() {
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let pg_id = upsert_server("pg", "pgsql", "n1", "18", 5432, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap(),
            Err(ServerTaken::Slug)
        );
        // Same node, same port -> ServerPort conflict naming the owner.
        assert_eq!(
            upsert_server("pg2", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap(),
            Err(ServerTaken::ServerPort("pg".into()))
        );
        // Same node, distinct ports -> MySQL and Valkey coexist with PostgreSQL.
        let my_id = upsert_server("my", "mysql", "n1", "8.4", 3306, now)
            .await
            .unwrap()
            .unwrap();
        let vk_id = upsert_server("vk", "redis", "n1", "8.1", 6379, now)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(pg_id, my_id);
        assert_ne!(my_id, vk_id);
        set_server_default_open(vk_id, true, now).await.unwrap();
        assert!(get_server("vk").await.unwrap().unwrap().default_open);
        set_server_default_open(vk_id, false, now).await.unwrap();
        assert!(!get_server("vk").await.unwrap().unwrap().default_open);

        // Failed server retries on its port, and refuses moving onto another server's port.
        set_server_status(pg_id, "failed", None, now).await.unwrap();
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 3306, now)
                .await
                .unwrap(),
            Err(ServerTaken::ServerPort("my".into()))
        );
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap(),
            Ok(pg_id)
        );
        assert_eq!(get_server("pg").await.unwrap().unwrap().status, "pending");

        // Multiple Valkey connections can share DB index "0" with distinct usernames.
        let c1 = insert_database(
            &NewDatabase {
                slug: "cache-a",
                driver: "redis",
                server_id: vk_id,
                database: "0",
                locale: None,
                username: "cache-a",
                password: "pw1",
                acl_rules: Some(
                    "on ~a:* resetchannels -@all +@read -@admin -@dangerous -function -script",
                ),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        let c2 = insert_database(
            &NewDatabase {
                slug: "cache-b",
                driver: "redis",
                server_id: vk_id,
                database: "0",
                locale: None,
                username: "cache-b",
                password: "pw2",
                acl_rules: Some(
                    "on ~b:* resetchannels -@all +@read -@admin -@dangerous -function -script",
                ),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(c1, c2);
        let acl_users = valkey_acl_users(vk_id, None).await.unwrap();
        assert_eq!(acl_users.len(), 2);
        assert_eq!(acl_users[0].0, "cache-a");
        assert_eq!(acl_users[1].0, "cache-b");
        assert_eq!(valkey_acl_users(vk_id, Some(c1)).await.unwrap().len(), 1);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn database_names_and_logins_are_unique_per_server() {
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let server = upsert_server("pg", "pgsql", "n1", "18", 5432, now)
            .await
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
            acl_rules: None,
        };
        let id = insert_database(&new("app", "app", "app"), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            insert_database(&new("app", "x", "x"), now).await.unwrap(),
            Err(DatabaseTaken::Slug)
        );
        assert_eq!(
            insert_database(&new("other", "app", "x"), now)
                .await
                .unwrap(),
            Err(DatabaseTaken::Name)
        );
        let user = User {
            username: "reader".into(),
            password: crate::db::encrypt("p".to_owned()).await.unwrap(),
            read_only: true,
            replication: false,
            created_at: now,
        };
        upsert_user(id, &user).await.unwrap();
        upsert_user(
            id,
            &User {
                read_only: false,
                ..user
            },
        )
        .await
        .unwrap();
        let users = list_users(id).await.unwrap();
        assert_eq!(users.len(), 1);
        assert!(!users[0].read_only);
        assert_eq!(
            insert_database(&new("other", "other", "reader"), now)
                .await
                .unwrap(),
            Err(DatabaseTaken::Name)
        );
        assert!(username_elsewhere(server, 999, "reader").await.unwrap());
        assert!(!username_elsewhere(server, id, "reader").await.unwrap());
        assert!(username_elsewhere(server, id, "app").await.unwrap());
        // A server with a database stays.
        assert_eq!(
            begin_server_removal(server, now).await.unwrap(),
            Err(ServerRemovalRefused::InUse)
        );
        // The secrets never reach a view.
        let json = serde_json::to_string(&get_database("app").await.unwrap()).unwrap();
        assert!(!json.contains("secret"));
        delete_database(id).await.unwrap();
        assert!(list_users(id).await.unwrap().is_empty());
        // A pending server is busy; an active one turns `removing` once, then goes.
        assert_eq!(
            begin_server_removal(server, now).await.unwrap(),
            Err(ServerRemovalRefused::Busy("pending".into()))
        );
        set_server_status(server, "active", None, now)
            .await
            .unwrap();
        assert_eq!(
            begin_server_removal(server, now).await.unwrap(),
            Ok("active".into())
        );
        assert_eq!(
            begin_server_removal(server, now).await.unwrap(),
            Err(ServerRemovalRefused::Busy("removing".into()))
        );
        delete_server(server).await.unwrap();
        assert!(get_server("pg").await.unwrap().is_none());
    }
}
