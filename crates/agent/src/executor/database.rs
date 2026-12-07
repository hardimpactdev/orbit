//! The database actions on the node's PostgreSQL server (the database role's Docker container
//! `<prefix>-postgres`). The statements are Orbit's (`DatabaseStatements`): the agent runs them
//! as `postgres` over the container's socket, with SQL on stdin and passwords only as SCRAM
//! verifiers. Each login check runs as the new login over TCP, with its password on stdin.
//!
//! - `database_server.create`: the server container runs the pinned image on the node's private address and the
//!   Instance bridge, initialized with the Gateway's admin password, which then leaves the container.
//! - `database.create`: the owner login, tagged with the create's attempt, and its database, owned by it, closed to
//!   PUBLIC. Any login or database of the name that the attempt did not make is `database.name_conflict`.
//! - `database.destroy` ([`destroy`]): only what Orbit provably made goes, the database closed to new sessions first.
//! - `database_user.create`: a login with exact grants on one database, or an update of it.
//! - `database_server.destroy`: the server container goes; its data volume stays (Orbit's
//!   `operation-database-server-destroy` workflow).
//! - `database.import` and `database.import_read` ([`import`]), `database.read` and `database.write` ([`read`]): one
//!   sqlx session as the connection's own login.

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

use super::{
    Context, process,
    roles::{access, database, pins},
};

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

/// The admin password goes into an env file, a psql login and a SCRAM verifier: 1 to 1024 printable ASCII characters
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
    let stdin = zeroize::Zeroizing::new(format!("{password}\n{sql}"));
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

/// Params `{driver: "pgsql", slug, tag, port, address, password}`: `slug` names the server's data volume, `address` is
/// the node's private IPv4 address, `password` the admin password the Gateway keeps encrypted. Runs the server as
/// Orbit's `database_server.create` does ([`database::run_server`]): published on `address` and, when the node has it,
/// the Instance bridge's address. An empty volume is initialized by one start with the password, which then leaves the
/// container; the admin password is then set over the socket's peer auth, as a SCRAM verifier, so a volume that already
/// holds data takes it too; an admin login over TCP checks it. The password reaches the node's tmpfs only while the
/// first container is created. Answers the addresses, never the password.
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
    let mut binds = vec![address];
    binds.extend(bridge.filter(|b| *b != address));
    let server = database::server(s, slug);
    let set_password = || {
        let statement = format!(
            "ALTER ROLE postgres PASSWORD '{}';\n",
            scram(password, &salt()?)
        );
        // psql may echo the statement in its error, so its output stays out of the error.
        admin(ctx, &statement).map(drop).map_err(|_| {
            "database.server_password_failed: the admin password could not be set".to_owned()
        })
    };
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

/// Params `{driver: "pgsql", slug}`. Removes the server container and checks it is gone. A container that is already
/// gone counts as removed. The server's data volume stays, so a server made again under the slug finds its data.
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
        json!({"container": container, "removed": present, "volume": database::volume(s, slug), "backend": "absent"}),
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

/// The guard and statements that create the owner login and its database (Orbit's `database_owner_create` and
/// `database_schema_create` for PostgreSQL). A login of the name is this create's only when it carries this attempt's
/// tag and holds no elevated attribute; a database of the name only when that login holds it. Anything else is
/// `database.name_conflict` and nothing changes: the server's own logins and databases are never taken over. A new
/// owner is made closed, tagged, then given its password and opened, in one transaction with the checks.
pub fn create_sql(
    database: &str,
    user: &str,
    verifier: &str,
    locale: Option<&str>,
    attempt: &str,
) -> String {
    let locale = locale
        .map(|l| {
            format!(
                " TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE '{l}'"
            )
        })
        .unwrap_or_default();
    let statement =
        format!("CREATE DATABASE \"{database}\" OWNER \"{user}\"{locale}").replace('\'', "''");
    format!(
        "DO $orbit$ DECLARE r record; BEGIN\n\
         SELECT shobj_description(oid, 'pg_authid') AS tag, rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls AS elevated \
         INTO r FROM pg_catalog.pg_authid WHERE rolname = '{user}';\n\
         IF NOT FOUND THEN\n\
         CREATE ROLE \"{user}\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;\n\
         COMMENT ON ROLE \"{user}\" IS '{attempt}';\n\
         ELSIF r.tag IS DISTINCT FROM '{attempt}' OR r.elevated THEN RAISE EXCEPTION 'database.name_conflict';\n\
         END IF;\n\
         IF EXISTS (SELECT FROM pg_catalog.pg_database WHERE datname = '{database}' AND pg_get_userbyid(datdba) <> '{user}') THEN \
         RAISE EXCEPTION 'database.name_conflict'; END IF;\n\
         ALTER ROLE \"{user}\" LOGIN PASSWORD '{verifier}';\n\
         END $orbit$;\n\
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
    admin(
        ctx,
        &create_sql(database, user, &scram(password, &salt()?), locale, attempt),
    )
    .map_err(|e| {
        if e.contains("database.name_conflict") {
            format!(
                "database.name_conflict: the server already holds a login or database named {database} or {user} that Orbit did not make"
            )
        } else {
            e
        }
    })?;
    let who = as_login(ctx, user, password, database, "SELECT current_user;\n")?;
    if lines(&who) != [user] {
        return Err(format!("the login check answered {:?}", who.trim()));
    }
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
    if !session::valid_password(password) {
        return Err(session::PASSWORD_ERROR.into());
    }
    if spec.replication {
        // A replication login needs wal_level=logical; Orbit never changes server configuration.
        logical_wal(admin(ctx, "SHOW wal_level;\n")?.trim())?;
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

    pub(super) const ATTEMPT: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn create_sql_makes_a_tagged_owner_and_refuses_any_other_holder() {
        let sql = create_sql("shop", "shop", "SCRAM-SHA-256$v", Some("C.UTF-8"), ATTEMPT);
        assert!(sql.starts_with("DO $orbit$ DECLARE r record; BEGIN\n"));
        assert!(sql.contains(
            "CREATE ROLE \"shop\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;\n\
             COMMENT ON ROLE \"shop\" IS '0123456789abcdef0123456789abcdef';"
        ));
        // An existing login gets a password only when this attempt tagged it.
        assert!(sql.contains(
            "ELSIF r.tag IS DISTINCT FROM '0123456789abcdef0123456789abcdef' OR r.elevated THEN RAISE EXCEPTION 'database.name_conflict';"
        ));
        assert!(sql.contains("rolbypassrls AS elevated"));
        assert!(!sql.contains("ELSE ALTER ROLE"));
        assert!(sql.contains(
            "pg_get_userbyid(datdba) <> 'shop') THEN RAISE EXCEPTION 'database.name_conflict'"
        ));
        assert!(sql.contains("SELECT 'CREATE DATABASE \"shop\" OWNER \"shop\" TEMPLATE template0 ENCODING ''UTF8'' LOCALE_PROVIDER builtin BUILTIN_LOCALE ''C.UTF-8''' WHERE NOT EXISTS"));
        assert!(sql.contains("\\gexec\n"));
        assert!(sql.ends_with("GRANT ALL ON SCHEMA public TO \"shop\";\n"));
        assert!(!create_sql("shop", "shop", "v", None, ATTEMPT).contains("TEMPLATE"));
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
    fn server_destroy_is_for_the_pgsql_server() {
        let ctx = crate::executor::tests::ctx();
        assert_eq!(
            server_destroy(&ctx, &json!({"driver": "mysql"})),
            Err("params.driver must be pgsql".into())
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
            process::run(
                &[
                    "docker",
                    "container",
                    "inspect",
                    "--format",
                    "{{json .Config.Env}}",
                    &container,
                ],
                b"",
                &[],
            )
            .unwrap()
            .contains("POSTGRES_PASSWORD")
        };

        // A new server on an empty volume.
        let first = create("first-proof-password").unwrap();
        eprintln!("new server: {first}");
        assert!(!carries_password());
        admin(
            &ctx,
            "CREATE TABLE kept (x int); INSERT INTO kept VALUES (7);\n",
        )
        .unwrap();

        // Destroyed and made again under its slug with a new password: the data stays, the new password logs in.
        eprintln!("destroy: {}", destroy().unwrap());
        let again = create("second-proof-password").unwrap();
        eprintln!("made again on its data: {again}");
        assert_eq!(admin(&ctx, "SELECT x FROM kept;\n").unwrap().trim(), "7");
        assert!(!carries_password());

        // A create that stopped right after it made the first-start container, then its retry.
        destroy().unwrap();
        let server = database::server(&ctx.roles, "proof");
        let ip: std::net::Ipv4Addr = address.parse().unwrap();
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
        assert_eq!(admin(&ctx, "SELECT x FROM kept;\n").unwrap().trim(), "7");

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
            !wire.contains("\"password\""),
            "wire order exposed password key"
        );

        let opened = order.open("db-node", &key).unwrap();
        assert_eq!(opened["password"], owner_password);
        let verifier = scram(opened["password"].as_str().unwrap(), &salt().unwrap());
        let sql = create_sql(
            opened["database"].as_str().unwrap(),
            opened["username"].as_str().unwrap(),
            &verifier,
            opened["locale"].as_str(),
            opened["attempt"].as_str().unwrap(),
        );
        assert!(
            !sql.contains(owner_password),
            "SQL leaked plaintext password"
        );
        assert!(sql.contains("SCRAM-SHA-256$4096:"));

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
    }
}
