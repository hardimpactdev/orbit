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
    /// The node's LAN private IPv4 address the server also publishes on, when present.
    pub lan_address: Option<String>,
    /// Existing container name for an adopted server; `None` for the role's default container.
    pub container_name: Option<String>,
    /// True when the server was adopted in place rather than created by Omega.
    pub adopted: bool,
    /// For Valkey servers: true while the default user accepts passwordless connections.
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
        lan_address: r.try_get(9)?,
        container_name: r.try_get(10)?,
        adopted: r.try_get(11)?,
        default_open: r.try_get(12)?,
        created_at: time(r, 13)?,
        updated_at: time(r, 14)?,
    })
}

/// Why a server could not be recorded.
#[derive(Debug, PartialEq)]
pub enum ServerTaken {
    Slug,
    Node,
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
            sql("UPDATE database_servers SET driver = ?2, tag = ?3, port = ?4, status = 'pending', updated_at = ?5 WHERE id = ?1")?.bind(s.id).bind(driver).bind(tag).bind(port).bind(ts(now)).update().await?;
            return Ok(Ok(s.id));
        }
        let taken: bool = sql("SELECT EXISTS (SELECT 1 FROM database_servers WHERE node = ?1 AND (driver = ?2 OR port = ?3))")?.bind(node).bind(driver).bind(port).scalar().await?.ok_or_else(|| laravel::Error::msg("query returned no row"))?;
        if taken {
            return Ok(Err(ServerTaken::Node));
        }
        let id = sql("INSERT INTO database_servers (slug, driver, node, tag, port, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6) RETURNING id")?.bind(slug).bind(driver).bind(node).bind(tag).bind(port).bind(ts(now)).insert_returning_id().await?.ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        Ok(Ok(id))
    })
    .await
}

pub async fn get_server(slug: &str) -> Result<Option<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, lan_address, container_name, adopted, default_open, created_at, updated_at FROM database_servers WHERE slug = ?1")?.bind(slug).select_one().await?.as_ref().map(server_row).transpose()
}

pub async fn get_server_by_id(id: i64) -> Result<Option<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, lan_address, container_name, adopted, default_open, created_at, updated_at FROM database_servers WHERE id = ?1")?.bind(id).select_one().await?.as_ref().map(server_row).transpose()
}

/// Servers by slug, after `after`.
pub async fn list_servers(after: Option<&str>, limit: usize) -> Result<Vec<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, lan_address, container_name, adopted, default_open, created_at, updated_at FROM database_servers WHERE ?1 IS NULL OR slug > ?1 ORDER BY slug LIMIT ?2")?.bind(after).bind(limit as i64).select().await?.iter().map(server_row).collect()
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

pub async fn set_server_lan_address(
    id: i64,
    lan_address: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE database_servers SET lan_address = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(lan_address)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn list_adopted_servers_on_node(node: &str) -> Result<Vec<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, lan_address, container_name, adopted, default_open, created_at, updated_at FROM database_servers WHERE node = ?1 AND adopted = 1 ORDER BY slug")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(server_row)
        .collect()
}

pub async fn server_has_port(node: &str, port: i64) -> Result<bool> {
    sql("SELECT EXISTS (SELECT 1 FROM database_servers WHERE node = ?1 AND port = ?2)")?
        .bind(node)
        .bind(port)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

pub async fn server_uses_container(node: &str, container: &str) -> Result<bool> {
    sql("SELECT EXISTS (SELECT 1 FROM database_servers WHERE node = ?1 AND container_name = ?2)")?
        .bind(node)
        .bind(container)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

pub struct AdoptedServer<'a> {
    pub slug: &'a str,
    pub driver: &'a str,
    pub node: &'a str,
    pub tag: &'a str,
    pub port: i64,
    pub address: &'a str,
    pub lan_address: Option<&'a str>,
    pub bridge_address: Option<&'a str>,
    pub container_name: &'a str,
    pub root_password: Option<&'a str>,
    pub default_open: bool,
}

/// Records or keeps an adopted database server. Returns `(server_id, changed)`.
pub async fn upsert_adopted_server(
    s: &AdoptedServer<'_>,
    now: DateTime<Utc>,
) -> Result<(i64, bool)> {
    if let Some(existing) = get_server(s.slug).await? {
        let same = existing.adopted
            && existing.driver == s.driver
            && existing.node == s.node
            && existing.tag == s.tag
            && existing.port == s.port
            && existing.address.as_deref() == Some(s.address)
            && existing.lan_address.as_deref() == s.lan_address
            && existing.bridge_address.as_deref() == s.bridge_address
            && existing.container_name.as_deref() == Some(s.container_name)
            && existing.default_open == s.default_open
            && existing.status == "active";
        let pw_same = match s.root_password {
            None => true,
            Some(pw) => admin_password(existing.id)
                .await?
                .is_some_and(|stored| stored.as_str() == pw),
        };
        if same && pw_same {
            return Ok((existing.id, false));
        }
        let enc_pw = match s.root_password {
            Some(pw) => Some(encrypt(pw.to_owned()).await?),
            None => admin_password(existing.id).await?,
        };
        sql("UPDATE database_servers
             SET driver = ?2, tag = ?3, port = ?4, status = 'active', address = ?5,
                 lan_address = ?6, bridge_address = ?7, container_name = ?8, adopted = 1,
                 default_open = ?9, root_password = ?10, updated_at = ?11
             WHERE id = ?1")?
        .bind(existing.id)
        .bind(s.driver)
        .bind(s.tag)
        .bind(s.port)
        .bind(s.address)
        .bind(s.lan_address)
        .bind(s.bridge_address)
        .bind(s.container_name)
        .bind(s.default_open)
        .bind(&enc_pw)
        .bind(ts(now))
        .update()
        .await?;
        return Ok((existing.id, true));
    }
    let enc_pw = match s.root_password {
        Some(pw) => Some(encrypt(pw.to_owned()).await?),
        None => None,
    };
    let id = sql("INSERT INTO database_servers
             (slug, driver, node, tag, port, status, address, lan_address, bridge_address,
              container_name, adopted, default_open, root_password, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6, ?7, ?8, ?9, 1, ?10, ?11, ?12, ?12)
         RETURNING id")?
    .bind(s.slug)
    .bind(s.driver)
    .bind(s.node)
    .bind(s.tag)
    .bind(s.port)
    .bind(s.address)
    .bind(s.lan_address)
    .bind(s.bridge_address)
    .bind(s.container_name)
    .bind(s.default_open)
    .bind(&enc_pw)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok((id, true))
}

/// Counts Instance attachments pointing to any adopted database on `node`.
pub async fn count_adopted_instance_attachments(node: &str) -> Result<i64> {
    sql("SELECT COUNT(*) FROM database_connection_targets t
         JOIN database_connections c ON c.id = t.database_connection_id
         JOIN database_servers s ON s.id = c.server_id
         WHERE s.node = ?1 AND (s.adopted = 1 OR c.adopted = 1)")?
    .bind(node)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("COUNT returned no row"))
}

/// Deletes every adopted database server (and by cascade its connections and users) on `node`.
pub async fn delete_adopted_on_node(node: &str) -> Result<u64> {
    sql("DELETE FROM database_servers WHERE node = ?1 AND adopted = 1")?
        .bind(node)
        .delete()
        .await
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
    pub lan_host: Option<String>,
    pub acl_rules: Option<String>,
    pub adopted: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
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
        lan_host: r.try_get(10)?,
        acl_rules: r.try_get(11)?,
        adopted: r.try_get(12)?,
        created_at: time(r, 13)?,
        updated_at: time(r, 14)?,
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

pub async fn insert_database(
    d: &NewDatabase<'_>,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, DatabaseTaken>> {
    laravel::db::transaction(async |_| {
        if get_database(d.slug).await?.is_some() {
            return Ok(Err(DatabaseTaken::Slug));
        }
        let name_taken: bool = sql("SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND (database = ?2 OR username = ?3))
                 OR EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                            WHERE c.server_id = ?1 AND u.username = ?3)")?.bind(d.server_id).bind(d.database).bind(d.username).scalar().await?.ok_or_else(|| laravel::Error::msg("query returned no row"))?;
        if name_taken {
            return Ok(Err(DatabaseTaken::Name));
        }
        let id = sql("INSERT INTO database_connections (slug, driver, server_id, database, locale, username, password, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8) RETURNING id")?.bind(d.slug).bind(d.driver).bind(d.server_id).bind(d.database).bind(d.locale).bind(d.username).bind(&encrypt(d.password.to_owned()).await?).bind(ts(now)).insert_returning_id().await?.ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        Ok(Ok(id))
    })
    .await
}

pub async fn get_database(slug: &str) -> Result<Option<Database>> {
    sql("SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, lan_host, acl_rules, adopted, created_at, updated_at FROM database_connections WHERE slug = ?1")?.bind(slug).select_one().await?.as_ref().map(database_row).transpose()
}

pub async fn list_databases(
    server_id: Option<i64>,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<Database>> {
    sql("SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, lan_host, acl_rules, adopted, created_at, updated_at FROM database_connections
         WHERE (?1 IS NULL OR server_id = ?1) AND (?2 IS NULL OR slug > ?2) ORDER BY slug LIMIT ?3")?.bind(server_id).bind(after).bind(limit as i64).select().await?.iter().map(database_row).collect()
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
                c.password, c.status, c.lan_host, c.acl_rules, c.adopted, c.created_at, c.updated_at, t.prefix
         FROM database_connection_targets t
         JOIN database_connections c ON c.id = t.database_connection_id
         WHERE t.instance_id = ?1 ORDER BY t.prefix")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Target {
            prefix: r.try_get(15)?,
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

pub struct AdoptedDatabase<'a> {
    pub slug: &'a str,
    pub driver: &'a str,
    pub server_id: i64,
    pub database: &'a str,
    pub locale: Option<&'a str>,
    pub username: &'a str,
    pub password: &'a str,
    pub lan_host: Option<&'a str>,
    pub acl_rules: Option<&'a str>,
}

/// Records or keeps an adopted database connection. Returns `(connection_id, changed)`.
pub async fn upsert_adopted_database(
    d: &AdoptedDatabase<'_>,
    now: DateTime<Utc>,
) -> Result<(i64, bool)> {
    if let Some(existing) = get_database(d.slug).await? {
        let same = existing.adopted
            && existing.driver == d.driver
            && existing.server_id == d.server_id
            && existing.database == d.database
            && existing.locale.as_deref() == d.locale
            && existing.username == d.username
            && existing.password.as_str() == d.password
            && existing.lan_host.as_deref() == d.lan_host
            && existing.acl_rules.as_deref() == d.acl_rules
            && existing.status == "active";
        if same {
            return Ok((existing.id, false));
        }
        sql("UPDATE database_connections
             SET driver = ?2, server_id = ?3, database = ?4, locale = ?5, username = ?6,
                 password = ?7, status = 'active', lan_host = ?8, acl_rules = ?9, adopted = 1,
                 updated_at = ?10
             WHERE id = ?1")?
        .bind(existing.id)
        .bind(d.driver)
        .bind(d.server_id)
        .bind(d.database)
        .bind(d.locale)
        .bind(d.username)
        .bind(&encrypt(d.password.to_owned()).await?)
        .bind(d.lan_host)
        .bind(d.acl_rules)
        .bind(ts(now))
        .update()
        .await?;
        return Ok((existing.id, true));
    }
    let id = sql(
        "INSERT INTO database_connections
             (slug, driver, server_id, database, locale, username, password, status, lan_host, acl_rules, adopted, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, ?9, 1, ?10, ?10)
         RETURNING id",
    )?
    .bind(d.slug)
    .bind(d.driver)
    .bind(d.server_id)
    .bind(d.database)
    .bind(d.locale)
    .bind(d.username)
    .bind(&encrypt(d.password.to_owned()).await?)
    .bind(d.lan_host)
    .bind(d.acl_rules)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok((id, true))
}

/// Records or keeps an adopted database user. Returns whether the row changed.
pub async fn upsert_adopted_user(
    connection_id: i64,
    username: &str,
    password: &str,
    read_only: bool,
    replication: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    let existing = list_users(connection_id)
        .await?
        .into_iter()
        .find(|u| u.username == username);
    if let Some(u) = existing
        && u.password.as_str() == password
        && u.read_only == read_only
        && u.replication == replication
    {
        return Ok(false);
    }
    let user = User {
        username: username.to_owned(),
        password: encrypt(password.to_owned()).await?,
        read_only,
        replication,
        created_at: now,
    };
    upsert_user(connection_id, &user).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[laravel::test(app = crate::app::testing)]
    async fn one_server_per_node_and_failed_servers_retry() {
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let id = upsert_server("pg", "pgsql", "n1", "18", 5432, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap(),
            Err(ServerTaken::Slug)
        );
        assert_eq!(
            upsert_server("pg2", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap(),
            Err(ServerTaken::Node)
        );
        set_server_status(id, "failed", None, now).await.unwrap();
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 5432, now)
                .await
                .unwrap(),
            Ok(id)
        );
        assert_eq!(get_server("pg").await.unwrap().unwrap().status, "pending");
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
