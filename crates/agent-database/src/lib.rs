//! Node actions for managed PostgreSQL, MySQL and Valkey databases.

#![cfg(target_os = "linux")]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

mod destroy;
mod dump;
pub mod import;
mod init;
pub mod measure;
mod mysql;
mod privilege;
#[cfg(test)]
mod proof;
pub mod read;
mod register;
pub mod server;
mod session;
mod sql;
mod transfer;
mod valkey;

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection as _};
use zeroize::Zeroizing;

use server::{self as database, Driver};

pub use register::{register, test_clean};

/// The node settings used by managed database actions.
#[derive(Debug, Clone, Copy)]
pub struct Settings<'a> {
    pub prefix: &'a str,
    pub state: &'a str,
    pub postgres_port: u16,
}

/// A LAN listener the agent can publish after installing its firewall policy.
#[derive(Debug, Clone, Copy)]
pub struct LanListener {
    pub address: Ipv4Addr,
    pub port: NonZeroU16,
}

/// Statement and idle-in-transaction timeout for admin sqlx sessions, in milliseconds.
const ADMIN_TIMEOUT: &str = "30000";

/// Silences server-side statement and parameter logging for the current transaction while a SCRAM
/// verifier is installed (from Orbit's `sql_create.rs`).
const PG_QUIET: &str = "SET LOCAL log_statement = 'none'; SET LOCAL log_min_duration_statement = -1; \
    SET LOCAL log_min_duration_sample = -1; SET LOCAL log_transaction_sample_rate = 0; \
    SET LOCAL log_parameter_max_length = 0; SET LOCAL log_parameter_max_length_on_error = 0; \
    SET LOCAL log_min_error_statement = 'panic'; SET LOCAL log_min_messages = 'panic'; \
    SET LOCAL log_duration = off";

/// Orbit's `DatabaseStatements::NAME`: database and login names the statements may hold, at most
/// `max` bytes ([`Driver::database_name_max`], [`Driver::login_name_max`]).
fn valid_name_max(name: &str, max: usize) -> bool {
    (1..=max).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A server slug as the Hub admits it: lowercase letters or digits, words joined by single hyphens, at most 63
/// bytes. It names a Docker volume.
fn valid_slug(slug: &str) -> bool {
    (1..=63).contains(&slug.len())
        && slug.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// A replication login needs `wal_level=logical`; otherwise Orbit's `database.wal_level_not_logical`.
fn logical_wal(level: &str) -> Result<(), String> {
    if level == "logical" {
        return Ok(());
    }
    Err(format!(
        "database.wal_level_not_logical: replication needs wal_level=logical, the server has {level}"
    ))
}

/// The admin password fits on one line of the init container's stdin.
fn admin_password_ok(password: &str) -> bool {
    session::valid_password(password) && !password.contains(' ')
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, String> {
    params[key]
        .as_str()
        .ok_or_else(|| format!("params.{key} is required"))
}

fn name_param_max<'a>(params: &'a Value, key: &str, max: usize) -> Result<&'a str, String> {
    let name = str_param(params, key)?;
    if !valid_name_max(name, max) {
        return Err(format!("params.{key} is not a valid name"));
    }
    Ok(name)
}

fn bool_param(params: &Value, key: &str) -> Result<bool, String> {
    match &params[key] {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("params.{key} must be a boolean")),
    }
}

/// PostgreSQL's SCRAM-SHA-256 verifier, so the plaintext password never reaches the server
/// (Orbit's `DatabaseStatements::scram`).
pub fn scram(password: &str, salt: &[u8]) -> String {
    scram_with(password, salt, 4096)
}

fn scram_with(password: &str, salt: &[u8], iterations: u32) -> String {
    let mut salted = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut salted);
    let hmac = |key: &[u8], msg: &[u8]| {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
        mac.update(msg);
        mac.finalize().into_bytes()
    };
    let client_key = hmac(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let server_key = hmac(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256${iterations}:{}${}:{}",
        B64.encode(salt),
        B64.encode(stored_key),
        B64.encode(server_key)
    )
}

/// The salt and iteration count of a stored SCRAM-SHA-256 verifier.
fn salt() -> Result<[u8; 16], String> {
    use std::io::Read;
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf)
}

// ---- database_server.create ----

/// Params `{driver: "pgsql"|"mysql"|"redis", slug, tag, port, address, password, ...}`: `slug`
/// names the server's container and data volume, `address` is the node's private IPv4 address,
/// `password` is the admin password the Hub keeps encrypted. Runs the server as Orbit's
/// `database_server.create` does ([`database::run_server`] / [`valkey::server_create`]): published
/// on `address`, the Instance bridge when present, and the optional LAN address when the firewall
/// scopes it to its subnet. Answers the addresses and reported server version, never the password.
///
/// A server that runs and answers is recorded active on the node ([`database::update_active`]). A first create that
/// fails is not, so the database role never starts its container. The Hub rebinds an active server with this
/// action too. When that fails the server stays active on the node, as it does in the Hub's record, so it stays
/// watched and reachable.
pub fn server_create(
    settings: &Settings<'_>,
    params: &Value,
    bridge_gateway: impl FnOnce() -> Result<Option<Ipv4Addr>, String>,
    set_lan: impl Fn(&str, Option<LanListener>) -> Result<Option<Ipv4Addr>, String>,
) -> Result<Value, String> {
    run_and_record(settings, params, None, bridge_gateway, set_lan)
}

/// A person restarts a server. As [`server_create`] on its volume, in a new container with the command that servers have now, however well
/// the one from before fits. That one comes back when the new one does not answer.
pub fn server_restart(
    settings: &Settings<'_>,
    params: &Value,
    bridge_gateway: impl FnOnce() -> Result<Option<Ipv4Addr>, String>,
    set_lan: impl Fn(&str, Option<LanListener>) -> Result<Option<Ipv4Addr>, String>,
) -> Result<Value, String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let restart = now.map_or(0, |now| now.as_nanos()).to_string();
    let mut out = run_and_record(settings, params, Some(restart), bridge_gateway, set_lan)?;
    if out["changed"] != true {
        return Err("database.server_not_restarted: the container is the one from before".into());
    }
    out["restarted"] = json!(true);
    Ok(out)
}

fn run_and_record(
    settings: &Settings<'_>,
    params: &Value,
    restart: Option<String>,
    bridge_gateway: impl FnOnce() -> Result<Option<Ipv4Addr>, String>,
    set_lan: impl Fn(&str, Option<LanListener>) -> Result<Option<Ipv4Addr>, String>,
) -> Result<Value, String> {
    let Some(slug) = params["slug"].as_str().filter(|s| valid_slug(s)) else {
        return create_server(settings, params, restart, bridge_gateway, &set_lan);
    };
    let path = database::active_servers_file(settings.state);
    let out = create_server(settings, params, restart, bridge_gateway, &set_lan);
    let record_live = out
        .as_ref()
        .is_ok_and(|value| value["rebound"].as_bool() != Some(false));
    let recorded = record_create(&path, slug, record_live);
    // The create's own failure names the cause; a failure to record comes second.
    let out = out?;
    recorded?;
    Ok(out)
}

/// Records a `database_server.create` of `slug` in the active servers file `path`: a live server is in; a failed one
/// stays as it was, active when an earlier create made it live (a rebind).
fn record_create(path: &str, slug: &str, live: bool) -> Result<(), String> {
    database::update_active(path, |active| {
        if live {
            active.insert(slug.to_owned());
        }
    })
}

fn create_server(
    settings: &Settings<'_>,
    params: &Value,
    restart: Option<String>,
    bridge_gateway: impl FnOnce() -> Result<Option<Ipv4Addr>, String>,
    set_lan: impl Fn(&str, Option<LanListener>) -> Result<Option<Ipv4Addr>, String>,
) -> Result<Value, String> {
    let driver = params["driver"]
        .as_str()
        .and_then(Driver::parse)
        .ok_or("params.driver must be pgsql, mysql or redis")?;
    let slug = str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let tag = str_param(params, "tag")?;
    if tag != driver.pinned_tag() {
        return Err(format!(
            "the node runs {} {}, not {tag}",
            driver.display_name(),
            driver.pinned_tag()
        ));
    }
    let port = params["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .and_then(NonZeroU16::new)
        .ok_or("params.port must be between 1 and 65535")?;
    let address: std::net::Ipv4Addr = str_param(params, "address")?
        .parse()
        .ok()
        .filter(std::net::Ipv4Addr::is_private)
        .ok_or("database.network_unavailable: params.address must be a private IPv4 address")?;
    let password = str_param(params, "password")?;
    if !admin_password_ok(password) {
        return Err(session::PASSWORD_ERROR.into());
    }
    let mut server = database::server(settings.prefix, driver, slug, port.get());
    if restart.is_some() && !database::container_exists(&server.container)? {
        // Only Orbit's own container holds the data that a new one goes on with.
        return Err("database.server_container_missing: there is no container to restart".into());
    }
    server.restart = restart;
    if bool_param(params, "rebind")?
        && !database::container_exists(&server.container)?
        && std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from((address, port.get())),
            std::time::Duration::from_secs(2),
        )
        .is_ok()
    {
        return Ok(json!({
            "rebound": false,
            "addresses": [address.to_string()],
            "bridge_address": Value::Null,
            "lan_address": Value::Null,
        }));
    }
    let bridge = bridge_gateway()?;
    let lan = match params.get("lan_address") {
        None => None,
        Some(value) => {
            let address = value
                .as_str()
                .and_then(|address| address.parse::<std::net::Ipv4Addr>().ok())
                .filter(std::net::Ipv4Addr::is_private)
                .ok_or("database.network_unavailable: params.lan_address must be a private IPv4 address")?;
            set_lan(slug, Some(LanListener { address, port }))?
        }
    };
    let mut binds = vec![address];
    binds.extend(bridge.filter(|b| *b != address));
    binds.extend(lan.filter(|ip| *ip != address && Some(*ip) != bridge));

    let (changed, version) = match driver {
        Driver::Pgsql => init::postgres(&server, &binds, password)?,
        Driver::Mysql => init::mysql(&server, &binds, password)?,
        Driver::Redis => valkey::server_create(
            settings.state,
            &server,
            &binds,
            password,
            &valkey::parse_users(params)?,
        )?,
    };
    // Keep the old guard until Docker finishes removing its LAN listener.
    if lan.is_none() {
        set_lan(slug, None)?;
    }
    Ok(json!({
        "container": server.container, "port": port, "version": version, "changed": changed,
        "addresses": binds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bridge_address": bridge.map(|b| b.to_string()),
        "lan_address": lan.map(|ip| ip.to_string()),
    }))
}

// ---- database_server.destroy ----

/// Removes the labelled container and keeps the data volume for a later create.
pub fn server_destroy(
    settings: &Settings<'_>,
    params: &Value,
    clear_lan: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Value, String> {
    let driver = params["driver"]
        .as_str()
        .and_then(Driver::parse)
        .ok_or("params.driver must be pgsql, mysql or redis")?;
    let slug = str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let server = database::server(settings.prefix, driver, slug, driver.container_port());
    let removed = database::remove(&server)?;
    clear_lan(slug)?;
    database::update_active(&database::active_servers_file(settings.state), |active| {
        active.remove(slug);
    })?;
    Ok(
        json!({"container": server.container, "removed": removed, "volume": server.volume, "backend": "absent"}),
    )
}

// ---- database_server.transfer_* ----

/// `database_server.transfer_export`: takes the server off the node, stops it and archives its stopped data volume.
/// `send` sends the archive file, with its SHA-256 and size, on its way. See [`orbit_proto::action::DATABASE_SERVER_TRANSFER_EXPORT`].
pub fn server_transfer_export(
    settings: &Settings<'_>,
    params: &Value,
    send: impl FnOnce(&std::path::Path, &str, u64) -> Result<(), String>,
) -> Result<Value, String> {
    transfer::export(&transfer::Docker, settings, params, send)
}

/// `database_server.transfer_import`: `receive` brings the archive into a new file and
/// answers its SHA-256 and size; the verified archive becomes the data volume and the server runs on it as
/// [`server_create`] runs it. See [`orbit_proto::action::DATABASE_SERVER_TRANSFER_IMPORT`].
pub fn server_transfer_import(
    settings: &Settings<'_>,
    params: &Value,
    receive: impl FnOnce(&std::path::Path) -> Result<(String, u64), String>,
    bridge_gateway: impl FnOnce() -> Result<Option<Ipv4Addr>, String>,
    set_lan: impl Fn(&str, Option<LanListener>) -> Result<Option<Ipv4Addr>, String>,
) -> Result<Value, String> {
    transfer::import(
        &transfer::Docker,
        settings,
        params,
        receive,
        || server_create(settings, params, bridge_gateway, &set_lan),
        |slug| set_lan(slug, None).map(drop),
    )
}

/// `database_server.transfer_retire`: removes the server's containers and data volume from the node.
/// See [`orbit_proto::action::DATABASE_SERVER_TRANSFER_RETIRE`].
pub fn server_transfer_retire(
    settings: &Settings<'_>,
    params: &Value,
    clear_lan: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Value, String> {
    transfer::retire(&transfer::Docker, settings, params, clear_lan)
}

/// `database_server.transfer_restore`: runs the exported source server again on its untouched volume, as
/// [`server_create`] runs it. See [`orbit_proto::action::DATABASE_SERVER_TRANSFER_RESTORE`].
pub fn server_transfer_restore(
    settings: &Settings<'_>,
    params: &Value,
    bridge_gateway: impl FnOnce() -> Result<Option<Ipv4Addr>, String>,
    set_lan: impl Fn(&str, Option<LanListener>) -> Result<Option<Ipv4Addr>, String>,
) -> Result<Value, String> {
    transfer::restore(settings, params, || {
        server_create(settings, params, bridge_gateway, set_lan)
    })
}

// ---- database.create ----

fn reserved_login(driver: Driver, name: &str) -> bool {
    match driver {
        Driver::Pgsql => name == "postgres" || name.starts_with("pg_"),
        Driver::Mysql => mysql::reserved_user(name),
        Driver::Redis => name == "default",
    }
}

fn system_database(driver: Driver, name: &str) -> bool {
    match driver {
        Driver::Pgsql => name == "postgres" || name.starts_with("template"),
        Driver::Mysql => mysql::system_database(name),
        Driver::Redis => false,
    }
}

/// Installs the SCRAM verifier from the transaction-local `creation.verifier` setting, so the
/// verifier travels only as a bound parameter (Orbit's `sql_create.rs::pg_install_sql`).
fn pg_install_verifier_sql(owner: &str) -> String {
    format!(
        "DO $$ BEGIN EXECUTE format('ALTER ROLE %I PASSWORD %L', '{owner}', current_setting('creation.verifier')); END $$"
    )
}

/// `CREATE DATABASE` DDL with optional builtin locale (Orbit's `sql_create.rs::pg_create_database_sql`).
fn pg_create_database_sql(database: &str, owner: &str, locale: Option<&str>) -> String {
    let locale = locale.map_or_else(String::new, |l| {
        format!(" TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE '{l}'")
    });
    format!("CREATE DATABASE \"{database}\" OWNER \"{owner}\"{locale}")
}

fn pg_restrict_database_sql(database: &str) -> String {
    format!("REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC")
}

fn pg_restrict_schema_sql(owner: &str) -> String {
    format!("REVOKE CREATE ON SCHEMA public FROM PUBLIC; GRANT ALL ON SCHEMA public TO \"{owner}\"")
}

fn create_conflict(database: &str, user: &str) -> orbit_proto::ActionError {
    orbit_proto::ActionError::coded(
        "database.name_conflict",
        format_args!(
            "the server already holds a login or database named {database} or {user} that Orbit did not make"
        ),
    )
}

async fn pg_exec(conn: &mut sqlx::PgConnection, sql: String) -> Result<(), String> {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(conn)
        .await
        .map(drop)
        .map_err(|_| "database.query_failed: the database statement failed".to_owned())
}

async fn pg_install_verifier(
    conn: &mut sqlx::PgConnection,
    role: &str,
    verifier: &str,
) -> Result<(), String> {
    sqlx::raw_sql(PG_QUIET)
        .execute(&mut *conn)
        .await
        .map_err(|_| "database.query_failed: failed to silence session logging".to_owned())?;
    sqlx::query("SELECT set_config('creation.verifier', $1, true)")
        .bind(verifier)
        .execute(&mut *conn)
        .await
        .map_err(|_| "database.query_failed: failed to stage password verifier".to_owned())?;
    pg_exec(&mut *conn, pg_install_verifier_sql(role)).await
}

async fn pg_database_owner_matches(
    conn: &mut sqlx::PgConnection,
    database: &str,
    owner: &str,
) -> Result<Option<bool>, String> {
    sqlx::query_scalar::<_, bool>(
        "SELECT pg_get_userbyid(datdba) = $2::name FROM pg_catalog.pg_database WHERE datname = $1::name",
    )
    .bind(database)
    .bind(owner)
    .fetch_optional(conn)
    .await
    .map_err(|_| "database.query_failed: failed to read database ownership".to_owned())
}

async fn pg_role_exists(conn: &mut sqlx::PgConnection, name: &str) -> Result<bool, String> {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_roles WHERE rolname = $1::name)")
        .bind(name)
        .fetch_one(conn)
        .await
        .map_err(|_| "database.query_failed: failed to read PostgreSQL users".into())
}

async fn create_async(
    admin: &session::Admin,
    databases: &[&str],
    user: &str,
    password: &str,
    locale: Option<&str>,
) -> Result<(), orbit_proto::ActionError> {
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let mut missing = Vec::new();
    for db in databases {
        match pg_database_owner_matches(&mut conn, db, user).await? {
            Some(false) => return Err(create_conflict(db, user)),
            Some(true) => {}
            None => missing.push(*db),
        }
    }

    let verifier = Zeroizing::new(scram(password, &salt()?));
    let mut role = conn
        .begin()
        .await
        .map_err(|_| "database.query_failed: failed to start role transaction")?;
    if !pg_role_exists(&mut role, user).await? {
        pg_exec(&mut role, pg_user_create_role_sql(user)).await?;
    }
    pg_install_verifier(&mut role, user, &verifier).await?;
    pg_exec(&mut role, pg_user_alter_sql(user, false)).await?;
    role.commit()
        .await
        .map_err(|_| "database.query_failed: failed to commit role transaction")?;

    for db in missing {
        pg_exec(&mut conn, pg_create_database_sql(db, user, locale)).await?;
    }
    for db in databases {
        pg_exec(&mut conn, pg_restrict_database_sql(db)).await?;
        let mut inside = admin.pg_connect(db, Some(ADMIN_TIMEOUT)).await?;
        pg_exec(&mut inside, pg_restrict_schema_sql(user)).await?;
    }
    register::pg_prove_login(admin, databases[0], user, password)
        .await
        .map_err(Into::into)
}

/// Parses the optional `databases` list for `database.create` (primary + test pool databases),
/// defaulting to `[primary]` when omitted. At most 34 databases (`1 + 1 + 32`).
fn create_databases_param<'a>(
    params: &'a Value,
    primary: &'a str,
    db_max: usize,
) -> Result<Vec<&'a str>, String> {
    match &params["databases"] {
        Value::Null => Ok(vec![primary]),
        Value::Array(items) => {
            if items.is_empty() || items.len() > 34 {
                return Err("params.databases must hold 1 to 34 database names".into());
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let name = item
                    .as_str()
                    .filter(|n| valid_name_max(n, db_max))
                    .ok_or("params.databases holds an invalid database name")?;
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            if !out.contains(&primary) {
                return Err("params.databases must include params.database".into());
            }
            Ok(out)
        }
        _ => Err("params.databases must be an array".into()),
    }
}

pub fn create(settings: &Settings<'_>, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return valkey::user_create(settings, params).map_err(Into::into);
    }
    let db_max = driver.database_name_max();
    let user_max = driver.login_name_max();
    let database = name_param_max(params, "database", db_max)?;
    let databases = create_databases_param(params, database, db_max)?;
    let user = name_param_max(params, "username", user_max)?;
    let password = str_param(params, "password")?;
    session::check_password(driver, password)?;
    let test_prefix = match &params["test_prefix"] {
        Value::Null => None,
        Value::String(p) if valid_name_max(p, db_max) => Some(p.as_str()),
        _ => return Err("params.test_prefix is not a valid name".into()),
    };
    match driver {
        Driver::Pgsql => {
            if user == "postgres" || user.starts_with("pg_") {
                return Err("database.user_reserved: the owner is a system role".into());
            }
            for db in &databases {
                if *db == "postgres" || db.starts_with("template") {
                    return Err("database.system_database: the database name is reserved".into());
                }
            }
            let locale = match &params["locale"] {
                Value::Null => None,
                Value::String(l) if l == "C" || l == "C.UTF-8" => Some(l.as_str()),
                _ => return Err("params.locale must be C or C.UTF-8".into()),
            };
            let admin = session::Admin::from_params(settings, params)?;
            session::block_on(create_async(&admin, &databases, user, password, locale))??;
        }
        Driver::Mysql => {
            for db in &databases {
                if mysql::system_database(db) {
                    return Err("database.name_reserved: the database name is reserved".into());
                }
            }
            if mysql::reserved_owner(user) {
                return Err("database.user_reserved: the owner is a system account".into());
            }
            if !params["locale"].is_null() {
                return Err(
                    "database.driver_unsupported: Database locale requires a PostgreSQL Database server."
                        .into(),
                );
            }
            let admin = session::Admin::from_params(settings, params)?;
            session::block_on(mysql::create_async(
                &admin,
                database,
                &databases,
                user,
                password,
                test_prefix,
            ))??;
        }
        Driver::Redis => unreachable!(),
    }
    Ok(json!({
        "database": database,
        "databases": databases,
        "username": user,
        "login_checked": true,
    }))
}

// ---- database.destroy ----

pub use destroy::destroy;

// ---- database_user.create ----

pub struct UserSpec<'a> {
    pub database: &'a str,
    pub owner: &'a str,
    pub user: &'a str,
    pub read_only: bool,
    pub replication: bool,
    pub recorded_read_only: Option<bool>,
}

impl UserSpec<'_> {
    /// A replication login only reads (Orbit's `sql_user`).
    fn effective_read_only(&self) -> bool {
        self.read_only || self.replication
    }
}

fn pg_user_create_role_sql(user: &str) -> String {
    format!(
        "CREATE ROLE \"{user}\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS"
    )
}

fn pg_user_alter_sql(user: &str, replication: bool) -> String {
    let repl = if replication {
        "REPLICATION"
    } else {
        "NOREPLICATION"
    };
    format!("ALTER ROLE \"{user}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE {repl} NOBYPASSRLS")
}

/// Exact database, schema, table, sequence and default-privilege grants for one PostgreSQL user
/// (Orbit's `sql_user.rs::pg_grants`).
fn pg_user_grants_sql(u: &UserSpec) -> String {
    let UserSpec {
        database,
        owner,
        user,
        ..
    } = *u;
    let (tables, sequences) = if u.effective_read_only() {
        ("SELECT", "SELECT")
    } else {
        (
            "SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER",
            "USAGE, SELECT, UPDATE",
        )
    };
    format!(
        "REVOKE ALL ON DATABASE \"{database}\" FROM \"{user}\";\n\
         GRANT CONNECT ON DATABASE \"{database}\" TO \"{user}\";\n\
         REVOKE ALL ON SCHEMA public FROM \"{user}\";\n\
         GRANT USAGE ON SCHEMA public TO \"{user}\";\n\
         REVOKE ALL ON ALL TABLES IN SCHEMA public FROM \"{user}\";\n\
         REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public REVOKE ALL ON TABLES FROM \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public REVOKE ALL ON SEQUENCES FROM \"{user}\";\n\
         GRANT {tables} ON ALL TABLES IN SCHEMA public TO \"{user}\";\n\
         GRANT {sequences} ON ALL SEQUENCES IN SCHEMA public TO \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT {tables} ON TABLES TO \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT {sequences} ON SEQUENCES TO \"{user}\";\n"
    )
}

async fn user_create_async(
    admin: &session::Admin,
    spec: &UserSpec<'_>,
    password: &str,
) -> Result<(), String> {
    let mut conn = admin.pg_connect(spec.database, Some(ADMIN_TIMEOUT)).await?;
    if spec.replication {
        let wal: String = sqlx::query_scalar("SHOW wal_level")
            .fetch_one(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to read wal_level")?;
        logical_wal(wal.trim())?;
    }
    let mut role = conn
        .begin()
        .await
        .map_err(|_| "database.query_failed: failed to start user transaction")?;
    if !pg_role_exists(&mut role, spec.user).await? {
        pg_exec(&mut role, pg_user_create_role_sql(spec.user)).await?;
    }
    let verifier = Zeroizing::new(scram(password, &salt()?));
    pg_install_verifier(&mut role, spec.user, &verifier).await?;
    pg_exec(&mut role, pg_user_alter_sql(spec.user, spec.replication)).await?;
    pg_exec(&mut role, pg_user_grants_sql(spec)).await?;
    role.commit()
        .await
        .map_err(|_| "database.query_failed: failed to commit user transaction")?;

    // Prove the user can log in over TCP with its exact password (blanks included) and holds the expected role flags and entry privileges.
    let user_options = session::pg_options(
        admin.address,
        admin.port,
        spec.user,
        password,
        spec.database,
        Some(ADMIN_TIMEOUT),
    );
    let mut user_conn = session::pg_connect(&user_options).await?;
    let checked: Result<bool, _> = sqlx::query_scalar(concat!(
        "SELECT current_user::text = $1 \
            AND current_database()::text = $2 \
            AND has_database_privilege(current_database(), 'CONNECT') \
            AND has_schema_privilege('public', 'USAGE') \
            AND ( \
                SELECT r.rolreplication = $3 AND NOT ",
        privilege::pg_elevated!(),
        " FROM pg_catalog.pg_roles r \
                WHERE r.rolname = current_user \
            )",
    ))
    .bind(spec.user)
    .bind(spec.database)
    .bind(spec.replication)
    .fetch_one(&mut user_conn)
    .await;
    let _ = user_conn.close().await;
    match checked {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "database.user_login_failed: login or grants check for {} failed",
            spec.user
        )),
        Err(_) => Err(format!(
            "database.user_login_failed: login check query for {} failed",
            spec.user
        )),
    }
}

pub fn user_create(settings: &Settings<'_>, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return Err(
            "database.driver_unsupported: Database users require a PostgreSQL or MySQL Database server."
                .into(),
        );
    }
    let replication = bool_param(params, "replication")?;
    if driver == Driver::Mysql && replication {
        return Err(
            "database.driver_unsupported: Replication users require a PostgreSQL Database server."
                .into(),
        );
    }
    let db_max = driver.database_name_max();
    let user_max = driver.login_name_max();
    let recorded_read_only = match &params["recorded_read_only"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => return Err("params.recorded_read_only must be a boolean".into()),
    };
    let spec = UserSpec {
        database: name_param_max(params, "database", db_max)?,
        owner: name_param_max(params, "owner", user_max)?,
        user: name_param_max(params, "username", user_max)?,
        read_only: bool_param(params, "read_only")?,
        replication,
        recorded_read_only,
    };
    let reserved = match driver {
        Driver::Pgsql => {
            spec.user == "postgres" || spec.user.starts_with("pg_") || spec.user == spec.owner
        }
        Driver::Mysql => mysql::reserved_user(spec.user) || spec.user == spec.owner,
        Driver::Redis => unreachable!(),
    };
    if reserved {
        return Err("database.user_reserved: the login is the owner or a system role".into());
    }
    let password = str_param(params, "password")?;
    session::check_password(driver, password)?;
    if driver == Driver::Mysql && spec.replication {
        return Err(
            "database.driver_unsupported: Replication users require a PostgreSQL Database server."
                .into(),
        );
    }
    let admin = session::Admin::from_params(settings, params)?;
    match driver {
        Driver::Pgsql => session::block_on(user_create_async(&admin, &spec, password))??,
        Driver::Mysql => session::block_on(mysql::user_create_async(&admin, &spec, password))??,
        Driver::Redis => unreachable!(),
    }
    Ok(json!({
        "database": spec.database,
        "username": spec.user,
        "read_only": spec.effective_read_only(),
        "replication": spec.replication,
        "login_checked": true,
    }))
}

#[cfg(test)]
pub(crate) mod pg_test {
    use std::net::Ipv4Addr;

    use super::*;

    /// Connection details for a throwaway PostgreSQL 18 container named `<ORBIT_TEST_PG_PREFIX>-postgres`.
    pub struct Target {
        pub settings: Settings<'static>,
        pub address: Ipv4Addr,
        pub root_password: String,
    }

    impl Target {
        pub fn from_env() -> Self {
            let _prefix = std::env::var("ORBIT_TEST_PG_PREFIX")
                .expect("ORBIT_TEST_PG_PREFIX names the throwaway PostgreSQL container's prefix");
            let mut settings = super::test_settings();
            if let Ok(port) = std::env::var("ORBIT_TEST_PG_PORT") {
                settings.postgres_port = port.parse().expect("ORBIT_TEST_PG_PORT");
            }
            let address: Ipv4Addr = std::env::var("ORBIT_TEST_PG_ADDRESS")
                .expect("ORBIT_TEST_PG_ADDRESS names the throwaway server's published address")
                .parse()
                .expect("IPv4 address");
            let root_password =
                std::env::var("ORBIT_TEST_PG_PASSWORD").unwrap_or_else(|_| "x".to_owned());
            Self {
                settings,
                address,
                root_password,
            }
        }

        pub fn admin(&self) -> session::Admin {
            session::Admin::new(
                self.address,
                self.settings.postgres_port,
                &self.root_password,
            )
        }

        pub fn admin_exec(&self, db: &str, sql: &str) {
            let options = self.admin().pg_options(db, Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&options)
                    .await
                    .unwrap_or_else(|e| panic!("admin connect to {db}: {e}"));
                let res = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                    .execute(&mut conn)
                    .await;
                let _ = conn.close().await;
                res.unwrap_or_else(|e| panic!("{sql}: {e}"));
            })
            .unwrap();
        }

        pub fn login_exec(
            &self,
            user: &str,
            password: &str,
            db: &str,
            sql: &str,
        ) -> Result<(), String> {
            let options = session::pg_options(
                self.address,
                self.settings.postgres_port,
                user,
                password,
                db,
                Some(ADMIN_TIMEOUT),
            );
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&options)
                    .await
                    .map_err(|e| e.to_string())?;
                let res = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                    .execute(&mut conn)
                    .await
                    .map(drop)
                    .map_err(|e| e.to_string());
                let _ = conn.close().await;
                res
            })?
        }

        pub fn login_scalar_text(
            &self,
            user: &str,
            password: &str,
            db: &str,
            query: &str,
        ) -> Result<String, String> {
            let options = session::pg_options(
                self.address,
                self.settings.postgres_port,
                user,
                password,
                db,
                Some(ADMIN_TIMEOUT),
            );
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&options)
                    .await
                    .map_err(|e| e.to_string())?;
                let res: Result<String, _> = sqlx::query_scalar(AssertSqlSafe(query.to_owned()))
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|e| e.to_string());
                let _ = conn.close().await;
                res
            })?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed rebind keeps an active server watched; a failed first create is not recorded.
    #[test]
    fn a_failed_create_keeps_an_active_server_and_skips_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("database-servers.json");
        let path = path.to_str().unwrap();

        record_create(path, "main", true).unwrap();

        // The Hub rebinds `main`, and the create fails.
        record_create(path, "main", false).unwrap();
        assert_eq!(
            database::read_active(path).unwrap(),
            Some(["main".to_owned()].into())
        );

        // A new server's create fails and is not added to the active list.
        record_create(path, "broken", false).unwrap();
        assert_eq!(
            database::read_active(path).unwrap(),
            Some(["main".to_owned()].into())
        );
    }

    #[test]
    fn scram_matches_postgres() {
        // RFC 7677's algorithm for password "secret", checked against Python's hashlib.
        let salt = B64.decode("c2FsdHNhbHRzYWx0c2FsdA==").unwrap();
        assert_eq!(
            scram("secret", &salt),
            "SCRAM-SHA-256$4096:c2FsdHNhbHRzYWx0c2FsdA==$Ce3wZiZ+yIBCjltccfRiqM0+XDsLE3qPdkEeZKe3hus=:k3q4nlLsA09ST5FLo9zNmfyXR+Ci1J4KmBK5JRVSxeI="
        );
    }

    pub(super) const ATTEMPT: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn user_sql_grants_exactly() {
        let spec = UserSpec {
            database: "shop",
            owner: "shop",
            user: "reader",
            read_only: true,
            replication: false,
            recorded_read_only: None,
        };

        let alter = pg_user_alter_sql(spec.user, spec.replication);
        assert_eq!(
            alter,
            "ALTER ROLE \"reader\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS"
        );
        let grants = pg_user_grants_sql(&spec);
        assert!(grants.contains("GRANT SELECT ON ALL TABLES IN SCHEMA public TO \"reader\";"));
        assert!(grants.contains("GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO \"reader\";"));

        let rw = pg_user_grants_sql(&UserSpec {
            read_only: false,
            ..spec
        });
        assert!(rw.contains(
            "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER ON TABLES"
        ));
        assert!(rw.contains("GRANT USAGE, SELECT, UPDATE ON SEQUENCES"));
    }

    #[test]
    fn a_replication_user_only_reads() {
        let spec = UserSpec {
            database: "shop",
            owner: "shop",
            user: "powersync",
            read_only: false,
            replication: true,
            recorded_read_only: None,
        };
        assert!(spec.effective_read_only());
        let alter = pg_user_alter_sql(spec.user, spec.replication);
        assert!(alter.contains("NOCREATEROLE REPLICATION NOBYPASSRLS"));
        let sql = pg_user_grants_sql(&spec);
        assert!(sql.contains("GRANT SELECT ON ALL TABLES IN SCHEMA public TO \"powersync\";"));
        assert!(sql.contains("GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO \"powersync\";"));
        for write in ["INSERT", "UPDATE", "DELETE", "TRUNCATE"] {
            assert!(!sql.contains(write), "{write}");
        }
    }

    /// Runs the user actions against a real PostgreSQL server: a container named `<prefix>-postgres` started with
    /// `wal_level=logical` and reachable over its private IPv4 address. `ORBIT_TEST_PG_PREFIX` names the prefix:
    ///
    /// ```sh
    /// docker run -d --name alttest-postgres -e POSTGRES_PASSWORD=x \
    ///   -e POSTGRES_INITDB_ARGS='--auth-local=peer --auth-host=scram-sha-256' postgres:18 -c wal_level=logical
    /// ORBIT_TEST_PG_PREFIX=alttest cargo test -p orbit-agent users_on_a_real_server -- --ignored
    /// ```
    #[test]
    #[ignore = "needs a PostgreSQL container; see the doc comment"]
    fn users_on_a_real_server() {
        let t = pg_test::Target::from_env();
        t.admin_exec("postgres", "DROP DATABASE IF EXISTS shop WITH (FORCE)");
        for role in ["powersync", "spaced", "retried", "intruder", "shop"] {
            t.admin_exec("postgres", &format!("DROP ROLE IF EXISTS \"{role}\""));
        }
        create(
            &t.settings,
            &json!({
                "address": t.address.to_string(),
                "root_password": t.root_password,
                "database": "shop",
                "username": "shop",
                "password": "owner-pw",
                "attempt": ATTEMPT,
            }),
        )
        .unwrap();
        // database.import proves Orbit's privilege rule from the owner's own session: any membership refuses.
        let import_owner = || {
            session::block_on(import::owner_proven(
                Driver::Pgsql,
                t.address,
                t.settings.postgres_port,
                "shop",
                "owner-pw",
                "shop",
            ))
            .unwrap()
        };
        assert!(import_owner(), "a plain owner passes the import check");
        t.admin_exec("postgres", "GRANT pg_read_all_data TO shop;\n");
        assert!(!import_owner(), "an owner with a membership is refused");
        t.admin_exec("postgres", "REVOKE pg_read_all_data FROM shop;\n");
        assert!(import_owner());
        t.login_exec(
            "shop",
            "owner-pw",
            "shop",
            "CREATE TABLE items (id serial PRIMARY KEY, name text);\nINSERT INTO items (name) VALUES ('a');\n",
        )
        .unwrap();
        let user = |name: &str, password: &str, extra: Value| {
            let mut params = json!({
                "address": t.address.to_string(),
                "root_password": t.root_password,
                "database": "shop",
                "owner": "shop",
                "username": name,
                "password": password,
            });
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            user_create(&t.settings, &params)
        };

        // A replication login reads but never writes, even without read_only.
        let out = user("powersync", "sync-pw", json!({"replication": true})).unwrap();
        assert_eq!(out["read_only"], true);
        assert_eq!(
            t.login_scalar_text(
                "powersync",
                "sync-pw",
                "shop",
                "SELECT count(*)::text FROM items"
            )
            .unwrap(),
            "1"
        );
        for write in [
            "INSERT INTO items (name) VALUES ('b')",
            "UPDATE items SET name = 'c'",
            "DELETE FROM items",
            "TRUNCATE items",
        ] {
            let err = t
                .login_exec("powersync", "sync-pw", "shop", write)
                .unwrap_err();
            assert!(err.contains("permission denied"), "{write}: {err}");
        }

        // Blanks around a password are part of it.
        user("spaced", " secret ", json!({})).unwrap();
        assert!(
            t.login_exec("spaced", "secret", "shop", "SELECT 1")
                .is_err()
        );

        // A create that stopped after the login was made (the Hub recorded no user) succeeds on retry.
        let retry_verifier = scram("retry-pw", &salt().unwrap());
        t.admin_exec(
            "shop",
            &format!(
                "CREATE ROLE \"retried\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD '{retry_verifier}';\n"
            ),
        );
        user("retried", "retry-pw", json!({})).unwrap();
        user("retried", "retry-pw", json!({})).unwrap();

        // A login Orbit did not make keeps its name.
        t.admin_exec(
            "postgres",
            "CREATE ROLE intruder LOGIN PASSWORD 'their-pw';\n",
        );
        let err = user("intruder", "mine-pw", json!({})).unwrap_err();
        assert!(err.contains("database.name_conflict"), "{err}");
        let err = user("retried", "other-pw", json!({})).unwrap_err();
        assert!(err.contains("database.name_conflict"), "{err}");
        assert!(
            t.login_exec("intruder", "their-pw", "postgres", "SELECT 1")
                .is_ok()
        );
    }

    #[test]
    fn server_destroy_refuses_unknown_driver() {
        let settings = test_settings();
        assert_eq!(
            server_destroy(&settings, &json!({"driver": "oracle"}), |_| unreachable!()),
            Err("params.driver must be pgsql, mysql or redis".into())
        );
    }

    #[test]
    fn replication_without_logical_wal_answers_orbits_code() {
        assert_eq!(logical_wal("logical"), Ok(()));
        assert!(
            logical_wal("replica")
                .unwrap_err()
                .starts_with("database.wal_level_not_logical: ")
        );
    }

    #[test]
    fn the_admin_password_is_printable_ascii() {
        assert!(admin_password_ok(&"0f".repeat(24)));
        for bad in [
            "",
            "two words",
            "line\nbreak",
            "caf\u{e9}",
            "nul\0",
            &"a".repeat(1025),
        ] {
            assert!(!admin_password_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn server_actions_take_a_slug_that_can_name_a_volume() {
        let settings = test_settings();
        for params in [
            json!({"driver": "pgsql"}),
            json!({"driver": "pgsql", "slug": "../x"}),
        ] {
            assert!(
                server_destroy(&settings, &params, |_| unreachable!()).is_err(),
                "{params}"
            );
            let mut create = params.clone();
            create["tag"] = json!(Driver::Pgsql.pinned_tag());
            assert!(
                server_create(&settings, &create, || unreachable!(), |_, _| unreachable!())
                    .unwrap_err()
                    .contains("slug"),
                "{create}"
            );
        }
        assert!(valid_slug("main-pg2"));
        for bad in ["", "-a", "a-", "a--b", "A", "a_b", &"a".repeat(64)] {
            assert!(!valid_slug(bad), "{bad:?}");
        }
    }

    /// A real run on a throwaway node, as root, against its Docker and PostgreSQL 18:
    /// `ORBIT_PROOF_ADDRESS=<private IPv4> ORBIT_PROOF_PREFIX=<prefix> ORBIT_PROOF_PORT=<port> <test binary> --ignored
    /// real_server`. It makes and removes `<prefix>-postgres` and `<prefix>-proof-data`.

    #[test]
    fn names_are_checked() {
        assert!(valid_name_max("shop_dev", 63));
        for bad in ["", "a-b", "a\"b", "a b", &"a".repeat(64)] {
            assert!(!valid_name_max(bad, 63), "{bad:?}");
        }
    }

    #[test]
    fn sealed_database_create_order_opens_and_rejects_bad_passwords_without_echo() {
        let key = orbit_proto::seal::SealKey::generate();
        let owner_password = "owner-secret-password-42";
        let order = orbit_proto::Order::sealed(
            "op-create.0".into(),
            orbit_proto::action::DATABASE_CREATE.into(),
            "db-node",
            &json!({
                "address": "10.0.0.7",
                "root_password": "admin-secret-password-99",
                "database": "shop_dev",
                "username": "shop_dev",
                "password": owner_password,
                "locale": "C.UTF-8",
                "attempt": ATTEMPT,
            }),
            chrono::Utc::now() + chrono::TimeDelta::minutes(5),
            &key.public(),
        )
        .unwrap();
        let wire = serde_json::to_string(&order).unwrap();
        assert!(!wire.contains(owner_password), "wire order leaked password");
        assert!(
            !wire.contains("admin-secret-password-99"),
            "wire order leaked root_password"
        );
        assert!(
            !wire.contains("\"password\""),
            "wire order exposed password key"
        );
        assert!(
            !wire.contains("\"root_password\""),
            "wire order exposed root_password key"
        );

        let opened = order.open("db-node", &key).unwrap();
        assert_eq!(opened["password"], owner_password);
        let verifier = scram(opened["password"].as_str().unwrap(), &salt().unwrap());
        let role_sql = pg_user_create_role_sql(opened["username"].as_str().unwrap());
        let install_sql = pg_install_verifier_sql(opened["username"].as_str().unwrap());
        let db_sql = pg_create_database_sql(
            opened["database"].as_str().unwrap(),
            opened["username"].as_str().unwrap(),
            opened["locale"].as_str(),
        );
        for sql in [&role_sql, &install_sql, &db_sql] {
            assert!(
                !sql.contains(owner_password),
                "SQL leaked plaintext password"
            );
            assert!(
                !sql.contains(&verifier),
                "SQL interpolated verifier instead of binding it"
            );
        }
        assert!(verifier.starts_with("SCRAM-SHA-256$4096:"));

        let settings = test_settings();
        for bad in [
            "",
            "line1\nSELECT 1;",
            "bad\0pw",
            "tab\there",
            "p\u{e4}ssword",
            &"x".repeat(1025),
        ] {
            let err = create(
                &settings,
                &json!({"database": "shop_dev", "username": "shop_dev", "password": bad, "attempt": ATTEMPT}),
            )
            .unwrap_err();
            assert_eq!(err.message(), session::PASSWORD_ERROR);
            assert!(!err.message().contains("SELECT 1;"));
            let err = user_create(
                &settings,
                &json!({"database": "shop_dev", "owner": "shop_dev", "username": "reader", "password": bad}),
            )
            .unwrap_err();
            assert_eq!(err, session::PASSWORD_ERROR);
        }

        // Admin credentials and server address are required and validated without echoing secrets.
        for bad_root in ["", "bad\nSELECT 1;", "caf\u{e9}"] {
            let err = create(
                &settings,
                &json!({
                    "address": "10.0.0.7",
                    "root_password": bad_root,
                    "database": "shop_dev",
                    "username": "shop_dev",
                    "password": "good-password",
                    "attempt": ATTEMPT,
                }),
            )
            .unwrap_err();
            assert_eq!(err.message(), session::ROOT_PASSWORD_ERROR);
            assert!(!err.message().contains("SELECT 1;"));
        }
        assert!(
            create(
                &settings,
                &json!({
                    "address": "203.0.113.5",
                    "root_password": "admin-password",
                    "database": "shop_dev",
                    "username": "shop_dev",
                    "password": "good-password",
                    "attempt": ATTEMPT,
                }),
            )
            .unwrap_err()
            .message()
            .contains("private IPv4")
        );
        assert_eq!(
            destroy(
                &settings,
                &json!({
                    "address": "10.0.0.7",
                    "root_password": "bad\npw",
                    "database": "shop_dev",
                    "owner": "shop_dev",
                    "users": [],
                    "attempt": ATTEMPT,
                    "strict": true,
                }),
            )
            .unwrap_err(),
            session::ROOT_PASSWORD_ERROR
        );
    }
}

#[cfg(test)]
fn test_settings() -> Settings<'static> {
    Settings {
        prefix: "orbit",
        state: "",
        postgres_port: 5432,
    }
}
