//! The database actions on the node's PostgreSQL server (the database role's Docker container
//! `<prefix>-postgres`). The statements are Orbit's (`DatabaseStatements`): the agent runs them
//! as `postgres` over the container's socket, with SQL on stdin and passwords only as SCRAM
//! verifiers. Each login check runs as the new login over TCP, with its password on stdin.
//!
//! - `database_server.create`: the server container runs the pinned image on the node's private address and the
//!   Instance bridge, initialized with the Gateway's admin password, which then leaves the container.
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
    let mut salted = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, 4096, &mut salted);
    let hmac = |key: &[u8], msg: &[u8]| {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
        mac.update(msg);
        mac.finalize().into_bytes()
    };
    let client_key = hmac(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let server_key = hmac(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256$4096:{}${}:{}",
        B64.encode(salt),
        B64.encode(stored_key),
        B64.encode(server_key)
    )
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
    let script = "read -r PGPASSWORD && export PGPASSWORD && exec psql --no-psqlrc --host=127.0.0.1 \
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
/// once with the password, checked by an admin login over TCP, then made again without it and checked again. The
/// password reaches the node's tmpfs only while the first container is created. Answers the addresses, never the
/// password.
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
    let (tables, sequences) = if u.read_only {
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
    admin(ctx, &user_sql(&spec, &scram(password, &salt()?)))?;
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
        json!({"database": spec.database, "username": spec.user, "read_only": spec.read_only,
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
