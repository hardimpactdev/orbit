//! `postgres.database.ensure`, `postgres.role.ensure` and `postgres.grant.ensure`: one `PostgreSQL` database, one role, or
//! one privilege set of one role on one database. The Gateway names the object and the session. The client is fixed here.
//!
//! The password is read from the file the order names and passed as `PGPASSWORD`. It is never an argument, and it is never
//! copied into a receipt, a result or a log line. Creating a role sets no password.

use serde::Deserialize;

use crate::mysql::{
    absent_privileges, checked_session, identifier, present_privileges, read_password, run_sql,
};
use crate::{parse, Failure, System};

const FAILED: &str = "postgres.ensure_failed";
const DIVERGED: &str = "postgres.not_converged";
const PASSWORD: &str = "postgres.password_unreadable";
/// A `PostgreSQL` identifier holds at most 63 bytes (`NAMEDATALEN` minus one).
const MAX_NAME: usize = 63;
/// `rolcanlogin`, then the four rights a managed role does not hold.
const ROLE: &str = "t|f|f|f|f";
const GRANT_PRIVILEGES: &[&str] = &["CONNECT", "CREATE", "TEMPORARY"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Presence {
    Present,
    Absent,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DatabaseInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    database: String,
    state: Presence,
    /// Kept so an unknown field fails. The value is read from the raw input, so a JSON null is refused.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "deny_unknown_fields keeps the key; the value is read from the raw input"
    )]
    owner: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    role: String,
    state: Presence,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    database: String,
    role: String,
    state: Presence,
    /// Kept so an unknown field fails. The value is read from the raw input, so a JSON null is refused.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "deny_unknown_fields keeps the key; the value is read from the raw input"
    )]
    privileges: Option<Vec<String>>,
}

/// Creates the named database owned by `owner`, changes the owner when it differs, or drops the database. A database
/// that already holds the state answers 0. A neighbor is not named. The owner is not created here.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.ensure_failed` or `postgres.not_converged`.
pub fn postgres_database_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: DatabaseInput = parse(input)?;
    let database = name(&parsed.database, "database")?;
    let owner = owner(input, parsed.state)?;
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!("SELECT pg_catalog.pg_get_userbyid(datdba) FROM pg_catalog.pg_database WHERE datname = '{database}';\n");
    let held = read_owner(&args, &password, &query)?;
    match (&held, &owner) {
        (Some(current), Some(wanted)) if current == wanted => return Ok(0),
        (None, None) => return Ok(0),
        (None, Some(wanted)) => {
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("CREATE DATABASE \"{database}\" OWNER \"{wanted}\";\n"),
                FAILED,
            )?;
        }
        (Some(_), Some(wanted)) => {
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("ALTER DATABASE \"{database}\" OWNER TO \"{wanted}\";\n"),
                FAILED,
            )?;
        }
        (Some(_), None) => {
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("DROP DATABASE \"{database}\";\n"),
                FAILED,
            )?;
        }
    }
    if read_owner(&args, &password, &query)? != owner {
        return Err(Failure::new(DIVERGED, "the database read back differs"));
    }
    Ok(1)
}

/// Creates a login role with no superuser, createdb, createrole or replication right, corrects those rights, or drops
/// the role. The statement sets no password. A role that already holds the state answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.ensure_failed` or `postgres.not_converged`.
pub fn postgres_role_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: RoleInput = parse(input)?;
    let role = name(&parsed.role, "role")?;
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!("SELECT rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolreplication FROM pg_catalog.pg_roles WHERE rolname = '{role}';\n");
    let held = read_role(&args, &password, &query)?;
    match parsed.state {
        Presence::Present if held.as_deref() == Some(ROLE) => Ok(0),
        Presence::Absent if held.is_none() => Ok(0),
        Presence::Present => {
            let statement = if held.is_none() {
                format!("CREATE ROLE \"{role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION;\n")
            } else {
                format!("ALTER ROLE \"{role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION;\n")
            };
            run_sql("psql", "PGPASSWORD", &args, &password, &statement, FAILED)?;
            if read_role(&args, &password, &query)?.as_deref() != Some(ROLE) {
                return Err(Failure::new(DIVERGED, "the role read back differs"));
            }
            Ok(1)
        }
        Presence::Absent => {
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("DROP ROLE \"{role}\";\n"),
                FAILED,
            )?;
            if read_role(&args, &password, &query)?.is_some() {
                return Err(Failure::new(DIVERGED, "the role read back differs"));
            }
            Ok(1)
        }
    }
}

/// Grants the named database privileges to one role, or revokes `CONNECT`, `CREATE` and `TEMPORARY`. The read compares
/// the explicit grants with the named set and changes only the difference. A repeat answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.ensure_failed` or `postgres.not_converged`.
pub fn postgres_grant_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: GrantInput = parse(input)?;
    let database = name(&parsed.database, "database")?;
    let role = name(&parsed.role, "role")?;
    let wanted = match parsed.state {
        Presence::Present => present_privileges(input, GRANT_PRIVILEGES)?,
        Presence::Absent => absent_privileges(input)?,
    };
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!(
        "SELECT privilege_type FROM pg_catalog.pg_database AS d CROSS JOIN LATERAL aclexplode(d.datacl) AS x JOIN pg_catalog.pg_roles AS r ON r.oid = x.grantee WHERE d.datname = '{database}' AND r.rolname = '{role}' ORDER BY privilege_type;\n"
    );
    let held = read_grant(&args, &password, &query)?;
    if held == wanted {
        return Ok(0);
    }
    apply_grant(&args, &password, &database, &role, &held, &wanted)?;
    if read_grant(&args, &password, &query)? != wanted {
        return Err(Failure::new(DIVERGED, "the grant read back differs"));
    }
    Ok(1)
}

fn owner(input: &serde_json::Value, state: Presence) -> Result<Option<String>, Failure> {
    match (state, input.get("owner")) {
        (Presence::Absent, None) => Ok(None),
        (Presence::Absent, Some(_)) => Err(crate::invalid("an absent database names no owner")),
        (Presence::Present, Some(serde_json::Value::String(name)))
            if identifier(name, MAX_NAME) =>
        {
            Ok(Some(name.clone()))
        }
        (Presence::Present, _) => Err(crate::invalid("owner is not one unquoted identifier")),
    }
}

fn open(
    host: &str,
    port: u16,
    user: &str,
    password_file: &str,
    catalog: &str,
) -> Result<(Vec<String>, String), Failure> {
    checked_session(host, port, user, catalog, MAX_NAME)?;
    let password = read_password(password_file, PASSWORD)?;
    Ok((psql_args(host, port, user, catalog), password))
}

fn psql_args(host: &str, port: u16, user: &str, catalog: &str) -> Vec<String> {
    vec![
        "--no-psqlrc".to_owned(),
        "--host".to_owned(),
        host.to_owned(),
        "--port".to_owned(),
        port.to_string(),
        "--username".to_owned(),
        user.to_owned(),
        "--dbname".to_owned(),
        catalog.to_owned(),
        "--no-align".to_owned(),
        "--tuples-only".to_owned(),
        "--quiet".to_owned(),
        "--set=ON_ERROR_STOP=1".to_owned(),
    ]
}

fn name(value: &str, label: &str) -> Result<String, Failure> {
    if identifier(value, MAX_NAME) {
        Ok(value.to_owned())
    } else {
        Err(crate::invalid(&format!(
            "{label} is not one unquoted identifier"
        )))
    }
}

fn read_owner(args: &[String], password: &str, query: &str) -> Result<Option<String>, Failure> {
    match rows(&run_sql(
        "psql",
        "PGPASSWORD",
        args,
        password,
        query,
        FAILED,
    )?)?
    .as_slice()
    {
        [] => Ok(None),
        [owner] if identifier(owner, MAX_NAME) => Ok(Some((*owner).to_owned())),
        _ => Err(Failure::new(FAILED, "the database read cannot be read")),
    }
}

fn read_role(args: &[String], password: &str, query: &str) -> Result<Option<String>, Failure> {
    match rows(&run_sql(
        "psql",
        "PGPASSWORD",
        args,
        password,
        query,
        FAILED,
    )?)?
    .as_slice()
    {
        [] => Ok(None),
        [flags]
            if flags.split('|').all(|flag| flag == "t" || flag == "f")
                && flags.matches('|').count() == 4 =>
        {
            Ok(Some((*flags).to_owned()))
        }
        _ => Err(Failure::new(FAILED, "the role read cannot be read")),
    }
}

fn read_grant(args: &[String], password: &str, query: &str) -> Result<Vec<String>, Failure> {
    let mut held = Vec::new();
    for privilege in rows(&run_sql(
        "psql",
        "PGPASSWORD",
        args,
        password,
        query,
        FAILED,
    )?)? {
        if !GRANT_PRIVILEGES.contains(&privilege)
            || held.iter().any(|named: &String| named == privilege)
        {
            return Err(Failure::new(FAILED, "the grant read cannot be read"));
        }
        held.push(privilege.to_owned());
    }
    held.sort_by_key(|privilege| {
        GRANT_PRIVILEGES
            .iter()
            .position(|item| item == privilege)
            .unwrap_or(usize::MAX)
    });
    Ok(held)
}

fn apply_grant(
    args: &[String],
    password: &str,
    database: &str,
    role: &str,
    held: &[String],
    wanted: &[String],
) -> Result<(), Failure> {
    let revoke: Vec<&str> = held
        .iter()
        .filter(|privilege| !wanted.iter().any(|named| named == *privilege))
        .map(String::as_str)
        .collect();
    let grant: Vec<&str> = wanted
        .iter()
        .filter(|privilege| !held.iter().any(|named| named == *privilege))
        .map(String::as_str)
        .collect();
    if !revoke.is_empty() {
        let statement = format!(
            "REVOKE {} ON DATABASE \"{database}\" FROM \"{role}\";\n",
            revoke.join(", ")
        );
        run_sql("psql", "PGPASSWORD", args, password, &statement, FAILED)?;
    }
    if !grant.is_empty() {
        let statement = format!(
            "GRANT {} ON DATABASE \"{database}\" TO \"{role}\";\n",
            grant.join(", ")
        );
        run_sql("psql", "PGPASSWORD", args, password, &statement, FAILED)?;
    }
    Ok(())
}

fn rows(text: &str) -> Result<Vec<&str>, Failure> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<&str> = text.split('\n').collect();
    if rows.iter().any(|row| row.is_empty()) {
        Err(Failure::new(FAILED, "the client answer cannot be read"))
    } else {
        Ok(rows)
    }
}
