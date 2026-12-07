//! The database actions on the node's PostgreSQL server (the database role's Docker container
//! `<prefix>-postgres`). The statements are Orbit's (`DatabaseStatements`): the agent runs them
//! as `postgres` over the container's socket, with SQL on stdin and passwords only as SCRAM
//! verifiers. Each login check runs as the new login over TCP, with its password on stdin.
//!
//! - `database_server.create`: the server container runs the pinned image on the node's private address and the
//!   Instance bridge, initialized with the Gateway's admin password, which then leaves the container. On a kept data
//!   volume the admin password is set over the socket, as a SCRAM verifier.
//! - `database.create`: the owner login and its database, owned by it, closed to PUBLIC.
//! - `database.destroy`: refused while sessions use the database; else the database and its
//!   logins go.
//! - `database_user.create`: a login with exact grants on one database, or an update of it.
//! - `database_server.destroy`: the server container goes; its data volume stays (Orbit's
//!   `operation-database-server-destroy` workflow).
//! - `database.import` and `database.import_read` ([`import`]), `database.read` and `database.write` ([`read`]): one
//!   sqlx session as the connection's own login.

mod dump;
pub mod import;
pub mod read;
mod session;
mod sql;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Context, process,
    roles::{access, database, pins},
};

/// Orbit's `DatabaseStatements::NAME`: database and login names the statements may hold.
fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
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
/// salt and iterations, so the two are equal exactly when the password matches. That lets the user batch's name check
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

/// Runs SQL as `postgres` on the server's socket and returns the unaligned, tuples-only output.
fn admin(ctx: &Context, sql: &str) -> Result<String, String> {
    let container = database::container(&ctx.roles);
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
        sql.as_bytes(),
        &[],
    )
}

/// Runs SQL as `user` over TCP inside the container, the password as stdin's first line
/// (Orbit's login check).
fn as_login(
    ctx: &Context,
    user: &str,
    password: &str,
    db: &str,
    sql: &str,
) -> Result<String, String> {
    let container = database::container(&ctx.roles);
    // `IFS=` keeps a password's leading and trailing blanks.
    let script = "IFS= read -r PGPASSWORD && export PGPASSWORD && exec psql --no-psqlrc --host=127.0.0.1 \
                  --username=\"$1\" --dbname=\"$2\" --no-align --tuples-only --quiet --set=ON_ERROR_STOP=1";
    let stdin = format!("{password}\n{sql}");
    process::run(
        &[
            "docker", "exec", "-i", &container, "sh", "-c", script, "sh", user, db,
        ],
        stdin.as_bytes(),
        &[],
    )
}

fn lines(out: &str) -> Vec<&str> {
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect()
}

// ---- database_server.create ----

/// Params `{driver: "pgsql", tag, port, address, password}`: `address` is the node's private IPv4 address, `password`
/// the admin password the Gateway keeps encrypted. Runs the server as Orbit's `database_server.create` does
/// ([`database::run_server`]): published on `address` and, when the node has it, the Instance bridge's address; started
/// once with the password, which then also becomes `postgres`'s password as a SCRAM verifier over the socket (the data
/// volume may hold the cluster of an earlier server, whose admin password is another), checked by an admin login over
/// TCP, then made again without it and checked again. The password reaches the node's tmpfs only while the first
/// container is created. Answers the addresses, never the password.
pub fn server_create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
    if params["driver"].as_str() != Some("pgsql") {
        return Err("params.driver must be pgsql".into());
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
    if password.is_empty() || password.contains(['\n', '\r', '\0']) {
        return Err("params.password must be one line".into());
    }
    let bridge = access::bridge_gateway(s)?;
    let mut binds = vec![address];
    binds.extend(bridge.filter(|b| *b != address));
    let server = database::server(s);
    let check = || {
        let who = as_login(ctx, "postgres", password, "postgres", "SELECT 1;\n")
            .map_err(|e| format!("database.server_login_failed: {e}"))?;
        if lines(&who) == ["1"] {
            Ok(())
        } else {
            Err("database.server_login_failed: the admin login answered otherwise".into())
        }
    };
    let changed = database::run_server(
        &server,
        &binds,
        || {
            database::FirstStart::write(
                &database::first_start_dir(s),
                &database::first_start_env(password),
            )
        },
        || set_admin_password(ctx, &scram(password, &salt()?)),
        check,
    )?;
    let version = admin(ctx, "SHOW server_version;\n")?;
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

/// Sets `postgres`'s password to `verifier`, a SCRAM verifier, over the container's socket, and checks that the
/// cluster stores exactly it. The plaintext never reaches the server.
fn set_admin_password(ctx: &Context, verifier: &str) -> Result<(), String> {
    let out = admin(ctx, &admin_password_sql(verifier)?)
        .map_err(|e| format!("database.server_login_failed: set the admin password: {e}"))?;
    if lines(&out).last() == Some(&"t") {
        Ok(())
    } else {
        Err("database.server_login_failed: the cluster did not take the admin password".into())
    }
}

/// One transaction that sets `postgres`'s password to `verifier` with statement logging off, so the verifier never
/// reaches the server log, and answers `t` when the stored password is exactly `verifier`. Ported from Orbit's
/// `crates/host/src/postgres_create.rs` (`feat/gateway-rust-migration`): its logging guard and its read-back, over
/// `psql` on the socket, because on a kept volume only the socket's peer login knows `postgres`.
fn admin_password_sql(verifier: &str) -> Result<String, String> {
    if !verifier_ok(verifier) {
        return Err("the admin password verifier is not a SCRAM-SHA-256 verifier".into());
    }
    Ok(format!(
        "BEGIN;\n\
         SET LOCAL log_statement = 'none';\n\
         SET LOCAL log_min_duration_statement = -1;\n\
         SET LOCAL log_min_duration_sample = -1;\n\
         SET LOCAL log_transaction_sample_rate = 0;\n\
         SET LOCAL log_parameter_max_length = 0;\n\
         SET LOCAL log_parameter_max_length_on_error = 0;\n\
         SET LOCAL log_min_error_statement = 'panic';\n\
         SET LOCAL log_min_messages = 'panic';\n\
         SET LOCAL log_duration = off;\n\
         ALTER ROLE postgres PASSWORD '{verifier}';\n\
         SELECT coalesce(rolpassword = '{verifier}', false) FROM pg_catalog.pg_authid WHERE rolname = 'postgres';\n\
         COMMIT;\n"
    ))
}

/// Whether `verifier` is exactly a SCRAM-SHA-256 verifier as [`scram`] makes it (Orbit's `postgres_create.rs`
/// `verifier_ok`): it then holds no quote and cannot leave its SQL string.
fn verifier_ok(verifier: &str) -> bool {
    let Some((salt, keys)) = verifier
        .strip_prefix("SCRAM-SHA-256$4096:")
        .and_then(|v| v.split_once('$'))
    else {
        return false;
    };
    let Some((stored, server)) = keys.split_once(':') else {
        return false;
    };
    [(salt, 16), (stored, 32), (server, 32)]
        .iter()
        .all(|(value, len)| B64.decode(value).is_ok_and(|bytes| bytes.len() == *len))
}

// ---- database_server.destroy ----

/// Removes the server container and checks it is gone. A container that is already gone counts as removed. The data
/// volume stays, so a new server on the node finds its data.
pub fn server_destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
    if params["driver"].as_str() != Some("pgsql") {
        return Err("params.driver must be pgsql".into());
    }
    let container = database::container(s);
    let inspect = || {
        process::run(
            &[
                "docker",
                "container",
                "inspect",
                "--format",
                "{{.Id}}",
                &container,
            ],
            b"",
            &[],
        )
    };
    let present = inspect().is_ok();
    if present {
        process::run(&["docker", "rm", "--force", &container], b"", &[])
            .map_err(|e| format!("database.server_remove_failed: {e}"))?;
    }
    if inspect().is_ok() {
        return Err(format!(
            "database.server_remove_incomplete: {container} is still there"
        ));
    }
    Ok(
        json!({"container": container, "removed": present, "volume": database::volume(s), "backend": "absent"}),
    )
}

// ---- database.create ----

/// The guard and statements that create the owner login and its database
/// (Orbit's `DatabaseStatements::create` for PostgreSQL).
pub fn create_sql(database: &str, user: &str, verifier: &str, locale: Option<&str>) -> String {
    let locale = locale
        .map(|l| {
            format!(
                " TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE '{l}'"
            )
        })
        .unwrap_or_default();
    let foreign = format!(
        "SELECT datname FROM pg_database WHERE datname IN ('{database}') AND pg_get_userbyid(datdba) <> '{user}' \
         UNION ALL SELECT rolname FROM pg_roles WHERE rolname='{user}' AND (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication)"
    );
    let statement =
        format!("CREATE DATABASE \"{database}\" OWNER \"{user}\"{locale}").replace('\'', "''");
    format!(
        "DO $orbit$ BEGIN IF EXISTS ({foreign}) THEN RAISE EXCEPTION 'database.name_conflict'; END IF; END $orbit$;\n\
         DO $orbit$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname='{user}') THEN CREATE ROLE \"{user}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD '{verifier}'; ELSE ALTER ROLE \"{user}\" PASSWORD '{verifier}'; END IF; END $orbit$;\n\
         SELECT '{statement}' WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname='{database}')\\gexec\n\
         REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC;\n\
         \\connect {database}\n\
         REVOKE CREATE ON SCHEMA public FROM PUBLIC;\n\
         GRANT ALL ON SCHEMA public TO \"{user}\";\n"
    )
}

pub fn create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let database = name_param(params, "database")?;
    let user = name_param(params, "username")?;
    let password = str_param(params, "password")?;
    let locale = match &params["locale"] {
        Value::Null => None,
        Value::String(l) if l == "C" || l == "C.UTF-8" => Some(l.as_str()),
        _ => return Err("params.locale must be C or C.UTF-8".into()),
    };
    admin(
        ctx,
        &create_sql(database, user, &scram(password, &salt()?), locale),
    )?;
    let who = as_login(ctx, user, password, database, "SELECT current_user;\n")?;
    if lines(&who) != [user] {
        return Err(format!("the login check answered {:?}", who.trim()));
    }
    Ok(json!({"database": database, "username": user, "login_checked": true}))
}

// ---- database.destroy ----

/// What blocks dropping the database: sessions, replication slots, prepared transactions.
fn blockers_sql(database: &str) -> String {
    format!(
        "SELECT count(*) FROM (SELECT datname::text FROM pg_stat_activity WHERE datname = '{database}' \
         UNION ALL SELECT database::text FROM pg_replication_slots WHERE database = '{database}' \
         UNION ALL SELECT database::text FROM pg_prepared_xacts WHERE database = '{database}') b;\n"
    )
}

pub fn destroy_sql(database: &str, users: &[&str], exists: bool) -> String {
    let mut sql = String::new();
    if exists {
        sql.push_str(&format!("\\connect {database}\n"));
        for u in users {
            sql.push_str(&format!(
                "DO $orbit$ BEGIN IF EXISTS (SELECT FROM pg_roles WHERE rolname='{u}') THEN EXECUTE 'DROP OWNED BY \"{u}\"'; END IF; END $orbit$;\n"
            ));
        }
        sql.push_str("\\connect postgres\n");
        // Closed to new sessions first, so none slips in before the drop.
        sql.push_str(&format!(
            "ALTER DATABASE \"{database}\" ALLOW_CONNECTIONS false;\nDROP DATABASE IF EXISTS \"{database}\";\n"
        ));
    }
    for u in users {
        sql.push_str(&format!("DROP ROLE IF EXISTS \"{u}\";\n"));
    }
    sql
}

pub fn destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let database = name_param(params, "database")?;
    let users = params["users"]
        .as_array()
        .ok_or("params.users must be a list")?
        .iter()
        .map(|u| {
            u.as_str()
                .filter(|u| valid_name(u) && *u != "postgres")
                .ok_or_else(|| "params.users holds an invalid name".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let exists = lines(&admin(
        ctx,
        &format!("SELECT count(*) FROM pg_database WHERE datname = '{database}';\n"),
    )?) == ["1"];
    if exists {
        let blockers = admin(ctx, &blockers_sql(database))?;
        if lines(&blockers) != ["0"] {
            return Err(format!(
                "database.in_use: {} session(s) or dependencies use {database}",
                blockers.trim()
            ));
        }
    }
    let result = admin(ctx, &destroy_sql(database, &users, exists));
    if result.is_err() && exists {
        // A failed drop leaves the database open again (the batch closes it before dropping).
        let _ = admin(
            ctx,
            &format!("ALTER DATABASE \"{database}\" ALLOW_CONNECTIONS true;\n"),
        );
    }
    result?;
    Ok(json!({"database": database, "dropped": exists, "users": users}))
}

// ---- database_user.create ----

pub struct UserSpec<'a> {
    pub database: &'a str,
    pub owner: &'a str,
    pub user: &'a str,
    pub read_only: bool,
    pub replication: bool,
    pub known: bool,
}

/// Orbit's `DatabaseStatements::user` for PostgreSQL: the name check, the login and its exact
/// grants in one batch.
pub fn user_sql(u: &UserSpec, verifier: &str) -> String {
    let UserSpec {
        database,
        owner,
        user,
        ..
    } = *u;
    let foreign = format!(
        "SELECT FROM pg_authid WHERE rolname='{user}' AND rolpassword IS DISTINCT FROM '{verifier}'"
    );
    let guard = if u.known {
        String::new()
    } else {
        format!(
            "DO $orbit$ BEGIN IF EXISTS ({foreign}) THEN RAISE EXCEPTION 'database.name_conflict'; END IF; END $orbit$;\n"
        )
    };
    let attributes = format!(
        "LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE {} PASSWORD '{verifier}'",
        if u.replication {
            "REPLICATION"
        } else {
            "NOREPLICATION"
        }
    );
    // A replication login only reads (Orbit's `sql_user`).
    let (tables, sequences) = if u.read_only || u.replication {
        ("SELECT", "SELECT")
    } else {
        (
            "SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER",
            "USAGE, SELECT, UPDATE",
        )
    };
    format!(
        "{guard}DO $orbit$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname='{user}') THEN CREATE ROLE \"{user}\" {attributes}; ELSE ALTER ROLE \"{user}\" {attributes}; END IF; END $orbit$;\n\
         BEGIN;\nREVOKE ALL ON DATABASE \"{database}\" FROM \"{user}\";\nGRANT CONNECT ON DATABASE \"{database}\" TO \"{user}\";\nCOMMIT;\n\\connect {database}\n\
         BEGIN;\nREVOKE ALL ON SCHEMA public FROM \"{user}\";\nGRANT USAGE ON SCHEMA public TO \"{user}\";\n\
         REVOKE ALL ON ALL TABLES IN SCHEMA public FROM \"{user}\";\nREVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public REVOKE ALL ON TABLES FROM \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public REVOKE ALL ON SEQUENCES FROM \"{user}\";\n\
         GRANT {tables} ON ALL TABLES IN SCHEMA public TO \"{user}\";\nGRANT {sequences} ON ALL SEQUENCES IN SCHEMA public TO \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT {tables} ON TABLES TO \"{user}\";\n\
         ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT {sequences} ON SEQUENCES TO \"{user}\";\nCOMMIT;\n"
    )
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
    if spec.replication {
        // A replication login needs wal_level=logical; Orbit never changes server configuration.
        let wal = admin(ctx, "SHOW wal_level;\n")?;
        if wal.trim() != "logical" {
            return Err(format!(
                "database.wal_level: replication needs wal_level=logical, the server has {}",
                wal.trim()
            ));
        }
    }
    let stored = admin(
        ctx,
        &format!(
            "SELECT rolpassword FROM pg_authid WHERE rolname = '{}';\n",
            spec.user
        ),
    )?;
    let verifier = verifier_for(password, lines(&stored).first().copied())?;
    admin(ctx, &user_sql(&spec, &verifier))?;
    let check = as_login(
        ctx,
        spec.user,
        password,
        spec.database,
        "SELECT current_user;\nSELECT has_database_privilege(current_database(), 'CONNECT') AND has_schema_privilege('public', 'USAGE');\n",
    )?;
    if lines(&check) != [spec.user, "t"] {
        return Err(format!("the login check answered {:?}", check.trim()));
    }
    Ok(
        json!({"database": spec.database, "username": spec.user, "read_only": spec.read_only || spec.replication,
        "replication": spec.replication, "login_checked": true}),
    )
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

    #[test]
    fn create_sql_guards_names_and_never_holds_the_password() {
        let sql = create_sql("shop", "shop", "SCRAM-SHA-256$v", Some("C.UTF-8"));
        assert!(sql.starts_with("DO $orbit$ BEGIN IF EXISTS (SELECT datname FROM pg_database"));
        assert!(sql.contains("CREATE ROLE \"shop\" LOGIN NOSUPERUSER"));
        assert!(sql.contains("SELECT 'CREATE DATABASE \"shop\" OWNER \"shop\" TEMPLATE template0 ENCODING ''UTF8'' LOCALE_PROVIDER builtin BUILTIN_LOCALE ''C.UTF-8''' WHERE NOT EXISTS"));
        assert!(sql.contains("\\gexec\n"));
        assert!(sql.ends_with("GRANT ALL ON SCHEMA public TO \"shop\";\n"));
        assert!(!create_sql("shop", "shop", "v", None).contains("TEMPLATE"));
    }

    #[test]
    fn destroy_sql_drops_what_the_logins_own() {
        let sql = destroy_sql("shop", &["reader", "shop"], true);
        assert!(sql.starts_with("\\connect shop\n"));
        assert!(sql.contains("DROP OWNED BY \"reader\""));
        assert!(sql.contains(
            "\\connect postgres\nALTER DATABASE \"shop\" ALLOW_CONNECTIONS false;\nDROP DATABASE IF EXISTS \"shop\";\n"
        ));
        assert!(sql.ends_with("DROP ROLE IF EXISTS \"reader\";\nDROP ROLE IF EXISTS \"shop\";\n"));
        assert_eq!(
            destroy_sql("shop", &["shop"], false),
            "DROP ROLE IF EXISTS \"shop\";\n"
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
        let sql = user_sql(&spec, "V");
        assert!(sql.starts_with(
            "DO $orbit$ BEGIN IF EXISTS (SELECT FROM pg_authid WHERE rolname='reader'"
        ));
        assert!(sql.contains("NOREPLICATION PASSWORD 'V'"));
        assert!(sql.contains("GRANT SELECT ON ALL TABLES IN SCHEMA public TO \"reader\";"));
        let rw = user_sql(
            &UserSpec {
                read_only: false,
                known: true,
                ..spec
            },
            "V",
        );
        assert!(!rw.contains("pg_authid"));
        assert!(rw.contains(
            "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER ON TABLES"
        ));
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
        let sql = user_sql(&spec, "V");
        assert!(sql.contains("NOCREATEROLE REPLICATION PASSWORD"));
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
    /// `wal_level=logical` and reachable by `docker exec`. `ORBIT_TEST_PG_PREFIX` names the prefix:
    ///
    /// ```sh
    /// docker run -d --name omegatest-postgres -e POSTGRES_PASSWORD=x \\
    ///   -e POSTGRES_INITDB_ARGS='--auth-local=peer --auth-host=scram-sha-256' postgres:18 -c wal_level=logical
    /// ORBIT_TEST_PG_PREFIX=omegatest cargo test -p orbit-agent users_on_a_real_server -- --ignored
    /// ```
    #[test]
    #[ignore = "needs a PostgreSQL container; see the doc comment"]
    fn users_on_a_real_server() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.prefix = std::env::var("ORBIT_TEST_PG_PREFIX").expect("ORBIT_TEST_PG_PREFIX");
        let admin = |sql: &str| admin(&ctx, sql).unwrap();
        admin(
            "DROP DATABASE IF EXISTS shop;\nDROP ROLE IF EXISTS powersync;\nDROP ROLE IF EXISTS spaced;\n\
             DROP ROLE IF EXISTS retried;\nDROP ROLE IF EXISTS intruder;\nDROP ROLE IF EXISTS shop;\n",
        );
        create(
            &ctx,
            &json!({"database": "shop", "username": "shop", "password": "owner-pw"}),
        )
        .unwrap();
        as_login(
            &ctx,
            "shop",
            "owner-pw",
            "shop",
            "CREATE TABLE items (id serial PRIMARY KEY, name text);\nINSERT INTO items (name) VALUES ('a');\n",
        )
        .unwrap();
        let user = |name: &str, password: &str, extra: Value| {
            let mut params = json!({"database": "shop", "owner": "shop", "username": name, "password": password});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            user_create(&ctx, &params)
        };

        // A replication login reads but never writes, even without read_only.
        let out = user("powersync", "sync-pw", json!({"replication": true})).unwrap();
        assert_eq!(out["read_only"], true);
        assert_eq!(
            lines(
                &as_login(
                    &ctx,
                    "powersync",
                    "sync-pw",
                    "shop",
                    "SELECT count(*) FROM items;\n"
                )
                .unwrap()
            ),
            ["1"]
        );
        for write in [
            "INSERT INTO items (name) VALUES ('b');\n",
            "UPDATE items SET name = 'c';\n",
            "DELETE FROM items;\n",
            "TRUNCATE items;\n",
        ] {
            let err = as_login(&ctx, "powersync", "sync-pw", "shop", write).unwrap_err();
            assert!(err.contains("permission denied"), "{write}: {err}");
        }

        // Blanks around a password are part of it.
        user("spaced", " secret ", json!({})).unwrap();
        assert!(as_login(&ctx, "spaced", "secret", "shop", "SELECT 1;\n").is_err());

        // A create that stopped after the login was made (the Gateway recorded no user) succeeds on retry.
        let spec = UserSpec {
            database: "shop",
            owner: "shop",
            user: "retried",
            read_only: false,
            replication: false,
            known: false,
        };
        admin(&user_sql(&spec, &scram("retry-pw", &salt().unwrap())));
        user("retried", "retry-pw", json!({})).unwrap();
        user("retried", "retry-pw", json!({})).unwrap();

        // A login Orbit did not make keeps its name.
        admin("CREATE ROLE intruder LOGIN PASSWORD 'their-pw';\n");
        let err = user("intruder", "mine-pw", json!({})).unwrap_err();
        assert!(err.contains("database.name_conflict"), "{err}");
        let err = user("retried", "other-pw", json!({})).unwrap_err();
        assert!(err.contains("database.name_conflict"), "{err}");
        assert!(as_login(&ctx, "intruder", "their-pw", "postgres", "SELECT 1;\n").is_ok());
    }

    #[test]
    fn a_kept_volume_gets_the_new_admin_password_as_a_verifier_with_logging_off() {
        let verifier = scram("new-admin-pw", &[7u8; 16]);
        assert!(verifier_ok(&verifier));
        let sql = admin_password_sql(&verifier).unwrap();
        assert!(sql.starts_with("BEGIN;\n"));
        assert!(sql.ends_with("COMMIT;\n"));
        let alter = sql.find("ALTER ROLE postgres PASSWORD").unwrap();
        assert!(sql.find("SET LOCAL log_statement = 'none'").unwrap() < alter);
        assert!(sql.find("SET LOCAL log_min_messages = 'panic'").unwrap() < alter);
        assert!(sql.contains(&format!("PASSWORD '{verifier}'")));
        assert!(sql.contains(&format!("rolpassword = '{verifier}'")));
        assert!(!sql.contains("new-admin-pw"));
    }

    #[test]
    fn only_a_scram_verifier_reaches_the_sql() {
        let valid = scram("pw", &[1u8; 16]);
        for bad in [
            "plain password".to_owned(),
            valid.replace("4096", "4097"),
            format!("{valid}'"),
            format!("x'; DROP ROLE postgres; --{valid}"),
        ] {
            assert!(!verifier_ok(&bad), "{bad}");
            assert!(admin_password_sql(&bad).is_err(), "{bad}");
        }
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
    fn names_are_checked() {
        assert!(valid_name("shop_dev"));
        for bad in ["", "a-b", "a\"b", "a b", &"a".repeat(64)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
