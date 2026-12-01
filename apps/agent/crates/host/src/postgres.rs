//! `postgres.database.ensure`, `postgres.role.ensure` and `postgres.grant.ensure`: one `PostgreSQL` database, one role, or
//! one privilege set of one role on one database. The Gateway names the object and the session. The client is fixed here.
//!
//! The password is read from the file the order names and passed as `PGPASSWORD`. It is never an argument, and it is never
//! copied into a receipt, a result or a log line. Creating a role sets no password. An existing database is transferred
//! only when `expected_owner` names its current owner, and an existing role's rights change only when `expected_role`
//! names those rights.

use serde::Deserialize;

use crate::mysql::{
    absent_privileges, answer_lines, checked_session, encode_snapshot, identifier, load_snapshot,
    postgres_type, present_privileges, publish_snapshot, read_password, run_sql, Dumped, Shot,
    ShotColumn, ShotTable,
};
use crate::{parse, Failure, System};

const FAILED: &str = "postgres.ensure_failed";
const DIVERGED: &str = "postgres.not_converged";
const CONFLICT: &str = "postgres.name_conflict";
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
    /// Kept so an unknown field fails. The value is read from the raw input, so a JSON null is refused.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "deny_unknown_fields keeps the key; the value is read from the raw input"
    )]
    expected_owner: Option<String>,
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
    /// Kept so an unknown field fails. The value is read from the raw input, so a JSON null is refused.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "deny_unknown_fields keeps the key; the value is read from the raw input"
    )]
    expected_role: Option<String>,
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

/// Creates the named database owned by `owner`, transfers it when `expected_owner` names the current owner, or drops the
/// database. A database that already has another owner is left unchanged. A database that already holds the state answers
/// 0. A neighbor is not named. The owner is not created here.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.name_conflict`, `postgres.ensure_failed` or
/// `postgres.not_converged`.
pub fn postgres_database_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: DatabaseInput = parse(input)?;
    let database = name(&parsed.database, "database")?;
    let owner = owner(input, parsed.state)?;
    let expected = expected_owner(input, parsed.state)?;
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!("SELECT pg_catalog.pg_get_userbyid(datdba) FROM pg_catalog.pg_database WHERE datname = '{database}';\n");
    let held = read_owner(&args, &password, &query)?;
    match database_plan(held.as_deref(), owner.as_deref(), expected.as_deref()) {
        DatabasePlan::Ready => return Ok(0),
        DatabasePlan::Refuse => {
            return Err(Failure::new(CONFLICT, "the database has another owner"));
        }
        DatabasePlan::Create => {
            let Some(wanted) = owner.as_deref() else {
                return Err(Failure::new(CONFLICT, "the database has another owner"));
            };
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("CREATE DATABASE \"{database}\" OWNER \"{wanted}\";\n"),
                FAILED,
            )?;
        }
        DatabasePlan::Transfer => {
            let Some(wanted) = owner.as_deref() else {
                return Err(Failure::new(CONFLICT, "the database has another owner"));
            };
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("ALTER DATABASE \"{database}\" OWNER TO \"{wanted}\";\n"),
                FAILED,
            )?;
        }
        DatabasePlan::Drop => {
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

/// Creates a login role with no superuser, createdb, createrole or replication right, corrects those rights when
/// `expected_role` names the current rights, or drops the role. A role that already exists with other rights is left
/// unchanged. The statement sets no password. A role that already holds the state answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.name_conflict`, `postgres.ensure_failed` or
/// `postgres.not_converged`.
pub fn postgres_role_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: RoleInput = parse(input)?;
    let role = name(&parsed.role, "role")?;
    let expected = expected_role(input, parsed.state)?;
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!("SELECT rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolreplication FROM pg_catalog.pg_roles WHERE rolname = '{role}';\n");
    let held = read_role(&args, &password, &query)?;
    match role_plan(parsed.state, held.as_deref(), expected.as_deref()) {
        RolePlan::Ready => Ok(0),
        RolePlan::Refuse => Err(Failure::new(CONFLICT, "the role has other rights")),
        RolePlan::Create => {
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("CREATE ROLE \"{role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION;\n"),
                FAILED,
            )?;
            if read_role(&args, &password, &query)?.as_deref() != Some(ROLE) {
                return Err(Failure::new(DIVERGED, "the role read back differs"));
            }
            Ok(1)
        }
        RolePlan::Correct => {
            run_sql(
                "psql",
                "PGPASSWORD",
                &args,
                &password,
                &format!("ALTER ROLE \"{role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION;\n"),
                FAILED,
            )?;
            if read_role(&args, &password, &query)?.as_deref() != Some(ROLE) {
                return Err(Failure::new(DIVERGED, "the role read back differs"));
            }
            Ok(1)
        }
        RolePlan::Drop => {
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

/// The owner the database has now. Naming it authorizes a transfer to `owner`. Omitting it adopts only a missing database.
fn expected_owner(input: &serde_json::Value, state: Presence) -> Result<Option<String>, Failure> {
    match (state, input.get("expected_owner")) {
        (_, None) => Ok(None),
        (Presence::Absent, Some(_)) => {
            Err(crate::invalid("an absent database names no expected_owner"))
        }
        (Presence::Present, Some(serde_json::Value::String(name)))
            if identifier(name, MAX_NAME) =>
        {
            Ok(Some(name.clone()))
        }
        (Presence::Present, _) => Err(crate::invalid(
            "expected_owner is not one unquoted identifier",
        )),
    }
}

/// The five rights the role has now: login, superuser, createdb, createrole, replication, each `t` or `f`.
fn expected_role(input: &serde_json::Value, state: Presence) -> Result<Option<String>, Failure> {
    match (state, input.get("expected_role")) {
        (_, None) => Ok(None),
        (Presence::Absent, Some(_)) => {
            Err(crate::invalid("an absent role names no expected_role"))
        }
        (Presence::Present, Some(serde_json::Value::String(flags))) if role_flags(flags) => {
            Ok(Some(flags.clone()))
        }
        (Presence::Present, _) => Err(crate::invalid(
            "expected_role is not the current login, superuser, createdb, createrole and replication flags",
        )),
    }
}

fn role_flags(value: &str) -> bool {
    let parts: Vec<&str> = value.split('|').collect();
    parts.len() == 5 && parts.iter().all(|flag| *flag == "t" || *flag == "f")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DatabasePlan {
    Ready,
    Refuse,
    Create,
    Transfer,
    Drop,
}

fn database_plan(held: Option<&str>, owner: Option<&str>, expected: Option<&str>) -> DatabasePlan {
    match (held, owner, expected) {
        (Some(current), Some(wanted), _) if current == wanted => DatabasePlan::Ready,
        (None, None, _) => DatabasePlan::Ready,
        (None, Some(_), None) => DatabasePlan::Create,
        (Some(current), Some(wanted), Some(named)) if named == current && current != wanted => {
            DatabasePlan::Transfer
        }
        (Some(_), None, None) => DatabasePlan::Drop,
        _ => DatabasePlan::Refuse,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RolePlan {
    Ready,
    Refuse,
    Create,
    Correct,
    Drop,
}

fn role_plan(state: Presence, held: Option<&str>, expected: Option<&str>) -> RolePlan {
    match (state, held, expected) {
        (Presence::Present, Some(flags), _) if flags == ROLE => RolePlan::Ready,
        (Presence::Absent, None, _) => RolePlan::Ready,
        (Presence::Present, None, None) => RolePlan::Create,
        (Presence::Present, Some(flags), Some(named)) if named == flags && flags != ROLE => {
            RolePlan::Correct
        }
        (Presence::Absent, Some(_), None) => RolePlan::Drop,
        _ => RolePlan::Refuse,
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

const DUMP_FAILED: &str = "postgres.dump_failed";
const RESTORE_FAILED: &str = "postgres.restore_failed";
const DIGEST_MISMATCH: &str = "postgres.digest_mismatch";
const ARTIFACT_CORRUPT: &str = "postgres.artifact_corrupt";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    database: String,
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    database: String,
    path: String,
    sha256: String,
}

/// Writes one snapshot of one database. The client runs only the fixed reads below. A file that already holds the same
/// bytes answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.dump_failed`.
pub fn postgres_dump(_system: &impl System, input: &serde_json::Value) -> Result<Dumped, Failure> {
    let parsed: DumpInput = parse(input)?;
    let (args, password, _database) = connect_database(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
        &parsed.database,
    )?;
    let shot = read_shot(&args, &password, DUMP_FAILED)?;
    let bytes = encode_snapshot(&shot, MAX_NAME, postgres_type)
        .map_err(|()| Failure::new(DUMP_FAILED, "the snapshot cannot be written"))?;
    publish_snapshot(&parsed.path, &bytes, DUMP_FAILED)
}

/// Replaces the named database's base tables with the snapshot. The digest and the file are checked before a client runs.
/// A database that already holds the snapshot answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.digest_mismatch`, `postgres.artifact_corrupt`,
/// `postgres.restore_failed` or `postgres.not_converged`.
pub fn postgres_restore(_system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let parsed: RestoreInput = parse(input)?;
    let shot = load_snapshot(
        &parsed.path,
        &parsed.sha256,
        MAX_NAME,
        postgres_type,
        ARTIFACT_CORRUPT,
        DIGEST_MISMATCH,
    )?;
    let (args, password, _database) = connect_database(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
        &parsed.database,
    )?;
    let current = read_shot(&args, &password, RESTORE_FAILED)?;
    if current == shot {
        return Ok(0);
    }
    apply_shot(&args, &password, &current, &shot)?;
    if read_shot(&args, &password, RESTORE_FAILED)? != shot {
        return Err(Failure::new(
            "postgres.not_converged",
            "the database did not hold the snapshot",
        ));
    }
    Ok(1)
}

fn connect_database(
    host: &str,
    port: u16,
    user: &str,
    password_file: &str,
    catalog: &str,
    database: &str,
) -> Result<(Vec<String>, String, String), Failure> {
    checked_session(host, port, user, catalog, MAX_NAME)?;
    let database = name(database, "database")?;
    let password = read_password(password_file, PASSWORD)?;
    Ok((psql_args(host, port, user, &database), password, database))
}

fn read_shot(args: &[String], password: &str, code: &'static str) -> Result<Shot, Failure> {
    let sql = "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name";
    let mut tables = Vec::new();
    for table in query(args, password, sql, code)? {
        if !identifier(&table, MAX_NAME) {
            return Err(Failure::new(code, "the client answer cannot be read"));
        }
        let columns = read_columns(args, password, &table, code)?;
        let rows = read_rows(args, password, &table, &columns, code)?;
        tables.push(ShotTable {
            name: table,
            columns,
            rows,
        });
    }
    Ok(Shot { tables })
}

fn read_columns(
    args: &[String],
    password: &str,
    table: &str,
    code: &'static str,
) -> Result<Vec<ShotColumn>, Failure> {
    let sql = format!("SELECT column_name || chr(9) || data_type FROM information_schema.columns WHERE table_schema = 'public' AND table_name = '{table}' ORDER BY ordinal_position");
    let mut columns = Vec::new();
    for line in query(args, password, &sql, code)? {
        let Some((name, kind)) = line.split_once('\t') else {
            return Err(Failure::new(code, "the client answer cannot be read"));
        };
        if !identifier(name, MAX_NAME) || !postgres_type(kind) {
            return Err(Failure::new(code, "the client answer cannot be read"));
        }
        columns.push(ShotColumn {
            name: name.to_owned(),
            kind: kind.to_owned(),
        });
    }
    if columns.is_empty() {
        return Err(Failure::new(code, "the client answer cannot be read"));
    }
    Ok(columns)
}

fn read_rows(
    args: &[String],
    password: &str,
    table: &str,
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Vec<Vec<Option<String>>>, Failure> {
    let fields = columns
        .iter()
        .map(|column| format!("CASE WHEN \"{0}\" IS NULL THEN '\\N' ELSE encode(convert_to(\"{0}\"::text, 'UTF8'), 'hex') END", column.name))
        .collect::<Vec<_>>()
        .join(" || chr(9) || ");
    let order = columns
        .iter()
        .map(|column| format!("\"{}\"::text", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {fields} FROM \"{table}\" ORDER BY {order}");
    let mut rows = Vec::new();
    for line in query(args, password, &sql, code)? {
        let mut values = Vec::new();
        for field in line.split('\t') {
            values.push(
                crate::mysql::normalize_field(field)
                    .map_err(|()| Failure::new(code, "the client answer cannot be read"))?,
            );
        }
        if values.len() != columns.len() {
            return Err(Failure::new(code, "the client answer cannot be read"));
        }
        rows.push(values);
    }
    Ok(rows)
}

fn apply_shot(args: &[String], password: &str, current: &Shot, shot: &Shot) -> Result<(), Failure> {
    for table in &current.tables {
        if !shot.tables.iter().any(|kept| kept.name == table.name) {
            query(
                args,
                password,
                &format!("DROP TABLE \"{}\"", table.name),
                RESTORE_FAILED,
            )?;
        }
    }
    for table in &shot.tables {
        let defs = table
            .columns
            .iter()
            .map(|column| format!("\"{}\" {}", column.name, column.kind))
            .collect::<Vec<_>>()
            .join(", ");
        query(
            args,
            password,
            &format!("CREATE TABLE IF NOT EXISTS \"{}\" ({defs})", table.name),
            RESTORE_FAILED,
        )?;
        query(
            args,
            password,
            &format!("DELETE FROM \"{}\"", table.name),
            RESTORE_FAILED,
        )?;
        if table.rows.is_empty() {
            continue;
        }
        let names = table
            .columns
            .iter()
            .map(|column| format!("\"{}\"", column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let values = table
            .rows
            .iter()
            .map(|row| {
                let fields = row
                    .iter()
                    .map(|value| postgres_literal(value.as_ref()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({fields})")
            })
            .collect::<Vec<_>>()
            .join(", ");
        query(
            args,
            password,
            &format!("INSERT INTO \"{}\" ({names}) VALUES {values}", table.name),
            RESTORE_FAILED,
        )?;
    }
    Ok(())
}

fn postgres_literal(value: Option<&String>) -> String {
    match value {
        None => "NULL".to_owned(),
        Some(text) => format!(
            "convert_from(decode('{}', 'hex'), 'UTF8')",
            crate::mysql::hex_encode(text)
        ),
    }
}

fn query(
    args: &[String],
    password: &str,
    sql: &str,
    code: &'static str,
) -> Result<Vec<String>, Failure> {
    answer_lines(
        &run_sql(
            "psql",
            "PGPASSWORD",
            args,
            password,
            &format!("{sql};\n"),
            code,
        )?,
        code,
    )
}
