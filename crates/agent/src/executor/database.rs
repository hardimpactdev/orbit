//! The database actions on the node's PostgreSQL server (the database role's Docker container
//! `<prefix>-postgres`). Every SQL action runs through sqlx over the server's published private
//! address, with parameterized statements where PostgreSQL allows and Orbit's validated quoting
//! where it does not (identifiers and DDL), and with passwords sent only as SCRAM verifiers bound
//! to `creation.verifier` inside a quiet transaction. Only `database_server.create` resets the
//! admin password over the container's peer-auth socket, so a recreated server on kept data takes
//! the Gateway's password.
//!
//! - `database_server.create`: the server container runs the pinned image on the node's private
//!   address and the Instance bridge, initialized with the Gateway's admin password, which then
//!   leaves the container; admin password reset runs over peer auth, login and version checks over
//!   sqlx.
//! - `database.create`: the owner login, tagged with the create's attempt, and its database, owned
//!   by it, closed to PUBLIC. Any login or database of the name that the attempt did not make is
//!   `database.name_conflict`.
//! - `database.destroy` ([`destroy`]): only what Orbit provably made goes, the database closed to
//!   new sessions first.
//! - `database_user.create`: a login with exact grants on one database, or an update of it.
//! - `database_server.destroy`: the server container goes through `orbit_docker`; its data volume
//!   stays (Orbit's `operation-database-server-destroy` workflow).
//! - `database.import` and `database.import_read` ([`import`]), `database.read` and
//!   `database.write` ([`read`]): one sqlx session as the connection's own login.

mod destroy;
mod dump;
pub mod import;
pub mod read;
mod session;
mod sql;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection as _};
use zeroize::Zeroizing;

use super::{
    Context, process,
    roles::{access, database, instances, pins},
};

/// Statement and idle-in-transaction timeout for admin sqlx sessions, in milliseconds.
const ADMIN_TIMEOUT: &str = "30000";

/// Silences server-side statement and parameter logging for the current transaction while a SCRAM
/// verifier is installed (from Orbit's `sql_create.rs`).
const PG_QUIET: &str = "SET LOCAL log_statement = 'none'; SET LOCAL log_min_duration_statement = -1; \
    SET LOCAL log_min_duration_sample = -1; SET LOCAL log_transaction_sample_rate = 0; \
    SET LOCAL log_parameter_max_length = 0; SET LOCAL log_parameter_max_length_on_error = 0; \
    SET LOCAL log_min_error_statement = 'panic'; SET LOCAL log_min_messages = 'panic'; \
    SET LOCAL log_duration = off";

/// Orbit's `DatabaseStatements::NAME`: database and login names the statements may hold.
fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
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

fn name_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, String> {
    let name = str_param(params, key)?;
    if !valid_name(name) {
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
fn peer_set_password(ctx: &Context, verifier: &str) -> Result<(), String> {
    let container = database::container(&ctx.roles);
    let statement = Zeroizing::new(format!("ALTER ROLE postgres PASSWORD '{verifier}';\n"));
    // psql may echo the statement in its error, so its output stays out of the error.
    process::run(
        &[
            "docker",
            "exec",
            "-i",
            "-u",
            "postgres",
            &container,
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

/// Params `{driver: "pgsql", slug, tag, port, address, password}`: `slug` names the server's data volume, `address` is
/// the node's private IPv4 address, `password` the admin password the Gateway keeps encrypted. Runs the server as
/// Orbit's `database_server.create` does ([`database::run_server`]): published on `address` and, when the node has it,
/// the Instance bridge's address. An empty volume is initialized by one start with the password, which then leaves the
/// container; the admin password is then set over the socket's peer auth, as a SCRAM verifier, so a volume that already
/// holds data takes it too; an admin login over TCP checks it through sqlx. The password reaches the node's tmpfs only
/// while the first container is created. Answers the addresses, never the password.
pub fn server_create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
    if params["driver"].as_str() != Some("pgsql") {
        return Err("params.driver must be pgsql".into());
    }
    let slug = str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let tag = str_param(params, "tag")?;
    if tag != pins::POSTGRES_MAJOR {
        return Err(format!(
            "the node runs PostgreSQL {}, not {tag}",
            pins::POSTGRES_MAJOR
        ));
    }
    let port = params["port"].as_u64().ok_or("params.port is required")?;
    if port != u64::from(s.postgres_port) {
        return Err(format!(
            "the node publishes PostgreSQL on port {}, not {port}",
            s.postgres_port
        ));
    }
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
        let name = instances::bridge(s);
        instances::admit(
            &name,
            vec![database::ufw_rule(s, &gateway.to_string())],
            "ufw",
        )?;
    }
    let mut binds = vec![address];
    binds.extend(bridge.filter(|b| *b != address));
    let server = database::server(s, slug);
    let admin_session = session::Admin::new(address, password);
    let set_password = || {
        let verifier = Zeroizing::new(scram(password, &salt()?));
        peer_set_password(ctx, &verifier)
    };
    let check = || {
        let ok = session::block_on(async {
            let mut conn = admin_session
                .connect(ctx, "postgres", Some(ADMIN_TIMEOUT))
                .await
                .map_err(|e| format!("database.server_login_failed: {e}"))?;
            let one: Result<i32, _> = sqlx::query_scalar("SELECT 1").fetch_one(&mut conn).await;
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
            database::FirstStart::write(
                &database::first_start_dir(s),
                &database::first_start_env(password),
            )
        },
        set_password,
        check,
    )?;
    let version = session::block_on(async {
        let mut conn = admin_session
            .connect(ctx, "postgres", Some(ADMIN_TIMEOUT))
            .await?;
        let version: Result<String, _> = sqlx::query_scalar("SHOW server_version")
            .fetch_one(&mut conn)
            .await;
        let _ = conn.close().await;
        version.map_err(|_| "database.query_failed: reading server_version failed".to_owned())
    })??;
    let version = version.trim();
    if !version.starts_with(&format!("{tag}.")) && version != tag {
        return Err(format!(
            "{} answers PostgreSQL {version}, not {tag}",
            server.container
        ));
    }
    Ok(json!({
        "container": server.container, "port": s.postgres_port, "version": version, "changed": changed,
        "addresses": binds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bridge_address": bridge.map(|b| b.to_string()),
    }))
}

// ---- database_server.destroy ----

fn map_server_remove(result: Result<u32, orbit_docker::Failure>) -> Result<bool, String> {
    match result {
        Ok(changes) => Ok(changes > 0),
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

/// Params `{driver: "pgsql", slug}`. Removes the server container through `orbit_docker` and checks
/// it is gone. A container that is already gone counts as removed. The server's data volume stays,
/// so a server made again under the slug finds its data.
pub fn server_destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
    if params["driver"].as_str() != Some("pgsql") {
        return Err("params.driver must be pgsql".into());
    }
    let slug = str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let container = database::container(s);
    let removed = map_server_remove(orbit_docker::container_ensure(&json!({
        "name": container,
        "state": "absent",
        "force": true,
        "timeout_seconds": 60,
    })))?;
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

/// Whether an existing role may be claimed by this `database.create` attempt: only when it carries
/// this attempt's tag and holds no elevated attribute.
fn owner_allowed(tag: Option<&str>, elevated: bool, attempt: &str) -> bool {
    tag == Some(attempt) && !elevated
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
    ctx: &Context,
    admin: &session::Admin,
    database: &str,
    user: &str,
    password: &str,
    locale: Option<&str>,
    attempt: &str,
) -> Result<(), String> {
    let verifier = Zeroizing::new(scram(password, &salt()?));

    // Phase 1: create/verify the attempt-tagged owner and check database conflict in one locked transaction.
    let mut conn = admin.connect(ctx, "postgres", Some(ADMIN_TIMEOUT)).await?;
    let owner_tx = async {
        sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to lock role catalog".to_owned())?;
        let existing: Option<(Option<String>, bool)> = sqlx::query_as(
            "SELECT shobj_description(oid, 'pg_authid'), \
                    rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls \
             FROM pg_catalog.pg_authid WHERE rolname = $1::name",
        )
        .bind(user)
        .fetch_optional(&mut conn)
        .await
        .map_err(|_| "database.query_failed: failed to read role catalog".to_owned())?;
        match existing {
            None => pg_exec(&mut conn, pg_create_role_sql(user, attempt)).await?,
            Some((tag, elevated)) if owner_allowed(tag.as_deref(), elevated, attempt) => {}
            Some(_) => return Err(create_conflict(database, user)),
        }
        if pg_database_owner_matches(&mut conn, database, user).await? == Some(false) {
            return Err(create_conflict(database, user));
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

    // Phase 2: create the database if absent (outside transaction) and revoke PUBLIC on the database.
    let db_phase = async {
        match pg_database_owner_matches(&mut conn, database, user).await? {
            Some(false) => return Err(create_conflict(database, user)),
            Some(true) => {}
            None => {
                let created = sqlx::raw_sql(AssertSqlSafe(pg_create_database_sql(
                    database, user, locale,
                )))
                .execute(&mut conn)
                .await;
                if let Err(err) = created {
                    if session::duplicate_database_error(&err) {
                        match pg_database_owner_matches(&mut conn, database, user).await? {
                            Some(true) => {}
                            _ => return Err(create_conflict(database, user)),
                        }
                    } else {
                        return Err("database.query_failed: failed to create database".to_owned());
                    }
                }
            }
        }
        pg_exec(&mut conn, pg_restrict_database_sql(database)).await
    }
    .await;
    let _ = conn.close().await;
    db_phase?;

    // Phase 3: restrict the public schema inside the new database and read back the grants.
    let mut inside = admin.connect(ctx, database, Some(ADMIN_TIMEOUT)).await?;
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
        .map_err(|_| "database.query_failed: failed to verify schema restrictions".to_owned())?;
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

    // Phase 4: prove the owner can log in over TCP with its password.
    let owner_options = session::options(
        ctx,
        admin.address,
        user,
        password,
        database,
        Some(ADMIN_TIMEOUT),
    );
    let mut owner_conn = session::connect(&owner_options).await?;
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

pub fn create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let database = name_param(params, "database")?;
    let user = name_param(params, "username")?;
    let password = str_param(params, "password")?;
    if !session::valid_password(password) {
        return Err(session::PASSWORD_ERROR.into());
    }
    let attempt = str_param(params, "attempt")?;
    if !attempt_tag(attempt) {
        return Err("params.attempt must be 32 lower-case hex digits".into());
    }
    if user == "postgres" || user.starts_with("pg_") {
        return Err("database.user_reserved: the owner is a system role".into());
    }
    let locale = match &params["locale"] {
        Value::Null => None,
        Value::String(l) if l == "C" || l == "C.UTF-8" => Some(l.as_str()),
        _ => return Err("params.locale must be C or C.UTF-8".into()),
    };
    let admin = session::Admin::from_params(params)?;
    session::block_on(create_async(
        ctx, &admin, database, user, password, locale, attempt,
    ))??;
    Ok(json!({"database": database, "username": user, "login_checked": true}))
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
    ctx: &Context,
    admin: &session::Admin,
    spec: &UserSpec<'_>,
    password: &str,
) -> Result<(), String> {
    let mut conn = admin
        .connect(ctx, spec.database, Some(ADMIN_TIMEOUT))
        .await?;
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
        let existing: Option<(Option<String>, bool)> = sqlx::query_as(
            "SELECT rolpassword, rolsuper OR rolcreatedb OR rolcreaterole OR rolbypassrls \
             FROM pg_catalog.pg_authid WHERE rolname = $1::name",
        )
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
    let user_options = session::options(
        ctx,
        admin.address,
        spec.user,
        password,
        spec.database,
        Some(ADMIN_TIMEOUT),
    );
    let mut user_conn = session::connect(&user_options).await?;
    let checked: Result<bool, _> = sqlx::query_scalar(
        "SELECT current_user::text = $1 \
            AND current_database()::text = $2 \
            AND has_database_privilege(current_database(), 'CONNECT') \
            AND has_schema_privilege('public', 'USAGE') \
            AND ( \
                SELECT rolreplication = $3 \
                   AND NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolbypassrls) \
                FROM pg_catalog.pg_roles \
                WHERE rolname = current_user \
            )",
    )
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
    let spec = UserSpec {
        database: name_param(params, "database")?,
        owner: name_param(params, "owner")?,
        user: name_param(params, "username")?,
        read_only: bool_param(params, "read_only")?,
        replication: bool_param(params, "replication")?,
        known: bool_param(params, "known_user")?,
    };
    if spec.user == "postgres" || spec.user.starts_with("pg_") || spec.user == spec.owner {
        return Err("database.user_reserved: the login is the owner or a system role".into());
    }
    let password = str_param(params, "password")?;
    if !session::valid_password(password) {
        return Err(session::PASSWORD_ERROR.into());
    }
    let admin = session::Admin::from_params(params)?;
    session::block_on(user_create_async(ctx, &admin, &spec, password))??;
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
            let address: Ipv4Addr = match std::env::var("ORBIT_TEST_PG_ADDRESS") {
                Ok(addr) => addr.parse().expect("ORBIT_TEST_PG_ADDRESS"),
                Err(_) => {
                    let container = database::container(&ctx.roles);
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
            session::Admin::new(self.address, &self.root_password)
        }

        pub fn admin_exec(&self, db: &str, sql: &str) {
            let options = self.admin().options(&self.ctx, db, Some(ADMIN_TIMEOUT));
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
            let options = self.admin().options(&self.ctx, db, Some(ADMIN_TIMEOUT));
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
            let options = session::options(
                &self.ctx,
                self.address,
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
            let options = session::options(
                &self.ctx,
                self.address,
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
        // An existing login is accepted only when this attempt tagged it and it has no elevated flag.
        assert!(owner_allowed(Some(ATTEMPT), false, ATTEMPT));
        assert!(!owner_allowed(None, false, ATTEMPT));
        assert!(!owner_allowed(
            Some("ffffffffffffffffffffffffffffffff"),
            false,
            ATTEMPT
        ));
        assert!(!owner_allowed(Some(ATTEMPT), true, ATTEMPT));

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
    fn server_destroy_is_for_the_pgsql_server() {
        let ctx = crate::executor::tests::ctx();
        assert_eq!(
            server_destroy(&ctx, &json!({"driver": "mysql"})),
            Err("params.driver must be pgsql".into())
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
            create["tag"] = json!(pins::POSTGRES_MAJOR);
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
        let container = database::container(&ctx.roles);
        let create = |password: &str| {
            server_create(
                &ctx,
                &json!({"driver": "pgsql", "slug": "proof", "tag": pins::POSTGRES_MAJOR,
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
            let options =
                session::Admin::new(ip, pw).options(&ctx, "postgres", Some(ADMIN_TIMEOUT));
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
            let options =
                session::Admin::new(ip, pw).options(&ctx, "postgres", Some(ADMIN_TIMEOUT));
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
        let server = database::server(&ctx.roles, "proof");
        let file = database::FirstStart::write(
            &database::first_start_dir(&ctx.roles),
            &database::first_start_env("third-proof-password"),
        )
        .unwrap();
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
        assert!(database::remove(&container, &ctx.roles.prefix, true).unwrap());
        eprintln!("removed the container and purged the volume");
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("shop_dev"));
        for bad in ["", "a-b", "a\"b", "a b", &"a".repeat(64)] {
            assert!(!valid_name(bad), "{bad:?}");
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
}
