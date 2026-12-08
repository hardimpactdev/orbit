//! The database actions on a node's database servers (PostgreSQL 18, MySQL 8.4, and Valkey 8.1
//! Docker containers `<prefix>-db-<slug>`). SQL actions run through sqlx over the server's
//! published private address; Valkey actions speak RESP2 over TCP and publish hash-only ACL files
//! atomically to `/data/users.acl`.
//!
//! - `database_server.create`: runs the pinned engine container on the node's private address and
//!   the Instance bridge. SQL servers initialize with the Gateway's admin password once, then
//!   scrub it from container env; Valkey initializes and reconciles `/data/users.acl` with SHA-256
//!   hashes only.
//! - `database_server.close`: closes an open Valkey server's `default` user after proving no other
//!   `default` client is connected.
//! - `database.create`: creates an attempt-tagged owner and database (PostgreSQL / MySQL) or a
//!   scoped ACL user (Valkey), proving login over TCP.
//! - `database.destroy` ([`destroy`]): removes only what Orbit provably made (PostgreSQL / MySQL)
//!   or removes the Valkey ACL user and reloads `/data/users.acl`.
//! - `database_user.create`: a SQL login with exact grants on one database, or an update of it.
//! - `database_server.destroy`: the server container goes through `orbit_docker`; its data volume
//!   stays (Orbit's `operation-database-server-destroy` workflow).
//! - `database.import` and `database.import_read` ([`import`]), `database.read` and
//!   `database.write` ([`read`]): one sqlx session as the connection's own login.

mod destroy;
mod dump;
pub mod import;
mod mysql;
mod privilege;
pub mod read;
mod register;
mod session;
mod sql;
mod valkey;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use orbit_proto::database_limits;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection as _};
use zeroize::Zeroizing;

use super::{
    Context, process,
    roles::{
        access,
        database::{self, Driver},
    },
};

pub use register::{register, test_clean};
pub use valkey::server_close;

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

/// A server slug as the Gateway admits it: lowercase letters or digits, words joined by single hyphens, at most 63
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

/// The admin password goes into an env file, a TCP login and a SCRAM verifier: 1 to 1024 printable ASCII characters
/// without spaces, as the Gateway's hex password always is.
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
fn scram_params(stored: &str) -> Option<(Vec<u8>, u32)> {
    let (iterations, rest) = stored.strip_prefix("SCRAM-SHA-256$")?.split_once(':')?;
    let (salt, _) = rest.split_once('$')?;
    let iterations = iterations.parse().ok().filter(|i| *i > 0)?;
    Some((B64.decode(salt).ok()?, iterations))
}

/// The verifier to store for `password`. When `stored` is the login's current SCRAM verifier, the new one reuses its
/// salt and iterations, so the two are equal exactly when the password matches. That lets the user create's name check
/// tell a retry of this user (same password) from a foreign login.
fn verifier_for(password: &str, stored: Option<&str>) -> Result<String, String> {
    match stored.and_then(scram_params) {
        Some((salt, iterations)) => Ok(scram_with(password, &salt, iterations)),
        None => Ok(scram(password, &salt()?)),
    }
}

fn salt() -> Result<[u8; 16], String> {
    use std::io::Read;
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf)
}

/// Sets the `postgres` superuser's SCRAM verifier over the container's local peer-auth socket, so
/// a server brought up on an existing data volume adopts the Gateway's admin password without
/// knowing any earlier one.
fn peer_set_password(container: &str, verifier: &str) -> Result<(), String> {
    let statement = Zeroizing::new(format!("ALTER ROLE postgres PASSWORD '{verifier}';\n"));
    // psql may echo the statement in its error, so its output stays out of the error.
    process::run(
        &[
            "docker",
            "exec",
            "-i",
            "-u",
            "postgres",
            container,
            "psql",
            "--no-psqlrc",
            "--dbname=postgres",
            "--no-align",
            "--tuples-only",
            "--quiet",
            "--set=ON_ERROR_STOP=1",
        ],
        statement.as_bytes(),
        &[],
    )
    .map(drop)
    .map_err(|_| "database.server_password_failed: the admin password could not be set".to_owned())
}

// ---- database_server.create ----

/// Params `{driver: "pgsql"|"mysql"|"redis", slug, tag, port, address, password, ...}`: `slug`
/// names the server's container and data volume, `address` is the node's private IPv4 address,
/// `password` is the admin password the Gateway keeps encrypted. Runs the server as Orbit's
/// `database_server.create` does ([`database::run_server`] / [`valkey::server_create`]): published
/// on `address` and, when the node has it, the Instance bridge's address. Answers the addresses
/// and reported server version, never the password.
///
/// A server that runs and answers is recorded active on the node ([`database::update_active`]). A first create that
/// fails is not, so the database role never starts its container, and the bridge ufw rule its create opened goes: its
/// port may belong to another host service. The Gateway rebinds an active server with this action too; when that fails
/// the server stays active on the node, as it does in the Gateway's record, so it stays watched and reachable.
///
/// The create holds its running mark ([`database::begin_create`]) from before it admits the rule until it recorded its
/// outcome, so a `node.converge` that runs meanwhile keeps the rule.
pub fn server_create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let Some(slug) = params["slug"].as_str().filter(|s| valid_slug(s)) else {
        return create_server(ctx, params);
    };
    let path = database::active_servers_file(&ctx.roles);
    let _running = database::begin_create(&path, slug)?;
    let out = create_server(ctx, params);
    let (recorded, close) = record_create(&path, slug, out.is_ok());
    let closed = if close {
        database::revoke_server_ufw(&ctx.roles, slug, "ufw").map(drop)
    } else {
        Ok(())
    };
    // The create's own failure names the cause; a failure to record or close comes second.
    let out = out?;
    recorded?;
    closed?;
    Ok(out)
}

/// Records a `database_server.create` of `slug` in the active servers file `path`: a live server is in; a failed one
/// stays as it was, active when an earlier create made it live (a rebind). Answers the record's result and whether the
/// server's bridge rule should close: a failed create of a server that is not active.
fn record_create(path: &str, slug: &str, live: bool) -> (Result<(), String>, bool) {
    let mut active_before = false;
    let recorded = database::update_active(path, |active| {
        active_before = active.contains(slug);
        if live {
            active.insert(slug.to_owned());
        }
    });
    let close = !live && recorded.is_ok() && !active_before;
    (recorded, close)
}

fn create_server(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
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
    let port: u16 = params["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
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
    let bridge = access::bridge_gateway(s)?;
    if let Some(gateway) = bridge {
        database::admit_server_ufw(s, &gateway.to_string(), slug, driver, port, "ufw")?;
    }
    let mut binds = vec![address];
    binds.extend(bridge.filter(|b| *b != address));
    let server = database::server(s, driver, slug, port);

    let (changed, version) = match driver {
        Driver::Pgsql => {
            let admin_session = session::Admin::new(address, port, password);
            let container = server.container.clone();
            let set_password = || {
                let verifier = Zeroizing::new(scram(password, &salt()?));
                peer_set_password(&container, &verifier)
            };
            let check = || {
                let ok = session::block_on(async {
                    let mut conn = admin_session
                        .pg_connect("postgres", Some(ADMIN_TIMEOUT))
                        .await
                        .map_err(|e| format!("database.server_login_failed: {e}"))?;
                    let one: Result<i32, _> =
                        sqlx::query_scalar("SELECT 1").fetch_one(&mut conn).await;
                    let _ = conn.close().await;
                    let one = one.map_err(|_| {
                        "database.server_login_failed: the admin login query failed".to_owned()
                    })?;
                    Ok::<_, String>(one == 1)
                })??;
                if ok {
                    Ok(())
                } else {
                    Err("database.server_login_failed: the admin login answered otherwise".into())
                }
            };
            let changed = database::run_server(
                &database::Docker,
                &server,
                &binds,
                || {
                    let env = driver
                        .first_start_env(password)
                        .expect("pgsql uses first-start env");
                    database::FirstStart::write(&database::first_start_dir(s), &env)
                },
                set_password,
                check,
            )?;
            let version = session::block_on(async {
                let mut conn = admin_session
                    .pg_connect("postgres", Some(ADMIN_TIMEOUT))
                    .await?;
                let version: Result<String, _> = sqlx::query_scalar("SHOW server_version")
                    .fetch_one(&mut conn)
                    .await;
                let _ = conn.close().await;
                version
                    .map_err(|_| "database.query_failed: reading server_version failed".to_owned())
            })??;
            let version = version.trim().to_owned();
            if !version.starts_with(&format!("{tag}.")) && version != tag {
                return Err(format!(
                    "{} answers PostgreSQL {version}, not {tag}",
                    server.container
                ));
            }
            (changed, version)
        }
        Driver::Mysql => {
            use database::Node as _;
            let admin_session = session::Admin::new(address, port, password);
            let check = || session::block_on(mysql::check_admin_login(&admin_session))?;
            let at = std::net::SocketAddr::from((address, port));
            let reset_changed = std::cell::Cell::new(false);
            let set_password = || {
                let docker = database::Docker;
                let reset = mysql::ensure_admin_password(
                    check,
                    || docker.remove(&server).map(drop),
                    || mysql::reset_root_password(&server, password),
                    || docker.run(&server, &binds, None).map(drop),
                    || docker.ready(Driver::Mysql, at),
                )?;
                reset_changed.set(reset);
                Ok(())
            };
            let changed = database::run_server(
                &database::Docker,
                &server,
                &binds,
                || {
                    let env = driver
                        .first_start_env(password)
                        .expect("mysql uses first-start env");
                    database::FirstStart::write(&database::first_start_dir(s), &env)
                },
                set_password,
                check,
            )?;
            let version = session::block_on(mysql::server_version(&admin_session))??;
            let version = version.trim().to_owned();
            if !version.starts_with(&format!("{tag}.")) && version != tag {
                return Err(format!(
                    "{} answers MySQL {version}, not {tag}",
                    server.container
                ));
            }
            (changed || reset_changed.get(), version)
        }
        Driver::Redis => {
            let default_open = bool_param(params, "default_open")?;
            let users = valkey::parse_users(params)?;
            valkey::server_create(
                &ctx.roles.state,
                &server,
                &binds,
                address,
                tag,
                password,
                default_open,
                &users,
            )?
        }
    };
    Ok(json!({
        "container": server.container, "port": port, "version": version, "changed": changed,
        "addresses": binds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bridge_address": bridge.map(|b| b.to_string()),
    }))
}

// ---- database_server.destroy ----

fn map_server_remove(result: Result<u32, orbit_docker::Failure>) -> Result<bool, String> {
    match result {
        Ok(changes) => Ok(changes > 0),
        Err(failure) if failure.code == "docker.container_id_mismatch" => Err(format!(
            "database.server_container_not_owned: {}",
            failure.detail
        )),
        Err(failure) if failure.code == "docker.readback_mismatch" => Err(format!(
            "database.server_remove_incomplete: {}",
            failure.detail
        )),
        Err(failure) => Err(format!(
            "database.server_remove_failed: {}: {}",
            failure.code, failure.detail
        )),
    }
}

/// Removes the server's container only when its labels name this server (Orbit's ownership read), bound to the ID that
/// read saw, so a container renamed or replaced in between is kept (`database.server_container_not_owned`). `remove`
/// takes the name and the expected ID.
fn destroy_server_containers(
    prefix: &str,
    driver: Driver,
    slug: &str,
    mut remove: impl FnMut(&str, &str) -> Result<bool, String>,
    mut inspect_meta: impl FnMut(&str) -> Result<Option<orbit_docker::ContainerMeta>, String>,
) -> Result<bool, String> {
    let container = format!("{prefix}-db-{slug}");
    let mut removed = match inspect_meta(&container)? {
        None => false,
        Some(meta) if database::server_container_owned(&meta, prefix, driver, slug) => {
            remove(&container, &meta.id)?
        }
        Some(_) => {
            return Err(format!(
                "database.server_container_not_owned: {container} does not carry this server's labels"
            ));
        }
    };
    if driver == Driver::Pgsql {
        let legacy = database::legacy_postgres_container(prefix);
        if let Some(meta) = inspect_meta(&legacy)?
            && database::legacy_postgres_belongs_to(&meta, prefix, slug)
        {
            if !remove(&legacy, &meta.id)? {
                return Err(format!(
                    "database.server_remove_incomplete: legacy container {legacy} still exists"
                ));
            }
            removed = true;
        }
    }
    Ok(removed)
}

/// Params `{driver: "pgsql"|"mysql"|"redis", slug}`. Removes the server container through
/// `orbit_docker` and checks it is gone. For PostgreSQL, also removes a pre-rename
/// `<prefix>-postgres` container owned by this server (never succeeding while it still exists).
/// The server's data volume stays, so a server made again under the slug finds its data.
pub fn server_destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
    let driver = params["driver"]
        .as_str()
        .and_then(Driver::parse)
        .ok_or("params.driver must be pgsql, mysql or redis")?;
    let slug = str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let container = database::container(s, slug);
    let removed = destroy_server_containers(
        &s.prefix,
        driver,
        slug,
        |name, id| {
            map_server_remove(orbit_docker::container_ensure(&json!({
                "name": name,
                "state": "absent",
                "force": true,
                "expected_id": id,
                "timeout_seconds": database_limits::CONTAINER_REMOVE.as_secs(),
            })))
        },
        |name| {
            orbit_docker::container_meta(&json!({
                "name": name,
                "timeout_seconds": database_limits::CONTAINER_COMMAND.as_secs(),
            }))
            .map_err(|failure| {
                format!(
                    "database.server_remove_failed: {}: {}",
                    failure.code, failure.detail
                )
            })
        },
    )?;
    database::revoke_server_ufw(s, slug, "ufw")?;
    database::update_active(&database::active_servers_file(s), |active| {
        active.remove(slug);
    })?;
    Ok(
        json!({"container": container, "removed": removed, "volume": database::volume(s, slug), "backend": "absent"}),
    )
}

// ---- database.create ----

/// A create attempt: 32 lower-case hex digits the Gateway records with the database. The create tags the owner login it
/// makes with it (Orbit's `attempt_tag`).
fn attempt_tag(attempt: &str) -> bool {
    attempt.len() == 32
        && attempt
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether an existing role may be claimed by this `database.create` attempt: only when it holds
/// no privilege beyond its own databases (`privilege`) and either carries this attempt's tag or is an adopted owner recorded by
/// the Gateway (`adopt_owner`, e.g. an Instance's shared owner or a pool repair).
fn owner_allowed(tag: Option<&str>, elevated: bool, attempt: &str, adopt_owner: bool) -> bool {
    !elevated && (adopt_owner || tag == Some(attempt))
}

/// Role DDL for a new database owner, created locked and tagged with the create attempt
/// (Orbit's `sql_create.rs::pg_create_role_sql`).
fn pg_create_role_sql(owner: &str, attempt: &str) -> String {
    format!(
        "CREATE ROLE \"{owner}\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS; \
         COMMENT ON ROLE \"{owner}\" IS '{attempt}'"
    )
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

fn create_conflict(database: &str, user: &str) -> String {
    format!(
        "database.name_conflict: the server already holds a login or database named {database} or {user} that Orbit did not make"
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

async fn create_async(
    admin: &session::Admin,
    databases: &[&str],
    user: &str,
    password: &str,
    locale: Option<&str>,
    attempt: &str,
    adopt_owner: bool,
) -> Result<(), String> {
    let database = databases[0];
    let verifier = Zeroizing::new(scram(password, &salt()?));

    // Phase 1: create/verify the attempt-tagged (or adopted) owner and check all database conflicts in one locked transaction.
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let owner_tx = async {
        sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to lock role catalog".to_owned())?;
        let existing: Option<(Option<String>, bool)> = sqlx::query_as(concat!(
            "SELECT shobj_description(r.oid, 'pg_authid'), r.rolreplication OR ",
            privilege::pg_elevated!(),
            " FROM pg_catalog.pg_authid r WHERE r.rolname = $1::name"
        ))
        .bind(user)
        .fetch_optional(&mut conn)
        .await
        .map_err(|_| "database.query_failed: failed to read role catalog".to_owned())?;
        match existing {
            None => pg_exec(&mut conn, pg_create_role_sql(user, attempt)).await?,
            Some((tag, elevated))
                if owner_allowed(tag.as_deref(), elevated, attempt, adopt_owner) => {}
            Some(_) => return Err(create_conflict(database, user)),
        }
        for db in databases {
            if pg_database_owner_matches(&mut conn, db, user).await? == Some(false) {
                return Err(create_conflict(db, user));
            }
        }
        pg_install_verifier(&mut conn, user, &verifier).await?;
        let installed: bool = sqlx::query_scalar(
            "SELECT coalesce(rolpassword = $2::text, false) FROM pg_catalog.pg_authid WHERE rolname = $1::name",
        )
        .bind(user)
        .bind(verifier.as_str())
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "database.query_failed: failed to verify owner credential".to_owned())?;
        if !installed {
            return Err("database.query_failed: the owner credential did not install".into());
        }
        pg_exec(&mut conn, format!("ALTER ROLE \"{user}\" LOGIN")).await?;
        sqlx::raw_sql("COMMIT")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to commit owner creation".to_owned())?;
        Ok::<_, String>(())
    }
    .await;
    if let Err(err) = owner_tx {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        let _ = conn.close().await;
        return Err(err);
    }

    // Phase 2: create every planned database (primary + optional test pool) if absent and revoke PUBLIC.
    let db_phase = async {
        for db in databases {
            match pg_database_owner_matches(&mut conn, db, user).await? {
                Some(false) => return Err(create_conflict(db, user)),
                Some(true) => {}
                None => {
                    let created =
                        sqlx::raw_sql(AssertSqlSafe(pg_create_database_sql(db, user, locale)))
                            .execute(&mut conn)
                            .await;
                    if let Err(err) = created {
                        if session::duplicate_database_error(&err) {
                            match pg_database_owner_matches(&mut conn, db, user).await? {
                                Some(true) => {}
                                _ => return Err(create_conflict(db, user)),
                            }
                        } else {
                            return Err(
                                "database.query_failed: failed to create database".to_owned()
                            );
                        }
                    }
                }
            }
            pg_exec(&mut conn, pg_restrict_database_sql(db)).await?;
        }
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    db_phase?;

    // Phase 3: restrict the public schema inside every planned database and read back the grants.
    for db in databases {
        let mut inside = admin.pg_connect(db, Some(ADMIN_TIMEOUT)).await?;
        let restrict = async {
            pg_exec(&mut inside, pg_restrict_schema_sql(user)).await?;
            let restricted: bool = sqlx::query_scalar(
                "SELECT NOT has_database_privilege('public', current_database(), 'CONNECT') \
                    AND NOT has_database_privilege('public', current_database(), 'TEMPORARY') \
                    AND NOT has_schema_privilege('public', 'public', 'CREATE') \
                    AND has_schema_privilege($1::name, 'public', 'CREATE') \
                    AND has_schema_privilege($1::name, 'public', 'USAGE')",
            )
            .bind(user)
            .fetch_one(&mut inside)
            .await
            .map_err(|_| {
                "database.query_failed: failed to verify schema restrictions".to_owned()
            })?;
            if !restricted {
                return Err(
                    "database.query_failed: database and public schema restrictions did not apply"
                        .into(),
                );
            }
            Ok::<_, String>(())
        }
        .await;
        let _ = inside.close().await;
        restrict?;
    }

    // Phase 4: prove the owner can log in over TCP with its password.
    let owner_options = session::pg_options(
        admin.address,
        admin.port,
        user,
        password,
        database,
        Some(ADMIN_TIMEOUT),
    );
    let mut owner_conn = session::pg_connect(&owner_options).await?;
    let who: Result<(String, String), _> =
        sqlx::query_as("SELECT current_user::text, current_database()::text")
            .fetch_one(&mut owner_conn)
            .await;
    let _ = owner_conn.close().await;
    let (found_user, found_db) =
        who.map_err(|_| "database.owner_login_failed: owner identity query failed".to_owned())?;
    if found_user != user || found_db != database {
        return Err(format!("the login check answered {:?}", found_user));
    }
    Ok(())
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

pub fn create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return valkey::user_create(ctx, params);
    }
    let db_max = driver.database_name_max();
    let user_max = driver.login_name_max();
    let database = name_param_max(params, "database", db_max)?;
    let databases = create_databases_param(params, database, db_max)?;
    let user = name_param_max(params, "username", user_max)?;
    let password = str_param(params, "password")?;
    session::check_password(driver, password)?;
    let attempt = str_param(params, "attempt")?;
    if !attempt_tag(attempt) {
        return Err("params.attempt must be 32 lower-case hex digits".into());
    }
    let adopt_owner = bool_param(params, "adopt_owner")?;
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
            let admin = session::Admin::from_params(ctx, params)?;
            session::block_on(create_async(
                &admin,
                &databases,
                user,
                password,
                locale,
                attempt,
                adopt_owner,
            ))??;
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
            let admin = session::Admin::from_params(ctx, params)?;
            session::block_on(mysql::create_async(
                &admin,
                database,
                &databases,
                user,
                password,
                attempt,
                adopt_owner,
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
    pub known: bool,
    pub attempt: &'a str,
    pub recorded_read_only: Option<bool>,
}

impl UserSpec<'_> {
    /// A replication login only reads (Orbit's `sql_user`).
    fn effective_read_only(&self) -> bool {
        self.read_only || self.replication
    }
}

/// Whether an existing role may be updated by `database_user.create`: elevated roles are never
/// Orbit users, and an unknown user may proceed only when its stored verifier matches `verifier`
/// (a retry of a user create before the Gateway recorded it).
/// The stored password and whether Orbit's privilege rule finds the role elevated, read under the catalog lock.
const PG_USER_EXISTING_SQL: &str = concat!(
    "SELECT r.rolpassword, ",
    privilege::pg_elevated!(),
    " FROM pg_catalog.pg_authid r WHERE r.rolname = $1::name"
);

fn user_allowed(existing: Option<(Option<&str>, bool)>, known: bool, verifier: &str) -> bool {
    match existing {
        None => true,
        Some((_, true)) => false,
        Some((stored, false)) => known || stored == Some(verifier),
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
    let ensure = async {
        if spec.replication {
            // A replication login needs wal_level=logical; Orbit never changes server configuration.
            let wal: String = sqlx::query_scalar("SHOW wal_level")
                .fetch_one(&mut conn)
                .await
                .map_err(|_| "database.query_failed: failed to read wal_level".to_owned())?;
            logical_wal(wal.trim())?;
        }
        sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to lock role catalog".to_owned())?;
        // Orbit's one privilege rule, before anything changes: an elevated attribute or any role membership.
        let existing: Option<(Option<String>, bool)> = sqlx::query_as(PG_USER_EXISTING_SQL)
            .bind(spec.user)
            .fetch_optional(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to read role catalog".to_owned())?;
        let stored_pw = existing
            .as_ref()
            .and_then(|(pw, _)| pw.as_deref())
            .map(|pw| Zeroizing::new(pw.to_owned()));
        let verifier = Zeroizing::new(verifier_for(
            password,
            stored_pw.as_ref().map(|s| s.as_str()),
        )?);
        let allowed = user_allowed(
            existing
                .as_ref()
                .map(|(_, elevated)| (stored_pw.as_ref().map(|s| s.as_str()), *elevated)),
            spec.known,
            &verifier,
        );
        if !allowed {
            return Err(format!(
                "database.name_conflict: the server already holds a login named {}",
                spec.user
            ));
        }
        if existing.is_none() {
            pg_exec(&mut conn, pg_user_create_role_sql(spec.user)).await?;
        }
        pg_install_verifier(&mut conn, spec.user, &verifier).await?;
        pg_exec(&mut conn, pg_user_alter_sql(spec.user, spec.replication)).await?;
        pg_exec(&mut conn, pg_user_grants_sql(spec)).await?;
        sqlx::raw_sql("COMMIT")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to commit user creation".to_owned())?;
        Ok::<_, String>(())
    }
    .await;
    if let Err(err) = ensure {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        let _ = conn.close().await;
        return Err(err);
    }
    let _ = conn.close().await;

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

pub fn user_create(ctx: &Context, params: &Value) -> Result<Value, String> {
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
    let known = bool_param(params, "known_user")?;
    let recorded_read_only = match &params["recorded_read_only"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => return Err("params.recorded_read_only must be a boolean".into()),
    };
    let attempt = match &params["attempt"] {
        Value::String(s) if attempt_tag(s) => s.as_str(),
        Value::Null if driver == Driver::Pgsql => "",
        _ => return Err("params.attempt must be 32 lower-case hex digits".into()),
    };
    if driver == Driver::Mysql && known && recorded_read_only.is_none() {
        return Err("params.recorded_read_only is required when known_user is true".into());
    }
    let spec = UserSpec {
        database: name_param_max(params, "database", db_max)?,
        owner: name_param_max(params, "owner", user_max)?,
        user: name_param_max(params, "username", user_max)?,
        read_only: bool_param(params, "read_only")?,
        replication,
        known,
        attempt,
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
    let admin = session::Admin::from_params(ctx, params)?;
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
pub(super) mod pg_test {
    use std::net::Ipv4Addr;

    use super::*;

    /// Connection details for a throwaway PostgreSQL 18 container named `<ORBIT_TEST_PG_PREFIX>-postgres`.
    pub struct Target {
        pub ctx: Context,
        pub address: Ipv4Addr,
        pub root_password: String,
    }

    impl Target {
        pub fn from_env() -> Self {
            let prefix = std::env::var("ORBIT_TEST_PG_PREFIX")
                .expect("ORBIT_TEST_PG_PREFIX names the throwaway PostgreSQL container's prefix");
            let mut ctx = crate::executor::tests::ctx();
            ctx.roles.prefix = prefix;
            if let Ok(port) = std::env::var("ORBIT_TEST_PG_PORT") {
                ctx.roles.postgres_port = port.parse().expect("ORBIT_TEST_PG_PORT");
            }
            let slug = std::env::var("ORBIT_TEST_PG_SLUG").unwrap_or_else(|_| "main".to_owned());
            let address: Ipv4Addr = match std::env::var("ORBIT_TEST_PG_ADDRESS") {
                Ok(addr) => addr.parse().expect("ORBIT_TEST_PG_ADDRESS"),
                Err(_) => {
                    let container = database::container(&ctx.roles, &slug);
                    let out = process::run(
                        &[
                            "docker",
                            "inspect",
                            "--format",
                            "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
                            &container,
                        ],
                        b"",
                        &[],
                    )
                    .unwrap_or_else(|e| panic!("inspect {container}: {e}"));
                    out.split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| panic!("no IPv4 address for {container}: {out:?}"))
                }
            };
            let root_password =
                std::env::var("ORBIT_TEST_PG_PASSWORD").unwrap_or_else(|_| "x".to_owned());
            Self {
                ctx,
                address,
                root_password,
            }
        }

        pub fn admin(&self) -> session::Admin {
            session::Admin::new(
                self.address,
                self.ctx.roles.postgres_port,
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

        pub fn admin_scalar_text(&self, db: &str, query: &str) -> String {
            let options = self.admin().pg_options(db, Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&options)
                    .await
                    .unwrap_or_else(|e| panic!("admin connect to {db}: {e}"));
                let res: Result<String, _> = sqlx::query_scalar(AssertSqlSafe(query.to_owned()))
                    .fetch_one(&mut conn)
                    .await;
                let _ = conn.close().await;
                res.unwrap_or_else(|e| panic!("{query}: {e}"))
            })
            .unwrap()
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
                self.ctx.roles.postgres_port,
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
                self.ctx.roles.postgres_port,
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

    /// A failed rebind keeps an active server watched and its bridge rule open; a failed first create is not recorded
    /// and its rule closes.
    #[test]
    fn a_failed_create_keeps_an_active_server_and_closes_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("database-servers.json");
        let path = path.to_str().unwrap();

        let (recorded, close) = record_create(path, "main", true);
        recorded.unwrap();
        assert!(!close);

        // The Gateway rebinds `main`, and the create fails.
        let (recorded, close) = record_create(path, "main", false);
        recorded.unwrap();
        assert!(!close, "an active server keeps its rule");
        assert_eq!(
            database::read_active(path).unwrap(),
            Some(["main".to_owned()].into())
        );

        // A new server's create fails: its port may belong to another host service.
        let (recorded, close) = record_create(path, "broken", false);
        recorded.unwrap();
        assert!(close, "a failed new server's rule closes");
        assert_eq!(
            database::read_active(path).unwrap(),
            Some(["main".to_owned()].into())
        );
    }

    #[test]
    fn user_create_reads_the_shared_privilege_rule() {
        assert!(PG_USER_EXISTING_SQL.contains(privilege::PG_ELEVATED));
        assert!(PG_USER_EXISTING_SQL.contains("pg_auth_members"));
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
    fn create_sql_makes_a_tagged_owner_and_refuses_any_other_holder() {
        let role_sql = pg_create_role_sql("shop", ATTEMPT);
        assert_eq!(
            role_sql,
            "CREATE ROLE \"shop\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS; \
             COMMENT ON ROLE \"shop\" IS '0123456789abcdef0123456789abcdef'"
        );
        // An existing login is accepted only when this attempt tagged it (or adopt_owner is set) and it has no elevated flag.
        assert!(owner_allowed(Some(ATTEMPT), false, ATTEMPT, false));
        assert!(!owner_allowed(None, false, ATTEMPT, false));
        assert!(!owner_allowed(
            Some("ffffffffffffffffffffffffffffffff"),
            false,
            ATTEMPT,
            false,
        ));
        assert!(!owner_allowed(Some(ATTEMPT), true, ATTEMPT, false));
        assert!(owner_allowed(None, false, ATTEMPT, true));
        assert!(!owner_allowed(None, true, ATTEMPT, true));

        let install = pg_install_verifier_sql("shop");
        assert!(install.contains("current_setting('creation.verifier')"));
        assert!(!install.contains("SCRAM-SHA-256$"));

        let db_sql = pg_create_database_sql("shop", "shop", Some("C.UTF-8"));
        assert_eq!(
            db_sql,
            "CREATE DATABASE \"shop\" OWNER \"shop\" TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8'"
        );
        assert!(!pg_create_database_sql("shop", "shop", None).contains("TEMPLATE"));
        assert_eq!(
            pg_restrict_database_sql("shop"),
            "REVOKE ALL ON DATABASE \"shop\" FROM PUBLIC"
        );
        assert_eq!(
            pg_restrict_schema_sql("shop"),
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC; GRANT ALL ON SCHEMA public TO \"shop\""
        );
    }

    #[test]
    fn create_needs_a_create_attempt() {
        assert!(attempt_tag(ATTEMPT));
        for bad in [
            "",
            "0123456789ABCDEF0123456789ABCDEF",
            "x'; DROP ROLE x; --",
            &"a".repeat(33),
        ] {
            assert!(!attempt_tag(bad), "{bad:?}");
        }
        let ctx = crate::executor::tests::ctx();
        let params =
            json!({"database": "shop", "username": "shop", "password": "p", "attempt": "nope"});
        assert_eq!(
            create(&ctx, &params),
            Err("params.attempt must be 32 lower-case hex digits".into())
        );
    }

    #[test]
    fn user_sql_grants_exactly() {
        let spec = UserSpec {
            database: "shop",
            owner: "shop",
            user: "reader",
            read_only: true,
            replication: false,
            known: false,
            attempt: "",
            recorded_read_only: None,
        };
        assert!(user_allowed(None, false, "V"));
        assert!(user_allowed(Some((Some("V"), false)), false, "V"));
        assert!(!user_allowed(Some((Some("other"), false)), false, "V"));
        assert!(!user_allowed(Some((None, false)), false, "V"));
        assert!(!user_allowed(Some((Some("V"), true)), true, "V"));
        assert!(user_allowed(Some((Some("other"), false)), true, "V"));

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
            known: true,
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
            known: false,
            attempt: "",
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

    #[test]
    fn a_stored_verifier_matches_only_its_own_password() {
        let salt = B64.decode("c2FsdHNhbHRzYWx0c2FsdA==").unwrap();
        let stored = scram_with(" secret ", &salt, 10000);
        assert!(stored.starts_with("SCRAM-SHA-256$10000:c2FsdHNhbHRzYWx0c2FsdA==$"));
        assert_eq!(scram_params(&stored), Some((salt, 10000)));
        assert_eq!(verifier_for(" secret ", Some(&stored)).unwrap(), stored);
        assert_ne!(verifier_for("secret", Some(&stored)).unwrap(), stored);
        // No stored SCRAM verifier: a fresh salt each time.
        for stored in [None, Some("md5abc"), Some("SCRAM-SHA-256$x:y$z")] {
            let v = verifier_for("pw", stored).unwrap();
            assert!(v.starts_with("SCRAM-SHA-256$4096:"));
            assert_ne!(v, verifier_for("pw", stored).unwrap());
        }
    }

    /// Runs the user actions against a real PostgreSQL server: a container named `<prefix>-postgres` started with
    /// `wal_level=logical` and reachable over its private IPv4 address. `ORBIT_TEST_PG_PREFIX` names the prefix:
    ///
    /// ```sh
    /// docker run -d --name omegatest-postgres -e POSTGRES_PASSWORD=x \
    ///   -e POSTGRES_INITDB_ARGS='--auth-local=peer --auth-host=scram-sha-256' postgres:18 -c wal_level=logical
    /// ORBIT_TEST_PG_PREFIX=omegatest cargo test -p orbit-agent users_on_a_real_server -- --ignored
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
            &t.ctx,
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
                t.ctx.roles.postgres_port,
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
            user_create(&t.ctx, &params)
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

        // A create that stopped after the login was made (the Gateway recorded no user) succeeds on retry.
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
        let ctx = crate::executor::tests::ctx();
        assert_eq!(
            server_destroy(&ctx, &json!({"driver": "oracle"})),
            Err("params.driver must be pgsql, mysql or redis".into())
        );
    }

    #[test]
    fn server_destroy_maps_orbit_docker_results() {
        assert_eq!(map_server_remove(Ok(1)), Ok(true));
        assert_eq!(map_server_remove(Ok(0)), Ok(false));
        let incomplete = map_server_remove(Err(orbit_docker::Failure {
            code: "docker.readback_mismatch",
            detail: "orbit-postgres is still there".into(),
        }))
        .unwrap_err();
        assert!(
            incomplete.starts_with("database.server_remove_incomplete: "),
            "{incomplete}"
        );
        let failed = map_server_remove(Err(orbit_docker::Failure {
            code: "docker.api_failed",
            detail: "boom".into(),
        }))
        .unwrap_err();
        assert!(
            failed.starts_with("database.server_remove_failed: "),
            "{failed}"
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
        let ctx = crate::executor::tests::ctx();
        for params in [
            json!({"driver": "pgsql"}),
            json!({"driver": "pgsql", "slug": "../x"}),
        ] {
            assert!(server_destroy(&ctx, &params).is_err(), "{params}");
            let mut create = params.clone();
            create["tag"] = json!(Driver::Pgsql.pinned_tag());
            assert!(
                server_create(&ctx, &create).unwrap_err().contains("slug"),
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
    #[ignore = "needs root, Docker and a throwaway node"]
    fn real_server_is_made_again_on_its_data_and_a_retry_scrubs_the_password() {
        use database::Node as _;
        let env = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("{key}"));
        let address = env("ORBIT_PROOF_ADDRESS");
        let ip: std::net::Ipv4Addr = address.parse().unwrap();
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.prefix = env("ORBIT_PROOF_PREFIX");
        ctx.roles.postgres_port = env("ORBIT_PROOF_PORT").parse().unwrap();
        let container = database::container(&ctx.roles, "proof");
        let create = |password: &str| {
            server_create(
                &ctx,
                &json!({"driver": "pgsql", "slug": "proof", "tag": Driver::Pgsql.pinned_tag(),
                    "port": ctx.roles.postgres_port, "address": address, "password": password}),
            )
        };
        let destroy = || server_destroy(&ctx, &json!({"driver": "pgsql", "slug": "proof"}));
        let carries_password = || {
            orbit_docker::container_env_names(&json!({"name": container, "timeout_seconds": 30}))
                .unwrap()
                .unwrap_or_default()
                .iter()
                .any(|name| name == "POSTGRES_PASSWORD")
        };
        let admin_exec = |pw: &str, sql: &str| {
            let options = session::Admin::new(ip, ctx.roles.postgres_port, pw)
                .pg_options("postgres", Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&options).await.unwrap();
                let res = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                    .execute(&mut conn)
                    .await;
                let _ = conn.close().await;
                res.unwrap();
            })
            .unwrap();
        };
        let admin_scalar = |pw: &str, query: &str| -> String {
            let options = session::Admin::new(ip, ctx.roles.postgres_port, pw)
                .pg_options("postgres", Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&options).await.unwrap();
                let res: Result<String, _> = sqlx::query_scalar(AssertSqlSafe(query.to_owned()))
                    .fetch_one(&mut conn)
                    .await;
                let _ = conn.close().await;
                res.unwrap()
            })
            .unwrap()
        };

        // A new server on an empty volume.
        let first = create("first-proof-password").unwrap();
        eprintln!("new server: {first}");
        assert!(!carries_password());
        admin_exec(
            "first-proof-password",
            "CREATE TABLE kept (x int); INSERT INTO kept VALUES (7);",
        );

        // Destroyed and made again under its slug with a new password: the data stays, the new password logs in.
        eprintln!("destroy: {}", destroy().unwrap());
        let again = create("second-proof-password").unwrap();
        eprintln!("made again on its data: {again}");
        assert_eq!(
            admin_scalar("second-proof-password", "SELECT x::text FROM kept"),
            "7"
        );
        assert!(!carries_password());

        // A create that stopped right after it made the first-start container, then its retry.
        destroy().unwrap();
        let server = database::server(&ctx.roles, Driver::Pgsql, "proof", ctx.roles.postgres_port);
        let env = Driver::Pgsql
            .first_start_env("third-proof-password")
            .unwrap();
        let file =
            database::FirstStart::write(&database::first_start_dir(&ctx.roles), &env).unwrap();
        database::Docker
            .run(&server, &[ip], Some(file.path()))
            .unwrap();
        drop(file);
        assert!(carries_password());
        eprintln!("interrupted create left the password in the container env");
        let retried = create("third-proof-password").unwrap();
        eprintln!("retry: {retried}");
        assert!(!carries_password());
        assert_eq!(
            admin_scalar("third-proof-password", "SELECT x::text FROM kept"),
            "7"
        );

        destroy().unwrap();
        assert!(database::remove_all(&ctx.roles.prefix, true).unwrap());
        eprintln!("removed the container and purged the volume");
    }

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
        let role_sql = pg_create_role_sql(
            opened["username"].as_str().unwrap(),
            opened["attempt"].as_str().unwrap(),
        );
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

        let ctx = crate::executor::tests::ctx();
        for bad in [
            "",
            "line1\nSELECT 1;",
            "bad\0pw",
            "tab\there",
            "p\u{e4}ssword",
            &"x".repeat(1025),
        ] {
            let err = create(
                &ctx,
                &json!({"database": "shop_dev", "username": "shop_dev", "password": bad, "attempt": ATTEMPT}),
            )
            .unwrap_err();
            assert_eq!(err, session::PASSWORD_ERROR);
            assert!(!err.contains("SELECT 1;"));
            let err = user_create(
                &ctx,
                &json!({"database": "shop_dev", "owner": "shop_dev", "username": "reader", "password": bad}),
            )
            .unwrap_err();
            assert_eq!(err, session::PASSWORD_ERROR);
        }

        // Admin credentials and server address are required and validated without echoing secrets.
        for bad_root in ["", "bad\nSELECT 1;", "caf\u{e9}"] {
            let err = create(
                &ctx,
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
            assert_eq!(err, session::ROOT_PASSWORD_ERROR);
            assert!(!err.contains("SELECT 1;"));
        }
        assert!(
            create(
                &ctx,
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
            .contains("private IPv4")
        );
        assert_eq!(
            destroy(
                &ctx,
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

    /// Real end-to-end proof against Orbit's pinned MySQL 8.4 image in a throwaway container on
    /// Beast (deleted along with its volume on exit):
    /// `ORBIT_PROOF_ADDRESS=192.168.6.20 dev/cargo.sh test -p orbit-agent real_mysql_8_4_end_to_end -- --ignored --nocapture`
    #[test]
    #[ignore = "runs a throwaway MySQL 8.4 container on Docker"]
    fn real_mysql_8_4_end_to_end() {
        use std::net::{Ipv4Addr, SocketAddr};

        let address: Ipv4Addr = std::env::var("ORBIT_PROOF_ADDRESS")
            .unwrap_or_else(|_| "192.168.6.20".into())
            .parse()
            .expect("ORBIT_PROOF_ADDRESS");
        let port: u16 = std::env::var("ORBIT_PROOF_MYSQL_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(23399);
        let id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let prefix = format!("omegaproof-my-{id}");
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.prefix = prefix.clone();
        let slug = "proof-my";
        let server = database::server(&ctx.roles, Driver::Mysql, slug, port);
        let root_pw = "mysql-proof-root-0123456789abcdef";

        struct Cleanup {
            container: String,
            volume: String,
            env_dir: std::path::PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = orbit_docker::container_ensure(&json!({
                    "name": self.container, "state": "absent", "force": true, "timeout_seconds": 60,
                }));
                let _ = process::run(&["docker", "volume", "rm", "-f", &self.volume], b"", &[]);
                let _ = std::fs::remove_dir_all(&self.env_dir);
            }
        }
        let env_dir = std::path::PathBuf::from(format!("/dev/shm/{prefix}"));
        let _cleanup = Cleanup {
            container: server.container.clone(),
            volume: server.volume.clone(),
            env_dir: env_dir.clone(),
        };

        // 1. First start with tmpfs env file, verify login, replace without env, verify scrubbed & version 8.4.*.
        let at = SocketAddr::from((address, port));
        let first_env = Driver::Mysql.first_start_env(root_pw).unwrap();
        let env_file = database::FirstStart::write(env_dir.to_str().unwrap(), &first_env).unwrap();
        let order1 = database::container_order(&server, &[address], Some(env_file.path()));
        orbit_docker::container_ensure(&order1).expect("first start mysql");
        drop(env_file);
        database::ready(Driver::Mysql, at).expect("mysql ready on first start");
        let envs_before = orbit_docker::container_env_names(&json!({
            "name": server.container, "timeout_seconds": 30
        }))
        .unwrap()
        .unwrap();
        assert!(envs_before.iter().any(|k| k == "MYSQL_ROOT_PASSWORD"));
        let admin = session::Admin::new(address, port, root_pw);
        session::block_on(mysql::check_admin_login(&admin))
            .unwrap()
            .expect("first-start admin login");

        // Replace container without MYSQL_ROOT_PASSWORD.
        orbit_docker::container_ensure(&json!({
            "name": server.container, "state": "absent", "force": true, "timeout_seconds": 60,
        }))
        .unwrap();
        let order2 = database::container_order(&server, &[address], None);
        orbit_docker::container_ensure(&order2).expect("scrubbed start mysql");
        database::ready(Driver::Mysql, at).expect("mysql ready after scrub");
        let envs_after = orbit_docker::container_env_names(&json!({
            "name": server.container, "timeout_seconds": 30
        }))
        .unwrap()
        .unwrap();
        assert!(
            !envs_after.iter().any(|k| k == "MYSQL_ROOT_PASSWORD"),
            "MYSQL_ROOT_PASSWORD must not remain in container env: {envs_after:?}"
        );
        session::block_on(mysql::check_admin_login(&admin))
            .unwrap()
            .expect("scrubbed admin login");
        let version = session::block_on(mysql::server_version(&admin))
            .unwrap()
            .expect("mysql version");
        assert!(version.starts_with("8.4."), "unexpected version: {version}");
        eprintln!(
            "[mysql] server ready: container={} version={version} env_scrubbed=true",
            server.container
        );

        // 2. database.create (with retry idempotency and conflict check).
        let owner_pw = "owner-proof-pw-1234";
        let created = create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "attempt": ATTEMPT,
            }),
        )
        .expect("mysql database.create");
        assert_eq!(created["login_checked"], true);
        // Same attempt retry succeeds.
        create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "attempt": ATTEMPT,
            }),
        )
        .expect("mysql database.create retry");
        // The owner Orbit made passes database.import's owner check from its own session.
        assert!(
            session::block_on(import::owner_proven(
                Driver::Mysql,
                address,
                port,
                "shop_app",
                owner_pw,
                "shop_app"
            ))
            .unwrap(),
            "a plain owner passes database.import's owner check"
        );
        // Different attempt is refused with database.name_conflict.
        let conflict = create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "attempt": "ffffffffffffffffffffffffffffffff",
            }),
        )
        .unwrap_err();
        assert!(
            conflict.starts_with("database.name_conflict:"),
            "{conflict}"
        );
        eprintln!("[mysql] database.create ok + conflict guard verified");

        // 3. database.write and database.read (tables, schema, query, write_required refusal).
        let w1 = read::write(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "sql": "CREATE TABLE items (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(64) NOT NULL)",
            }),
        )
        .expect("create table");
        assert_eq!(w1["truncated"], false);
        let w2 = read::write(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "sql": "INSERT INTO items (name) VALUES ('alpha'), ('beta')",
            }),
        )
        .expect("insert rows");
        assert_eq!(w2["row_count"], 2);
        let tables = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "tables",
            }),
        )
        .expect("tables");
        assert_eq!(tables["tables"], json!(["items"]));
        let schema = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "schema",
            }),
        )
        .expect("schema");
        assert_eq!(schema["tables"][0]["name"], "items");
        let queried = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "query",
                "sql": "SELECT id, name FROM items ORDER BY id",
            }),
        )
        .expect("select query");
        assert_eq!(queried["row_count"], 2);
        assert_eq!(queried["rows"][0]["name"], "alpha");
        let read_write_refused = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "query",
                "sql": "DELETE FROM items",
            }),
        )
        .unwrap_err();
        assert!(
            read_write_refused.starts_with("database.write_required:"),
            "{read_write_refused}"
        );
        // 3b. Valid quoted semicolons/dashes succeed; stacked statements are refused on both write and read.
        let w_quoted = read::write(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "sql": "INSERT INTO items (name) VALUES ('a--b;c')",
            }),
        )
        .expect("quoted semicolons and dashes must be allowed");
        assert_eq!(w_quoted["row_count"], 1);
        for stacked in [
            "INSERT INTO items (name) VALUES ('x') /*! ; DROP TABLE items */",
            r"INSERT INTO items (name) VALUES ('x\''); DROP TABLE items",
            "INSERT INTO items (name) VALUES ('x'); DROP TABLE items",
        ] {
            let err = read::write(
                &ctx,
                &json!({
                    "driver": "mysql",
                    "address": address.to_string(),
                    "port": port,
                    "database": "shop_app",
                    "username": "shop_app",
                    "password": owner_pw,
                    "sql": stacked,
                }),
            )
            .unwrap_err();
            assert!(
                err.starts_with("database.sql_multiple_statements:"),
                "{stacked} -> {err}"
            );
        }
        let read_stacked = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "query",
                "sql": "SELECT 1; SELECT 2",
            }),
        )
        .unwrap_err();
        assert!(
            read_stacked.starts_with("database.sql_multiple_statements:"),
            "{read_stacked}"
        );
        // SHOW TABLES exercises MySQL 1295 ER_UNSUPPORTED_PS safe fallback in read::read.
        let show_tables = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "query",
                "sql": "SHOW TABLES",
            }),
        )
        .expect("SHOW TABLES read");
        assert_eq!(show_tables["row_count"], 1);
        eprintln!("[mysql] read/write/tables/schema + stacked-statement refusal ok");

        // 4. database_user.create (read_only + read_write + replication refused + foreign conflict).
        let ro_attempt = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let ro = user_create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "owner": "shop_app",
                "username": "reader",
                "password": "reader-pw-1",
                "read_only": true,
                "attempt": ro_attempt,
            }),
        )
        .expect("mysql read_only user");
        assert_eq!(ro["login_checked"], true);
        assert_eq!(ro["read_only"], true);
        let rw_attempt = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let rw = user_create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "owner": "shop_app",
                "username": "writer",
                "password": "writer-pw-1",
                "read_only": false,
                "attempt": rw_attempt,
            }),
        )
        .expect("mysql read_write user");
        assert_eq!(rw["login_checked"], true);
        // Reader reads, cannot write.
        let ro_read = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "reader",
                "password": "reader-pw-1",
                "mode": "query",
                "sql": "SELECT COUNT(*) AS n FROM items",
            }),
        )
        .expect("reader select");
        assert_eq!(ro_read["rows"][0]["n"], "3");
        assert!(
            read::write(
                &ctx,
                &json!({
                    "driver": "mysql",
                    "address": address.to_string(),
                    "port": port,
                    "database": "shop_app",
                    "username": "reader",
                    "password": "reader-pw-1",
                    "sql": "INSERT INTO items (name) VALUES ('nope')",
                }),
            )
            .is_err()
        );
        // Replication user refused on MySQL.
        let repl_err = user_create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "owner": "shop_app",
                "username": "repl",
                "password": "repl-pw",
                "replication": true,
                "attempt": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            }),
        )
        .unwrap_err();
        assert!(
            repl_err.starts_with("database.driver_unsupported:"),
            "{repl_err}"
        );

        // 4b. MySQL user retry after locked failure (ATTRIBUTE '{"attempt":...}' adoption).
        let wedged_attempt = "cccccccccccccccccccccccccccccccc";
        session::block_on(async {
            let mut conn = admin.my_connect("").await?;
            sqlx::raw_sql(
                "CREATE USER 'wedged'@'%' IDENTIFIED BY 'wedged-old' \
                 ACCOUNT LOCK ATTRIBUTE '{\"attempt\":\"cccccccccccccccccccccccccccccccc\"}'",
            )
            .execute(&mut conn)
            .await
            .map_err(|e| format!("create wedged user: {e}"))?;
            let _ = conn.close().await;
            Ok::<_, String>(())
        })
        .unwrap()
        .expect("seed wedged locked user");
        // Different attempt must be refused.
        let wrong_attempt = user_create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "owner": "shop_app",
                "username": "wedged",
                "password": "wedged-pw-2",
                "read_only": true,
                "attempt": "dddddddddddddddddddddddddddddddd",
            }),
        )
        .unwrap_err();
        assert!(
            wrong_attempt.starts_with("database.name_conflict:"),
            "{wrong_attempt}"
        );
        // Matching attempt unlocks and completes cleanly.
        let wedged_ok = user_create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop_app",
                "owner": "shop_app",
                "username": "wedged",
                "password": "wedged-pw-2",
                "read_only": true,
                "attempt": wedged_attempt,
            }),
        )
        .expect("retry wedged locked user with same attempt");
        assert_eq!(wedged_ok["login_checked"], true);
        let wedged_read = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "wedged",
                "password": "wedged-pw-2",
                "mode": "query",
                "sql": "SELECT COUNT(*) AS n FROM items",
            }),
        )
        .expect("wedged user reads after retry unlock");
        assert_eq!(wedged_read["rows"][0]["n"], "3");
        eprintln!("[mysql] database_user.create (ro/rw/replication-refusal + locked retry) ok");

        // 4c. Same-slug MySQL server re-create with a new admin password on the kept data volume.
        let srv_del_mid = server_destroy(&ctx, &json!({"driver": "mysql", "slug": slug}))
            .expect("mysql mid-test server_destroy");
        assert_eq!(srv_del_mid["removed"], true);
        let root_pw_2 = "mysql-proof-root-new-9876543210fedcba";
        let admin2 = session::Admin::new(address, port, root_pw_2);
        let binds = [address];
        let docker = database::Docker;
        use database::Node as _;
        docker
            .run(&server, &binds, None)
            .expect("recreate mysql on kept volume");
        database::ready(Driver::Mysql, at).expect("mysql ready on kept volume");
        let reset = mysql::ensure_admin_password(
            || session::block_on(mysql::check_admin_login(&admin2))?,
            || docker.remove(&server).map(drop),
            || mysql::reset_root_password(&server, root_pw_2),
            || docker.run(&server, &binds, None).map(drop),
            || docker.ready(Driver::Mysql, at),
        )
        .expect("ensure_admin_password on kept volume");
        assert!(reset, "same-slug recreate must reset MySQL root password");
        assert!(
            session::block_on(mysql::check_admin_login(&admin))
                .unwrap()
                .is_err(),
            "old root password must no longer work"
        );
        session::block_on(mysql::check_admin_login(&admin2))
            .unwrap()
            .expect("new root password login over TLS");
        let envs_recreated = orbit_docker::container_env_names(&json!({
            "name": server.container, "timeout_seconds": 30
        }))
        .unwrap()
        .unwrap();
        assert!(
            !envs_recreated.iter().any(|k| k == "MYSQL_ROOT_PASSWORD"),
            "recreated container must not carry MYSQL_ROOT_PASSWORD: {envs_recreated:?}"
        );
        let survived = read::read(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "database": "shop_app",
                "username": "shop_app",
                "password": owner_pw,
                "mode": "query",
                "sql": "SELECT COUNT(*) AS n FROM items",
            }),
        )
        .expect("data survived same-slug recreate");
        assert_eq!(survived["rows"][0]["n"], "3");
        eprintln!("[mysql] same-slug re-create password reset + data preservation ok");

        // 5a. New MySQL destroy blockers: performance_schema.metadata_locks and cross-schema DEFINER.
        let lock_tx_hold = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let lock_ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hold_flag = std::sync::Arc::clone(&lock_tx_hold);
        let ready_flag = std::sync::Arc::clone(&lock_ready);
        let locker = std::thread::spawn(move || {
            let lock_admin = session::Admin::new(address, port, root_pw_2);
            session::block_on(async {
                let mut conn = lock_admin.my_connect("").await?;
                sqlx::raw_sql("BEGIN")
                    .execute(&mut conn)
                    .await
                    .map_err(|e| e.to_string())?;
                let _: Vec<sqlx::mysql::MySqlRow> = sqlx::raw_sql("SELECT * FROM shop_app.items")
                    .fetch_all(&mut conn)
                    .await
                    .map_err(|e| e.to_string())?;
                ready_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                while hold_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
                let _ = conn.close().await;
                Ok::<_, String>(())
            })
            .unwrap()
            .unwrap();
        });
        while !lock_ready.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let mdl_blocked = destroy(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "shop_app",
                "owner": "shop_app",
                "users": [
                    {"name": "reader", "replication": false},
                    {"name": "writer", "replication": false},
                    {"name": "wedged", "replication": false},
                ],
                "attempt": ATTEMPT,
                "strict": true,
            }),
        )
        .unwrap_err();
        lock_tx_hold.store(false, std::sync::atomic::Ordering::SeqCst);
        locker.join().unwrap();
        assert!(
            mdl_blocked.starts_with("database.in_use:"),
            "expected metadata_locks blocker, got: {mdl_blocked}"
        );

        // Cross-schema DEFINER view owned by shop_app blocks destroy until dropped.
        session::block_on(async {
            let mut conn = admin2.my_connect("").await?;
            sqlx::raw_sql("CREATE DATABASE other_definer_db")
                .execute(&mut conn)
                .await
                .map_err(|e| e.to_string())?;
            sqlx::raw_sql(
                "CREATE DEFINER='shop_app'@'%' SQL SECURITY DEFINER \
                 VIEW other_definer_db.v_items AS SELECT 1 AS ok",
            )
            .execute(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
            let _ = conn.close().await;
            Ok::<_, String>(())
        })
        .unwrap()
        .expect("create cross-schema DEFINER view");
        let definer_blocked = destroy(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "shop_app",
                "owner": "shop_app",
                "users": [
                    {"name": "reader", "replication": false},
                    {"name": "writer", "replication": false},
                    {"name": "wedged", "replication": false},
                ],
                "attempt": ATTEMPT,
                "strict": true,
            }),
        )
        .unwrap_err();
        session::block_on(async {
            let mut conn = admin2.my_connect("").await?;
            sqlx::raw_sql("DROP DATABASE IF EXISTS other_definer_db")
                .execute(&mut conn)
                .await
                .map_err(|e| e.to_string())?;
            let _ = conn.close().await;
            Ok::<_, String>(())
        })
        .unwrap()
        .expect("drop other_definer_db");
        assert!(
            definer_blocked.starts_with("database.in_use:"),
            "expected cross-schema DEFINER blocker, got: {definer_blocked}"
        );
        eprintln!("[mysql] destroy blockers (metadata_locks + cross-schema DEFINER) ok");

        // 5b. database.destroy (strict) drops database, owner, and extra users.
        let destroyed = destroy(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "shop_app",
                "owner": "shop_app",
                "users": [
                    {"name": "reader", "replication": false},
                    {"name": "writer", "replication": false},
                    {"name": "wedged", "replication": false},
                ],
                "attempt": ATTEMPT,
                "strict": true,
            }),
        )
        .expect("mysql database.destroy");
        assert_eq!(destroyed["dropped"], true);
        eprintln!("[mysql] database.destroy ok: {destroyed}");

        // 5c. register refuses global and dynamic privileges and roles; a foreign owner is never adopted; a failed
        // create retries with its attempt.
        let my_admin = |stmts: &[&str]| {
            session::block_on(async {
                let mut conn = admin2.my_connect("").await?;
                for stmt in stmts {
                    sqlx::raw_sql(AssertSqlSafe((*stmt).to_owned()))
                        .execute(&mut conn)
                        .await
                        .map_err(|e| format!("{stmt}: {e}"))?;
                }
                let _ = conn.close().await;
                Ok::<_, String>(())
            })
            .unwrap()
            .unwrap();
        };
        let my_login = |user: &str, pw: &str, db: &str| -> Result<(), String> {
            session::block_on(async {
                let opts = session::my_options(address, port, user, pw, db);
                let conn = session::my_connect(&opts).await?;
                let _ = conn.close().await;
                Ok::<_, String>(())
            })?
        };
        let my_user_exists = |user: &str| -> bool {
            session::block_on(async {
                let mut conn = admin2.my_connect("").await.unwrap();
                let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mysql.user WHERE User = ?")
                    .bind(user)
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
                let _ = conn.close().await;
                n
            })
            .unwrap()
                != 0
        };
        let my_schema_exists = |db: &str| -> bool {
            session::block_on(async {
                let mut conn = admin2.my_connect("").await.unwrap();
                let found = mysql::schema_exists(&mut conn, db).await.unwrap();
                let _ = conn.close().await;
                found
            })
            .unwrap()
        };
        my_admin(&[
            "CREATE USER 'sys_owner'@'%' IDENTIFIED BY 'sys-owner-pw-1234'",
            "GRANT SYSTEM_USER ON *.* TO 'sys_owner'@'%'",
            "CREATE DATABASE sys_db",
            "GRANT ALL PRIVILEGES ON `sys_db`.* TO 'sys_owner'@'%'",
            "CREATE USER 'global_owner'@'%' IDENTIFIED BY 'global-owner-pw-1234'",
            "GRANT SELECT, INSERT, UPDATE, DELETE, ALTER ON *.* TO 'global_owner'@'%'",
            "CREATE DATABASE global_db",
            "GRANT ALL PRIVILEGES ON `global_db`.* TO 'global_owner'@'%'",
            "CREATE ROLE 'admin_role'",
            "GRANT ROLE_ADMIN ON *.* TO 'admin_role'",
            "CREATE USER 'role_owner'@'%' IDENTIFIED BY 'role-owner-pw-1234'",
            "GRANT 'admin_role' TO 'role_owner'@'%'",
            "CREATE DATABASE role_db",
            "GRANT ALL PRIVILEGES ON `role_db`.* TO 'role_owner'@'%'",
            "CREATE USER 'grant_owner'@'%' IDENTIFIED BY 'grant-owner-pw-1234'",
            "GRANT USAGE ON *.* TO 'grant_owner'@'%' WITH GRANT OPTION",
            "CREATE DATABASE grant_db",
            "GRANT ALL PRIVILEGES ON `grant_db`.* TO 'grant_owner'@'%'",
            // A reader of `mysql.*` reads every account's credentials into its own tables.
            "CREATE USER 'reader_owner'@'%' IDENTIFIED BY 'reader-owner-pw-1234'",
            "GRANT SELECT ON `mysql`.* TO 'reader_owner'@'%'",
            "CREATE DATABASE reader_db",
            "GRANT ALL PRIVILEGES ON `reader_db`.* TO 'reader_owner'@'%'",
            "CREATE USER 'table_owner'@'%' IDENTIFIED BY 'table-owner-pw-1234'",
            "GRANT SELECT ON `mysql`.`user` TO 'table_owner'@'%'",
            "CREATE DATABASE table_db",
            "GRANT ALL PRIVILEGES ON `table_db`.* TO 'table_owner'@'%'",
            "CREATE USER 'plain_owner'@'%' IDENTIFIED BY 'plain-owner-pw-1234'",
            "CREATE DATABASE plain_db",
            // The wildcard-escaped name, as Orbit grants it.
            "GRANT ALL PRIVILEGES ON `plain\\_db`.* TO 'plain_owner'@'%'",
        ]);
        let import_owner = |user: &str, pw: &str, db: &str| -> bool {
            session::block_on(import::owner_proven(
                Driver::Mysql,
                address,
                port,
                user,
                pw,
                db,
            ))
            .unwrap()
        };
        // A plain owner passes import's owner check and registers.
        assert!(
            import_owner("plain_owner", "plain-owner-pw-1234", "plain_db"),
            "a plain owner passes database.import's owner check"
        );
        let registered = register(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "plain_db",
                "username": "plain_owner",
                "password": "plain-owner-pw-1234",
                "attempt": ATTEMPT,
            }),
        )
        .expect("a plain owner registers");
        assert_eq!(registered["registered"], true);
        for (db, user, pw) in [
            ("reader_db", "reader_owner", "reader-owner-pw-1234"),
            ("table_db", "table_owner", "table-owner-pw-1234"),
            ("sys_db", "sys_owner", "sys-owner-pw-1234"),
            ("global_db", "global_owner", "global-owner-pw-1234"),
            ("role_db", "role_owner", "role-owner-pw-1234"),
            ("grant_db", "grant_owner", "grant-owner-pw-1234"),
        ] {
            // database.import proves the same rule from the owner's own session before it runs any dump SQL.
            assert!(
                !import_owner(user, pw, db),
                "{user}: database.import must refuse an elevated owner"
            );
            let err = register(
                &ctx,
                &json!({
                    "driver": "mysql",
                    "address": address.to_string(),
                    "port": port,
                    "root_password": root_pw_2,
                    "database": db,
                    "username": user,
                    "password": pw,
                    "attempt": ATTEMPT,
                }),
            )
            .unwrap_err();
            assert!(err.starts_with("database.role_elevated:"), "{user}: {err}");
            eprintln!("[mysql] {user}: register and import refuse");
        }

        // A foreign owner and its database: the create refuses before any change and a lenient destroy keeps both.
        my_admin(&[
            "CREATE USER 'shop_default'@'%' IDENTIFIED BY 'foreign-shop-pw-1234'",
            "CREATE DATABASE shop",
            "GRANT ALL PRIVILEGES ON `shop`.* TO 'shop_default'@'%'",
            "CREATE DATABASE orphan_db",
        ]);
        let foreign_attempt = "cccccccccccccccccccccccccccccccc";
        let err = create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "shop",
                "databases": ["shop", "shop_test"],
                "test_prefix": "shop_test",
                "username": "shop_default",
                "password": "orbit-would-set-this-pw",
                "attempt": foreign_attempt,
                "adopt_owner": false,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.name_conflict:"), "{err}");
        assert!(!my_schema_exists("shop_test"));
        my_login("shop_default", "foreign-shop-pw-1234", "shop")
            .expect("foreign password unchanged");
        // A foreign database with a free owner name: refused before the owner is made.
        let err = create(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "orphan_db",
                "username": "orphan_owner",
                "password": "orphan-owner-pw-1234",
                "attempt": foreign_attempt,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.name_conflict:"), "{err}");
        assert!(
            !my_user_exists("orphan_owner"),
            "a refused create makes no owner"
        );
        destroy(
            &ctx,
            &json!({
                "driver": "mysql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw_2,
                "database": "shop",
                "databases": ["shop", "shop_test"],
                "test_prefix": "shop_test",
                "owner": "shop_default",
                "drop_owner": true,
                "adopt_owner": false,
                "users": [],
                "attempt": foreign_attempt,
                "strict": false,
            }),
        )
        .expect("lenient destroy of a failed create");
        assert!(my_schema_exists("shop"), "the foreign database stays");
        my_login("shop_default", "foreign-shop-pw-1234", "shop").expect("the foreign owner stays");

        // Retry: a create that stopped part-way runs again with its attempt and password and finishes.
        let retry_attempt = "dddddddddddddddddddddddddddddddd";
        let retry = json!({
            "driver": "mysql",
            "address": address.to_string(),
            "port": port,
            "root_password": root_pw_2,
            "database": "retry_app",
            "databases": ["retry_app", "retry_app_test", "retry_app_test_test_1"],
            "test_prefix": "retry_app_test",
            "username": "retry_owner",
            "password": "retry-owner-pw-1234",
            "attempt": retry_attempt,
        });
        create(&ctx, &retry).expect("first create");
        my_admin(&[
            "DROP DATABASE retry_app_test_test_1",
            "ALTER USER 'retry_owner'@'%' ACCOUNT LOCK",
        ]);
        create(&ctx, &retry).expect("retry with the same attempt");
        assert!(my_schema_exists("retry_app_test_test_1"));
        my_login(
            "retry_owner",
            "retry-owner-pw-1234",
            "retry_app_test_test_1",
        )
        .expect("retried owner logs in");
        // database_user.create applies the same rule before it changes anything: an account carrying this attempt's
        // tag but holding a role, a dynamic privilege or the global grant option keeps its password and grants.
        let tagged = r#"{"attempt":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#;
        let mut seed = Vec::new();
        for (user, grant) in [
            ("tagged_role", "GRANT 'admin_role' TO 'tagged_role'@'%'"),
            (
                "tagged_dynamic",
                "GRANT SYSTEM_USER ON *.* TO 'tagged_dynamic'@'%'",
            ),
            (
                "tagged_grant",
                "GRANT USAGE ON *.* TO 'tagged_grant'@'%' WITH GRANT OPTION",
            ),
        ] {
            seed.push(format!(
                "CREATE USER '{user}'@'%' IDENTIFIED BY 'tagged-old-pw-1234' ATTRIBUTE '{tagged}'"
            ));
            seed.push(grant.to_owned());
            seed.push(format!("GRANT SELECT ON `retry_app`.* TO '{user}'@'%'"));
        }
        my_admin(&seed.iter().map(String::as_str).collect::<Vec<_>>());
        for user in ["tagged_role", "tagged_dynamic", "tagged_grant"] {
            let err = user_create(
                &ctx,
                &json!({
                    "driver": "mysql",
                    "address": address.to_string(),
                    "port": port,
                    "root_password": root_pw_2,
                    "database": "retry_app",
                    "owner": "retry_owner",
                    "username": user,
                    "password": "orbit-would-set-this-pw",
                    "read_only": false,
                    "attempt": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                }),
            )
            .unwrap_err();
            assert!(err.starts_with("database.name_conflict:"), "{user}: {err}");
            my_login(user, "tagged-old-pw-1234", "retry_app")
                .unwrap_or_else(|e| panic!("{user} keeps its password: {e}"));
        }
        eprintln!(
            "[mysql] register privilege and grant-option refusals, user create refuses elevated accounts unchanged, \
             foreign owner kept, create retry ok"
        );

        // A container at a server's name that carries another server's labels is never removed.
        let intruder = format!("{prefix}-db-intruder");
        struct Intruder(String);
        impl Drop for Intruder {
            fn drop(&mut self) {
                let _ = orbit_docker::container_ensure(&json!({
                    "name": self.0, "state": "absent", "force": true, "timeout_seconds": 60,
                }));
            }
        }
        let _intruder = Intruder(intruder.clone());
        let made = process::run(
            &[
                "docker",
                "create",
                "--name",
                &intruder,
                "--label",
                "orbit.role=database",
                "--label",
                &format!("orbit.prefix={prefix}"),
                "--label",
                "orbit.database.server=someone-else",
                "--label",
                "orbit.database.driver=mysql",
                order1["image"].as_str().unwrap(),
            ],
            b"",
            &[],
        );
        assert!(made.is_ok(), "docker create intruder: {made:?}");
        let err =
            server_destroy(&ctx, &json!({"driver": "mysql", "slug": "intruder"})).unwrap_err();
        assert!(
            err.starts_with("database.server_container_not_owned:"),
            "{err}"
        );
        assert!(
            orbit_docker::container_meta(&json!({"name": intruder, "timeout_seconds": 30}))
                .unwrap()
                .is_some(),
            "the foreign container stays"
        );
        eprintln!("[mysql] server_destroy keeps a container labelled for another server");

        // 6. database_server.destroy removes container.
        let srv_del = server_destroy(&ctx, &json!({"driver": "mysql", "slug": slug}))
            .expect("mysql server_destroy");
        assert_eq!(srv_del["removed"], true);
        eprintln!("[mysql] server_destroy ok: {srv_del}");
    }

    /// Real end-to-end proof against Orbit's pinned Valkey 8.1 image in a throwaway container on
    /// Beast (deleted along with its temp data dir on exit):
    /// `ORBIT_PROOF_ADDRESS=192.168.6.20 dev/cargo.sh test -p orbit-agent real_valkey_8_1_end_to_end -- --ignored --nocapture`
    #[test]
    #[ignore = "runs a throwaway Valkey 8.1 container on Docker"]
    fn real_valkey_8_1_end_to_end() {
        use super::super::roles::pins;
        use std::net::{Ipv4Addr, SocketAddr};

        let address: Ipv4Addr = std::env::var("ORBIT_PROOF_ADDRESS")
            .unwrap_or_else(|_| "192.168.6.20".into())
            .parse()
            .expect("ORBIT_PROOF_ADDRESS");
        let port: u16 = std::env::var("ORBIT_PROOF_VALKEY_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(26399);
        let id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let prefix = format!("omegaproof-vk-{id}");
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.prefix = prefix.clone();
        let slug = "proof-vk";
        let container = database::container(&ctx.roles, slug);
        let data_dir = std::env::temp_dir().join(format!("{prefix}-data"));
        let state_dir = std::env::temp_dir().join(format!("{prefix}-state"));
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        ctx.roles.state = state_dir.to_string_lossy().into_owned();
        let root_pw = "valkey-proof-root-0123456789abcdef";

        struct Cleanup {
            container: String,
            data_dir: std::path::PathBuf,
            state_dir: std::path::PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = orbit_docker::container_ensure(&json!({
                    "name": self.container, "state": "absent", "force": true, "timeout_seconds": 60,
                }));
                let _ = std::fs::remove_dir_all(&self.data_dir);
                let _ = std::fs::remove_dir_all(&self.state_dir);
            }
        }
        let _cleanup = Cleanup {
            container: container.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
        };

        // 1. Start pinned Valkey 8.1 container with default_open=true (proving real default-user close).
        let open_acl = valkey::render_acl(root_pw, true, &[]).unwrap();
        assert!(valkey::publish_acl(&data_dir, &open_acl).unwrap());
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        let bind_arg = format!("{}:/data", data_dir.display());
        let port_arg = format!("{address}:{port}:6379");
        let user_arg = format!("{uid}:{gid}");
        process::run(
            &[
                "docker",
                "run",
                "-d",
                "--name",
                &container,
                "--user",
                &user_arg,
                "-w",
                "/data",
                "-v",
                &bind_arg,
                "-p",
                &port_arg,
                pins::VALKEY_IMAGE,
                "valkey-server",
                "--appendonly",
                "yes",
                "--dir",
                "/data",
                "--aclfile",
                "/data/users.acl",
            ],
            b"",
            &[],
        )
        .expect("start pinned valkey container");
        let at = SocketAddr::from((address, port));
        database::ready(Driver::Redis, at).expect("valkey ready");

        let mut open_client = valkey::Client::connect(at).expect("open connect");
        assert_eq!(open_client.command(&["PING"]).unwrap(), valkey::Resp::Pong);
        let info = open_client.command(&["INFO", "server"]).unwrap();
        let version = valkey::parse_server_version(info.as_str().unwrap()).unwrap();
        assert!(version.starts_with("8.1."), "unexpected version: {version}");
        assert!(!valkey::test_probe_requires_password(at).unwrap());
        eprintln!(
            "[valkey] server ready (default_open=true): container={container} version={version}"
        );

        // 2. Add scoped ACL user `app-cache` and reload live via ACL LOAD.
        let app_pw = "app-cache-secret-pw-42";
        let app_user = valkey::AclUser {
            username: "app-cache".into(),
            password: Zeroizing::new(app_pw.into()),
            rules: "on ~app:* resetchannels -@all +@read +@write +ping -@admin -@dangerous -function -script".into(),
        };
        let acl_with_user =
            valkey::render_acl(root_pw, true, std::slice::from_ref(&app_user)).unwrap();
        assert!(
            !acl_with_user.contains(app_pw),
            "users.acl must never contain plaintext password"
        );
        assert!(valkey::publish_acl(&data_dir, &acl_with_user).unwrap());
        assert_eq!(
            open_client.command(&["ACL", "LOAD"]).unwrap(),
            valkey::Resp::Ok
        );
        valkey::test_verify_live_users(
            &mut open_client,
            root_pw,
            true,
            std::slice::from_ref(&app_user),
        )
        .expect("verify live acl with user");

        // Wrong password refused; valid ACL user accesses app:* and is denied other:* and CONFIG.
        assert!(valkey::Client::authenticate(at, "app-cache", "wrong-pw").is_err());
        let mut app_client =
            valkey::Client::authenticate(at, "app-cache", app_pw).expect("app-cache auth");
        assert_eq!(
            app_client.command(&["SET", "app:k1", "hello"]).unwrap(),
            valkey::Resp::Ok
        );
        assert_eq!(
            app_client.command(&["GET", "app:k1"]).unwrap(),
            valkey::Resp::Text("hello".into())
        );
        assert!(matches!(
            app_client.command(&["SET", "other:k1", "nope"]).unwrap(),
            valkey::Resp::Err(ref e) if e.contains("NOPERM")
        ));
        assert!(matches!(
            app_client.command(&["CONFIG", "GET", "dir"]).unwrap(),
            valkey::Resp::Err(ref e) if e.contains("NOPERM")
        ));
        eprintln!(
            "[valkey] ACL user `app-cache` authenticated, allowed app:*, denied other:* and CONFIG"
        );

        // 3. Default-user close guard refuses while another default client is connected, then closes cleanly.
        let bystander = valkey::Client::connect(at).expect("bystander default client");
        let drain_err = valkey::test_require_drained(&mut open_client).unwrap_err();
        assert!(
            drain_err.starts_with("database.server_in_use:"),
            "{drain_err}"
        );
        drop(bystander);
        valkey::test_require_drained(&mut open_client).expect("drained once bystander left");

        let closed_acl =
            valkey::render_acl(root_pw, false, std::slice::from_ref(&app_user)).unwrap();
        assert!(!closed_acl.contains(root_pw));
        assert!(valkey::publish_acl(&data_dir, &closed_acl).unwrap());
        assert_eq!(
            open_client.command(&["ACL", "LOAD"]).unwrap(),
            valkey::Resp::Ok
        );
        drop(open_client);

        // Fresh unauthenticated PING now returns NOAUTH; wrong password refused; admin AUTH + PING ok.
        assert!(valkey::test_probe_requires_password(at).unwrap());
        assert!(valkey::Client::authenticate(at, "default", "wrong-root").is_err());
        let mut admin_client =
            valkey::Client::authenticate(at, "default", root_pw).expect("admin auth");
        assert_eq!(admin_client.command(&["PING"]).unwrap(), valkey::Resp::Pong);
        valkey::test_verify_live_users(
            &mut admin_client,
            root_pw,
            false,
            std::slice::from_ref(&app_user),
        )
        .expect("verify closed live acl");
        // Scoped user still works after closing default user.
        let mut app_client2 =
            valkey::Client::authenticate(at, "app-cache", app_pw).expect("app-cache still works");
        assert_eq!(
            app_client2.command(&["GET", "app:k1"]).unwrap(),
            valkey::Resp::Text("hello".into())
        );
        eprintln!(
            "[valkey] default user closed: NOAUTH verified, admin AUTH verified, ACL user preserved"
        );

        // 4. Destroy ACL user `app-cache` through valkey::user_destroy (requiring `owner` and locking ACL).
        let missing_owner = valkey::test_user_destroy_at(
            &ctx,
            &data_dir,
            &json!({
                "driver": "redis",
                "server_slug": slug,
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "default_open": false,
                "username": "app-cache",
                "users": [],
            }),
        )
        .unwrap_err();
        assert!(missing_owner.contains("params.owner"), "{missing_owner}");
        let destroyed = valkey::test_user_destroy_at(
            &ctx,
            &data_dir,
            &json!({
                "driver": "redis",
                "server_slug": slug,
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "default_open": false,
                "owner": "app-cache",
                "users": [],
            }),
        )
        .expect("valkey user_destroy");
        assert_eq!(destroyed["dropped"], true);
        assert_eq!(destroyed["users"], json!(["app-cache"]));
        assert_eq!(
            admin_client
                .command(&["ACL", "GETUSER", "app-cache"])
                .unwrap(),
            valkey::Resp::Nil
        );
        assert!(valkey::Client::authenticate(at, "app-cache", app_pw).is_err());
        eprintln!("[valkey] valkey::user_destroy ok: {destroyed}");

        // 5. Destroy server container.
        let srv_del = server_destroy(&ctx, &json!({"driver": "redis", "slug": slug}))
            .expect("valkey server_destroy");
        assert_eq!(srv_del["removed"], true);
        eprintln!("[valkey] server_destroy ok: {srv_del}");
    }

    #[test]
    fn server_destroy_removes_matching_legacy_postgres_and_refuses_if_legacy_remains() {
        use std::collections::BTreeMap;

        let legacy_id = "1".repeat(64);
        let matching = orbit_docker::ContainerMeta {
            id: legacy_id.clone(),
            volume_mounts: vec![("orbit-main-data".into(), "/var/lib/postgresql".into())],
            labels: BTreeMap::new(),
        };
        let other = orbit_docker::ContainerMeta {
            id: "2".repeat(64),
            volume_mounts: vec![("orbit-other-data".into(), "/var/lib/postgresql".into())],
            labels: BTreeMap::new(),
        };
        // No container at the server's own name; only the legacy one answers.
        let legacy_only = |meta: orbit_docker::ContainerMeta| {
            move |name: &str| Ok((name == "orbit-postgres").then(|| meta.clone()))
        };

        // Missing new container, matching legacy container -> removes legacy by its ID and answers removed=true.
        let mut removed_names = Vec::new();
        let removed = destroy_server_containers(
            "orbit",
            Driver::Pgsql,
            "main",
            |name, id| {
                removed_names.push((name.to_owned(), id.to_owned()));
                Ok(name == "orbit-postgres")
            },
            legacy_only(matching.clone()),
        )
        .unwrap();
        assert!(removed);
        assert_eq!(removed_names, [("orbit-postgres".to_owned(), legacy_id)]);

        // Matching legacy container that fails to disappear -> error (never removed=false).
        let err = destroy_server_containers(
            "orbit",
            Driver::Pgsql,
            "main",
            |_, _| Ok(false),
            legacy_only(matching),
        )
        .unwrap_err();
        assert!(
            err.starts_with("database.server_remove_incomplete"),
            "{err}"
        );

        // Legacy container owned by a different slug -> untouched, removed=false.
        let removed = destroy_server_containers(
            "orbit",
            Driver::Pgsql,
            "main",
            |name, _| panic!("{name} must stay"),
            legacy_only(other),
        )
        .unwrap();
        assert!(!removed);

        // Non-PostgreSQL driver never touches legacy postgres.
        let removed = destroy_server_containers(
            "orbit",
            Driver::Mysql,
            "main",
            |_, _| Ok(false),
            |name| {
                assert_eq!(
                    name, "orbit-db-main",
                    "mysql must not inspect legacy postgres"
                );
                Ok(None)
            },
        )
        .unwrap();
        assert!(!removed);
    }

    /// The container at the server's name is removed only when its labels name this server, and only by the ID that
    /// read saw.
    #[test]
    fn server_destroy_removes_only_a_container_labelled_for_the_server() {
        use std::collections::BTreeMap;

        let id = "3".repeat(64);
        let labelled = |pairs: &[(&str, &str)]| orbit_docker::ContainerMeta {
            id: id.clone(),
            volume_mounts: Vec::new(),
            labels: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
        };
        let own = [
            ("orbit.role", "database"),
            ("orbit.prefix", "orbit"),
            ("orbit.database.server", "main"),
            ("orbit.database.driver", "mysql"),
        ];
        let mut sent = Vec::new();
        let removed = destroy_server_containers(
            "orbit",
            Driver::Mysql,
            "main",
            |name, expected| {
                sent.push((name.to_owned(), expected.to_owned()));
                Ok(true)
            },
            |_| Ok(Some(labelled(&own))),
        )
        .unwrap();
        assert!(removed);
        assert_eq!(sent, [("orbit-db-main".to_owned(), id.clone())]);

        for (key, wrong) in [
            ("orbit.role", Some("process")),
            ("orbit.prefix", Some("other")),
            ("orbit.database.server", Some("billing")),
            ("orbit.database.driver", Some("pgsql")),
            ("orbit.database.server", None),
        ] {
            let pairs: Vec<(&str, &str)> = own
                .iter()
                .filter(|(k, _)| *k != key)
                .copied()
                .chain(wrong.map(|w| (key, w)))
                .collect();
            let err = destroy_server_containers(
                "orbit",
                Driver::Mysql,
                "main",
                |name, _| panic!("{name} must stay"),
                |_| Ok(Some(labelled(&pairs))),
            )
            .unwrap_err();
            assert!(
                err.starts_with("database.server_container_not_owned:"),
                "{key}: {err}"
            );
        }
        // A container swapped in after the read is refused by the remove, not taken.
        assert_eq!(
            map_server_remove(Err(orbit_docker::Failure {
                code: "docker.container_id_mismatch",
                detail: "orbit-db-main does not have the expected ID".into(),
            }))
            .unwrap_err(),
            "database.server_container_not_owned: orbit-db-main does not have the expected ID"
        );
    }
}
