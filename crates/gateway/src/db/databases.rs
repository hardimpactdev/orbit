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

/// Records a pending server, or resets a failed one with the same slug, node, driver, tag and port
/// for a retry.
#[cfg(test)]
pub async fn upsert_server(
    slug: &str,
    driver: &str,
    node: &str,
    tag: &str,
    port: i64,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, ServerTaken>> {
    laravel::db::transaction(async |_| {
        upsert_server_in_tx(slug, driver, node, tag, port, now).await
    })
    .await
}

/// Inserts a new pending server or re-arms a `failed` one with matching identity. Caller holds
/// the surrounding transaction.
pub async fn upsert_server_in_tx(
    slug: &str,
    driver: &str,
    node: &str,
    tag: &str,
    port: i64,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, ServerTaken>> {
    if let Some(s) = get_server(slug).await? {
        if s.status != "failed"
            || s.node != node
            || s.driver != driver
            || s.tag != tag
            || s.port != port
        {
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
        sql("UPDATE database_servers SET status = 'pending', updated_at = ?2 WHERE id = ?1")?
            .bind(s.id)
            .bind(ts(now))
            .update()
            .await?;
        return Ok(Ok(s.id));
    }
    if let Some(other) =
        sql("SELECT slug FROM database_servers WHERE node = ?1 AND port = ?2 LIMIT 1")?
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

/// All non-removing database servers recorded on `node`, ordered by slug (for `node:converge`).
pub async fn list_servers_on_node(node: &str) -> Result<Vec<Server>> {
    sql("SELECT id, slug, driver, node, tag, port, status, address, bridge_address, default_open, created_at, updated_at FROM database_servers WHERE node = ?1 AND status <> 'removing' ORDER BY slug")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(server_row)
        .collect()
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
#[cfg(test)]
pub async fn begin_server_removal(
    id: i64,
    now: DateTime<Utc>,
) -> Result<std::result::Result<String, ServerRemovalRefused>> {
    laravel::db::transaction(async |_| begin_server_removal_in_tx(id, now).await).await
}

/// Marks a server `removing` inside the caller's transaction.
pub async fn begin_server_removal_in_tx(
    id: i64,
    now: DateTime<Utc>,
) -> Result<std::result::Result<String, ServerRemovalRefused>> {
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
    /// The Instance that owns the database.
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
    /// The tag (32 lower-case hex digits) the create or register puts on the owner login; destroy
    /// drops only an owner with this tag (or a shared adopted owner).
    #[serde(skip)]
    pub create_attempt: Option<String>,
    /// The rendered Valkey ACL rule string (`on ~... resetchannels -@all +...`) for `driver = "redis"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acl_rules: Option<String>,
    /// The serial test database name (`<name>_test`) for an Instance-owned SQL connection.
    pub test_database: Option<String>,
    /// Number of parallel worker test databases (`<test_database>_test_1..N`) in the pool.
    pub test_processes: Option<i64>,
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
        test_database: r.try_get(14)?,
        test_processes: r.try_get(15)?,
    })
}

/// Serial test database followed by its worker pool `<test_database>_test_1..N`
/// (Orbit's `PostgresTestDatabases::names` and `public_create::pool`).
pub fn pool_database_names(
    test_database: Option<&str>,
    test_processes: Option<i64>,
) -> Vec<String> {
    let Some(test) = test_database else {
        return Vec::new();
    };
    let mut names = vec![test.to_owned()];
    if let Some(count) = test_processes.filter(|c| (1..=32).contains(c)) {
        names.extend((1..=count).map(|slot| format!("{test}_test_{slot}")));
    }
    names
}

/// Every database on the server belonging to this connection: primary plus its test pool.
pub fn all_database_names(d: &Database) -> Vec<String> {
    if d.driver == "redis" {
        return Vec::new();
    }
    let mut names = vec![d.database.clone()];
    for extra in pool_database_names(d.test_database.as_deref(), d.test_processes) {
        if !names.contains(&extra) {
            names.push(extra);
        }
    }
    names
}

/// Worker database name for slot `1..=test_processes`.
pub fn slot_database_name(test_database: &str, slot: i64) -> String {
    format!("{test_database}_test_{slot}")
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

/// Options for Instance-owned databases with a test database pool.
pub struct PoolSpec<'a> {
    pub owner_instance_id: i64,
    pub test_database: &'a str,
    pub test_processes: i64,
    /// True when reusing an existing owner login already recorded for this Instance on the server.
    pub shared_owner: bool,
}

/// Why a database could not be recorded.
#[derive(Debug, PartialEq)]
pub enum DatabaseTaken {
    Slug,
    /// The server already has a database or login with the derived name.
    Name,
}

async fn sql_name_conflicts(
    server_id: i64,
    driver: &str,
    database: &str,
    test_database: Option<&str>,
    test_processes: Option<i64>,
    username: &str,
    check_username: bool,
) -> Result<bool> {
    let existing = list_databases(Some(server_id), None, 10_000).await?;
    let mut planned = vec![database.to_owned()];
    planned.extend(pool_database_names(test_database, test_processes));
    for row in &existing {
        let recorded = all_database_names(row);
        if driver == "mysql" {
            let prefix_clash = row
                .test_database
                .as_deref()
                .is_some_and(|p| database.starts_with(p))
                || test_database.is_some_and(|p| row.database.starts_with(p));
            if prefix_clash || recorded.iter().any(|n| planned.contains(n)) {
                return Ok(true);
            }
        } else if recorded.iter().any(|n| planned.contains(n)) {
            return Ok(true);
        }
        if check_username && row.username == username {
            return Ok(true);
        }
    }
    if check_username {
        let user_taken: bool = sql(
            "SELECT EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
             WHERE c.server_id = ?1 AND u.username = ?2)",
        )?
        .bind(server_id)
        .bind(username)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))?;
        if user_taken {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
pub async fn insert_database(
    d: &NewDatabase<'_>,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, DatabaseTaken>> {
    insert_database_with_pool(d, None, now).await
}

#[cfg(test)]
pub async fn insert_database_with_pool(
    d: &NewDatabase<'_>,
    pool: Option<&PoolSpec<'_>>,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, DatabaseTaken>> {
    laravel::db::transaction(async |_| insert_database_with_pool_in_tx(d, pool, now).await).await
}

/// Inserts a new pending database (and optional test pool spec) inside the caller's transaction.
pub async fn insert_database_with_pool_in_tx(
    d: &NewDatabase<'_>,
    pool: Option<&PoolSpec<'_>>,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, DatabaseTaken>> {
    if get_database(d.slug).await?.is_some() {
        return Ok(Err(DatabaseTaken::Slug));
    }
    let name_taken = if d.driver == "redis" {
        sql("SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND username = ?2)")?
            .bind(d.server_id)
            .bind(d.username)
            .scalar()
            .await?
            .ok_or_else(|| laravel::Error::msg("query returned no row"))?
    } else {
        let check_username = !pool.is_some_and(|p| p.shared_owner);
        sql_name_conflicts(
            d.server_id,
            d.driver,
            d.database,
            pool.map(|p| p.test_database),
            pool.map(|p| p.test_processes),
            d.username,
            check_username,
        )
        .await?
    };
    if name_taken {
        return Ok(Err(DatabaseTaken::Name));
    }
    let id = sql(
        "INSERT INTO database_connections
            (slug, driver, server_id, owner_instance_id, database, locale, username, password,
             status, created_at, updated_at, create_attempt, acl_rules, test_database, test_processes,
             owner_adopted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?9, ?10, ?11, ?12, ?13, ?14)
         RETURNING id",
    )?
    .bind(d.slug)
    .bind(d.driver)
    .bind(d.server_id)
    .bind(pool.map(|p| p.owner_instance_id))
    .bind(d.database)
    .bind(d.locale)
    .bind(d.username)
    .bind(&encrypt(d.password.to_owned()).await?)
    .bind(ts(now))
    .bind(uuid::Uuid::new_v4().simple().to_string())
    .bind(d.acl_rules)
    .bind(pool.map(|p| p.test_database))
    .bind(pool.map(|p| p.test_processes))
    .bind(pool.is_some_and(|p| p.shared_owner))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok(Ok(id))
}

/// Checks at admission that `slug`, `database` and `username` are free on `server_id` for a
/// `database.register` Operation.
pub async fn check_registration_free(
    server_id: i64,
    driver: &str,
    slug: &str,
    database: &str,
    username: &str,
) -> Result<std::result::Result<(), DatabaseTaken>> {
    if get_database(slug).await?.is_some() {
        return Ok(Err(DatabaseTaken::Slug));
    }
    if sql_name_conflicts(server_id, driver, database, None, None, username, true).await? {
        return Ok(Err(DatabaseTaken::Name));
    }
    Ok(Ok(()))
}

/// Records a verified existing database on a managed server as `active` with `attempt` as its
/// ownership tag. Idempotent on resume when the row with the same `slug` and `attempt` already
/// exists.
pub async fn insert_registered_database(
    d: &NewDatabase<'_>,
    attempt: &str,
    now: DateTime<Utc>,
) -> Result<std::result::Result<i64, DatabaseTaken>> {
    laravel::db::transaction(async |_| {
        if let Some(existing) = get_database(d.slug).await? {
            if existing.server_id == d.server_id
                && existing.database == d.database
                && existing.username == d.username
                && existing.create_attempt.as_deref() == Some(attempt)
            {
                return Ok(Ok(existing.id));
            }
            return Ok(Err(DatabaseTaken::Slug));
        }
        if sql_name_conflicts(d.server_id, d.driver, d.database, None, None, d.username, true)
            .await?
        {
            return Ok(Err(DatabaseTaken::Name));
        }
        let id = sql(
            "INSERT INTO database_connections
                (slug, driver, server_id, owner_instance_id, database, locale, username, password,
                 status, created_at, updated_at, create_attempt, acl_rules, test_database, test_processes)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, 'active', ?8, ?8, ?9, NULL, NULL, NULL)
             RETURNING id",
        )?
        .bind(d.slug)
        .bind(d.driver)
        .bind(d.server_id)
        .bind(d.database)
        .bind(d.locale)
        .bind(d.username)
        .bind(&encrypt(d.password.to_owned()).await?)
        .bind(ts(now))
        .bind(attempt)
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        Ok(Ok(id))
    })
    .await
}

/// The owner credentials of `instance_id` on `server_id`, if an `active` database of the Instance there proved them
/// (Orbit's `credentials`: one shared owner per Instance per server). A pending, failed or removing database never
/// lends its owner: its create may have met a login Orbit did not make. Call it inside the admission transaction.
pub async fn owner_for_instance(
    server_id: i64,
    instance_id: i64,
) -> Result<Option<(String, Encrypted<String>)>> {
    sql("SELECT username, password FROM database_connections
         WHERE server_id = ?1 AND owner_instance_id = ?2 AND driver <> 'redis' AND status = 'active'
         ORDER BY id LIMIT 1")?
    .bind(server_id)
    .bind(instance_id)
    .select_one()
    .await?
    .map(|r| Ok((r.try_get::<String>(0)?, r.try_get::<Encrypted<String>>(1)?)))
    .transpose()
}

/// Whether another connection on `server_id` (excluding `connection_id`) uses `username` as its
/// owner or extra user, so destroying `connection_id` keeps the shared owner role on the server.
pub async fn owner_shared_elsewhere(
    server_id: i64,
    connection_id: i64,
    username: &str,
) -> Result<bool> {
    sql(
        "SELECT EXISTS (SELECT 1 FROM database_connections WHERE server_id = ?1 AND id <> ?2 AND username = ?3)
         OR EXISTS (SELECT 1 FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                    WHERE c.server_id = ?1 AND c.id <> ?2 AND u.username = ?3)",
    )?
    .bind(server_id)
    .bind(connection_id)
    .bind(username)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// Whether the database's create adopted its owner (an Instance's shared owner an earlier create proved) instead of
/// making and tagging it. Only then may destroy treat an untagged owner as Orbit's.
pub async fn owner_adopted(id: i64) -> Result<bool> {
    Ok(
        sql("SELECT owner_adopted FROM database_connections WHERE id = ?1")?
            .bind(id)
            .scalar::<bool>()
            .await?
            .unwrap_or(false),
    )
}

/// Gives back the row a create reserved when the create ended before it changed anything on the server (Orbit's
/// `releases_reservation`): the name belongs to someone else, so nothing of it is Orbit's to keep or destroy. A row an
/// Instance attaches or that holds users stays. Answers whether the row went.
pub async fn release_reserved(id: i64) -> Result<bool> {
    laravel::db::transaction(async |_| {
        let held: bool = sql(
            "SELECT EXISTS (SELECT 1 FROM database_connection_targets WHERE database_connection_id = ?1)
             OR EXISTS (SELECT 1 FROM database_users WHERE connection_id = ?1)",
        )?
        .bind(id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))?;
        if held {
            return Ok(false);
        }
        delete_database(id).await?;
        Ok(true)
    })
    .await
}

pub async fn get_database(slug: &str) -> Result<Option<Database>> {
    sql(
        "SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, create_attempt, acl_rules, test_database, test_processes
         FROM database_connections WHERE slug = ?1",
    )?
    .bind(slug)
    .select_one()
    .await?
    .as_ref()
    .map(database_row)
    .transpose()
}

pub async fn list_databases(
    server_id: Option<i64>,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<Database>> {
    sql(
        "SELECT id, slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, create_attempt, acl_rules, test_database, test_processes
         FROM database_connections
         WHERE (?1 IS NULL OR server_id = ?1) AND (?2 IS NULL OR slug > ?2) ORDER BY slug LIMIT ?3",
    )?
    .bind(server_id)
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(database_row)
    .collect()
}

/// Recorded Valkey ACL users on `server_id`: only `active` connections plus an optional
/// `include_id` (the connection the current `database.create` Operation is publishing), excluding
/// an optional `exclude_id` (the connection being destroyed), ordered by username for deterministic
/// `users.acl` publication. Never publishes unrelated `pending` connections.
pub async fn valkey_acl_users(
    server_id: i64,
    include_id: Option<i64>,
    exclude_id: Option<i64>,
) -> Result<Vec<(String, Encrypted<String>, String)>> {
    sql(
        "SELECT username, password, acl_rules FROM database_connections
         WHERE server_id = ?1 AND driver = 'redis' AND acl_rules IS NOT NULL
           AND (status = 'active' OR (?2 IS NOT NULL AND id = ?2))
           AND (?3 IS NULL OR id <> ?3)
         ORDER BY username",
    )?
    .bind(server_id)
    .bind(include_id)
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

/// Whether SQLite already records a running database Operation owning `server_id` (the durable
/// half of Orbit's `database_server:{id}` fence).
pub async fn has_running_server_operation(server_id: i64) -> Result<bool> {
    sql("SELECT EXISTS (
             SELECT 1 FROM operations
             WHERE status = 'running'
               AND json_extract(params, '$.server_id') = ?1
               AND kind IN (
                   'database_server.create',
                   'database_server.close',
                   'database_server.destroy',
                   'database.create',
                   'database.register',
                   'database.destroy',
                   'database.user_create',
                   'database.test_pool_release',
                   'database.test_pool_cleanup',
                   'database.read',
                   'database.write',
                   'database.import'
               )
         )")?
    .bind(server_id)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("query returned no row"))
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
                c.password, c.status, c.created_at, c.updated_at, c.create_attempt, c.acl_rules,
                c.test_database, c.test_processes, t.prefix
         FROM database_connection_targets t
         JOIN database_connections c ON c.id = t.database_connection_id
         WHERE t.instance_id = ?1 ORDER BY t.prefix")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Target {
            prefix: r.try_get(16)?,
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
/// The `attempt` tag of the most recent `database_user.create` Operation for `(database_slug, username)`
/// when that Operation ended `failed`, so a caller retry reuses the same MySQL `ATTRIBUTE` attempt
/// tag (ported from Orbit `user_public.rs:483-492`).
pub async fn last_failed_user_attempt(
    database_slug: &str,
    username: &str,
) -> Result<Option<String>> {
    let row = sql(
        "SELECT CASE WHEN status = 'failed' THEN json_extract(params, '$.attempt') END
         FROM operations
         WHERE kind = 'database_user.create'
           AND json_extract(params, '$.database') = ?1
           AND json_extract(params, '$.username') = ?2
           AND json_type(params, '$.attempt') = 'text'
         ORDER BY created_at DESC, rowid DESC
         LIMIT 1",
    )?
    .bind(database_slug)
    .bind(username)
    .select_one()
    .await?;
    Ok(match row {
        Some(r) => r.try_get::<Option<String>>(0)?,
        None => None,
    })
}

pub async fn upsert_user(connection_id: i64, user: &User) -> Result<()> {
    sql("INSERT INTO database_users (connection_id, username, password, read_only, replication, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (connection_id, username) DO UPDATE SET password = excluded.password,
             read_only = excluded.read_only, replication = excluded.replication")?.bind(connection_id).bind(&user.username).bind(&user.password).bind(user.read_only).bind(user.replication).bind(ts(user.created_at)).update().await?;
    Ok(())
}

// ---- test database pool leases ----

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TestLease {
    pub id: i64,
    pub connection_id: i64,
    pub slot: i64,
    pub database_name: String,
    pub instance_id: Option<i64>,
    pub holder: String,
    pub leased_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

fn test_lease_row(r: &AnyRow) -> Result<TestLease> {
    Ok(TestLease {
        id: r.try_get(0)?,
        connection_id: r.try_get(1)?,
        slot: r.try_get(2)?,
        database_name: r.try_get(3)?,
        instance_id: r.try_get(4)?,
        holder: r.try_get(5)?,
        leased_at: time(r, 6)?,
        expires_at: time(r, 7)?,
    })
}

pub async fn list_test_leases(connection_id: i64) -> Result<Vec<TestLease>> {
    sql(
        "SELECT id, connection_id, slot, database_name, instance_id, holder, leased_at, expires_at
         FROM database_test_leases
         WHERE connection_id = ?1 ORDER BY slot",
    )?
    .bind(connection_id)
    .select()
    .await?
    .iter()
    .map(test_lease_row)
    .collect()
}

pub async fn get_test_lease(connection_id: i64, lease_id: i64) -> Result<Option<TestLease>> {
    sql(
        "SELECT id, connection_id, slot, database_name, instance_id, holder, leased_at, expires_at
         FROM database_test_leases
         WHERE connection_id = ?1 AND id = ?2",
    )?
    .bind(connection_id)
    .bind(lease_id)
    .select_one()
    .await?
    .as_ref()
    .map(test_lease_row)
    .transpose()
}

/// Count of non-expired leases currently held on `connection_id`.
pub async fn active_test_lease_count(connection_id: i64, now: DateTime<Utc>) -> Result<i64> {
    sql("SELECT COUNT(*) FROM database_test_leases
         WHERE connection_id = ?1 AND expires_at > ?2")?
    .bind(connection_id)
    .bind(ts(now))
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("COUNT returned no row"))
}

/// Leases on `connection_id` whose TTL has elapsed (waiting for cleanup before slot reuse).
pub async fn list_expired_test_leases(
    connection_id: i64,
    now: DateTime<Utc>,
) -> Result<Vec<TestLease>> {
    sql(
        "SELECT id, connection_id, slot, database_name, instance_id, holder, leased_at, expires_at
         FROM database_test_leases
         WHERE connection_id = ?1 AND expires_at <= ?2 ORDER BY slot",
    )?
    .bind(connection_id)
    .bind(ts(now))
    .select()
    .await?
    .iter()
    .map(test_lease_row)
    .collect()
}

/// Atomically leases the lowest free worker slot (`1..=test_processes`) for `connection_id`.
/// Slots with expired leases stay held until cleanup wipes their database, so a caller never
/// inherits dirty tables from a crashed run.
pub async fn acquire_test_lease(
    connection_id: i64,
    test_database: &str,
    test_processes: i64,
    instance_id: Option<i64>,
    holder: &str,
    ttl_seconds: i64,
    now: DateTime<Utc>,
) -> Result<Option<TestLease>> {
    laravel::db::transaction(async |_| {
        let taken: Vec<i64> =
            sql("SELECT slot FROM database_test_leases WHERE connection_id = ?1 ORDER BY slot")?
                .bind(connection_id)
                .select()
                .await?
                .iter()
                .map(|r| r.try_get::<i64>(0))
                .collect::<std::result::Result<Vec<_>, _>>()?;
        let Some(slot) = (1..=test_processes).find(|s| !taken.contains(s)) else {
            return Ok(None);
        };
        let database_name = slot_database_name(test_database, slot);
        let expires_at = now + chrono::TimeDelta::seconds(ttl_seconds);
        let id = sql("INSERT INTO database_test_leases
                (connection_id, slot, database_name, instance_id, holder, leased_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id")?
        .bind(connection_id)
        .bind(slot)
        .bind(&database_name)
        .bind(instance_id)
        .bind(holder)
        .bind(ts(now))
        .bind(ts(expires_at))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::Error::msg("insert lease returned no id"))?;
        Ok(Some(TestLease {
            id,
            connection_id,
            slot,
            database_name,
            instance_id,
            holder: holder.to_owned(),
            leased_at: now,
            expires_at,
        }))
    })
    .await
}

pub async fn delete_test_lease(connection_id: i64, lease_id: i64) -> Result<bool> {
    let n = sql("DELETE FROM database_test_leases WHERE connection_id = ?1 AND id = ?2")?
        .bind(connection_id)
        .bind(lease_id)
        .delete()
        .await?;
    Ok(n > 0)
}

pub async fn delete_test_leases(connection_id: i64, lease_ids: &[i64]) -> Result<u64> {
    let mut removed = 0u64;
    for &id in lease_ids {
        if delete_test_lease(connection_id, id).await? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Marks any active leases held by `instance_id` as expired so pool cleanup reclaims and wipes them.
/// Lets go of everything the destroyed Instance `instance_id` held on databases, in one transaction with the
/// Instance's own removal: its active test-pool leases expire (pool cleanup reclaims and wipes them) and its databases
/// stop naming it as owner. The databases themselves stay.
pub async fn forget_instance(instance_id: i64, now: DateTime<Utc>) -> Result<()> {
    expire_instance_leases(instance_id, now).await?;
    sql("UPDATE database_connections SET owner_instance_id = NULL, updated_at = ?2 WHERE owner_instance_id = ?1")?
        .bind(instance_id)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

async fn expire_instance_leases(instance_id: i64, now: DateTime<Utc>) -> Result<u64> {
    sql("UPDATE database_test_leases SET expires_at = ?2
         WHERE instance_id = ?1 AND expires_at > ?2")?
    .bind(instance_id)
    .bind(ts(now))
    .update()
    .await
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

        // Failed server retries with identical node, driver, tag and port, and refuses changing any of them.
        set_server_status(pg_id, "failed", None, now).await.unwrap();
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 3306, now)
                .await
                .unwrap(),
            Err(ServerTaken::Slug)
        );
        assert_eq!(
            upsert_server("pg", "mysql", "n1", "8.4", 5432, now)
                .await
                .unwrap(),
            Err(ServerTaken::Slug)
        );
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "17", 5432, now)
                .await
                .unwrap(),
            Err(ServerTaken::Slug)
        );
        assert_eq!(
            upsert_server("pg", "pgsql", "n1", "18", 5433, now)
                .await
                .unwrap(),
            Err(ServerTaken::Slug)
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
        // Pending connections are never published unless explicitly included as the current create.
        assert!(
            valkey_acl_users(vk_id, None, None)
                .await
                .unwrap()
                .is_empty()
        );
        let only_c1 = valkey_acl_users(vk_id, Some(c1), None).await.unwrap();
        assert_eq!(only_c1.len(), 1);
        assert_eq!(only_c1[0].0, "cache-a");
        set_database_status(c1, "active", now).await.unwrap();
        set_database_status(c2, "active", now).await.unwrap();
        let acl_users = valkey_acl_users(vk_id, None, None).await.unwrap();
        assert_eq!(acl_users.len(), 2);
        assert_eq!(acl_users[0].0, "cache-a");
        assert_eq!(acl_users[1].0, "cache-b");
        let after_drop = valkey_acl_users(vk_id, None, Some(c1)).await.unwrap();
        assert_eq!(after_drop.len(), 1);
        assert_eq!(after_drop[0].0, "cache-b");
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
