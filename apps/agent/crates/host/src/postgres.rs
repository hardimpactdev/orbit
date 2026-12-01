//! `postgres.database.ensure`, `postgres.role.ensure` and `postgres.grant.ensure`: one `PostgreSQL` database, one role, or
//! one privilege set of one role on one database. The Gateway names the object and the session. The client is fixed here.
//!
//! The password is read from the file the order names and passed as `PGPASSWORD`. It is never an argument, and it is never
//! copied into a receipt, a result or a log line. Creating a role sets no password. An existing database is transferred
//! only when `expected_owner` names its current owner, and an existing role's rights change only when `expected_role`
//! names those rights.

use serde::Deserialize;

use crate::mysql::{
    absent_privileges, checked_session, identifier, present_privileges, read_password, run_sql,
};
use crate::snapshot::{
    checked_slug, encode_snapshot, hex_encode, load_snapshot, parse_flagged_row, postgres_type,
    publish_snapshot, too_many_rows, too_many_tables, unreadable, Client, Dumped, Origin, Shot,
    ShotColumn, ShotTable, SnapshotCodes, MAX_COLUMNS, MAX_ROWS, MAX_TABLES, SCHEMA_UNSUPPORTED,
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
const ENGINE_MISMATCH: &str = "postgres.engine_mismatch";
const SOURCE_MISMATCH: &str = "postgres.source_mismatch";
const SCHEMA: &str = "postgres.schema_unsupported";
/// The only schema a snapshot reads or writes.
const SCHEMA_NAME: &str = "public";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    server: String,
    connection: String,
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
    server: String,
    connection: String,
    database: String,
    source: String,
    path: String,
    sha256: String,
}

struct Live {
    names: Vec<String>,
    shot: Option<Shot>,
}

/// Writes one snapshot of one database. One client reads every admitted table inside one consistent snapshot. A file that
/// already holds the same bytes at mode `0600` answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.schema_unsupported`, `postgres.dump_failed`.
pub fn postgres_dump(_system: &impl System, input: &serde_json::Value) -> Result<Dumped, Failure> {
    let parsed: DumpInput = parse(input)?;
    let server = checked_slug(&parsed.server, "server")?;
    let connection = checked_slug(&parsed.connection, "connection")?;
    let (args, password, database) = connect(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
        &parsed.database,
    )?;
    let mut client = Client::open("psql", "PGPASSWORD", &args, &password, DUMP_FAILED)?;
    let live = read_live(&mut client, DUMP_FAILED)?;
    client.close()?;
    let Some(shot) = live.shot else {
        return Err(Failure::new(SCHEMA, SCHEMA_UNSUPPORTED));
    };
    let bytes = encode_snapshot(
        &Origin {
            engine: "postgres",
            server: &server,
            connection: &connection,
            database: &database,
        },
        &shot,
        MAX_NAME,
        postgres_type,
    )
    .map_err(|()| Failure::new(DUMP_FAILED, "the snapshot cannot be written"))?;
    publish_snapshot(&parsed.path, &bytes, DUMP_FAILED)
}

/// Replaces the named database's base tables in schema `public` with the snapshot. The digest, the engine, the server, the
/// connection and the source are checked before a client runs. The load, the check and the swap are one transaction. A
/// database that already holds the snapshot answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.digest_mismatch`, `postgres.artifact_corrupt`,
/// `postgres.engine_mismatch`, `postgres.source_mismatch`, `postgres.restore_failed` or `postgres.not_converged`.
pub fn postgres_restore(_system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let parsed: RestoreInput = parse(input)?;
    let server = checked_slug(&parsed.server, "server")?;
    let connection = checked_slug(&parsed.connection, "connection")?;
    let source = name(&parsed.source, "source")?;
    let shot = load_snapshot(
        &parsed.path,
        &parsed.sha256,
        &Origin {
            engine: "postgres",
            server: &server,
            connection: &connection,
            database: &source,
        },
        MAX_NAME,
        postgres_type,
        SnapshotCodes {
            corrupt: ARTIFACT_CORRUPT,
            digest: DIGEST_MISMATCH,
            engine: ENGINE_MISMATCH,
            source: SOURCE_MISMATCH,
        },
    )?;
    let (args, password, _database) = connect(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
        &parsed.database,
    )?;
    let mut client = Client::open("psql", "PGPASSWORD", &args, &password, RESTORE_FAILED)?;
    let live = read_live(&mut client, RESTORE_FAILED)?;
    client.close()?;
    if live.shot.as_ref() == Some(&shot) {
        return Ok(0);
    }
    let staging = fresh_names(&live.names, shot.tables.len(), RESTORE_FAILED)?;
    let mut client = Client::open("psql", "PGPASSWORD", &args, &password, RESTORE_FAILED)?;
    let applied = apply_postgres(&mut client, &live.names, &staging, &shot);
    if let Err(failure) = applied {
        let _ = client.exec("ROLLBACK");
        drop(client);
        return Err(failure);
    }
    client.close()?;
    let mut client = Client::open("psql", "PGPASSWORD", &args, &password, RESTORE_FAILED)?;
    let after = read_live(&mut client, RESTORE_FAILED)?;
    client.close()?;
    if after.shot.as_ref() != Some(&shot) {
        return Err(Failure::new(
            "postgres.not_converged",
            "the database did not hold the snapshot",
        ));
    }
    Ok(1)
}

fn connect(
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
    Ok((
        snapshot_args(host, port, user, &database),
        password,
        database,
    ))
}

fn snapshot_args(host: &str, port: u16, user: &str, database: &str) -> Vec<String> {
    let mut args = psql_args(host, port, user, database);
    args.push("--field-separator=\t".to_owned());
    args.push("--set=VERBOSITY=verbose".to_owned());
    args
}

fn read_live(client: &mut Client, code: &'static str) -> Result<Live, Failure> {
    client.exec("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    let listed = client.exec("SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name")?;
    if listed.len() > MAX_TABLES {
        return Err(too_many_tables(code));
    }
    let mut names = Vec::new();
    let mut tables = Vec::new();
    let mut admitted = true;
    let mut previous = String::new();
    for row in listed {
        let name = table_name(&row, code)?;
        if name.as_str() <= previous.as_str() {
            return Err(unreadable(code));
        }
        previous.clone_from(&name);
        names.push(name.clone());
        if !admitted {
            continue;
        }
        match read_table(client, &name, code)? {
            Some(table) => tables.push(table),
            None => admitted = false,
        }
    }
    client.exec("COMMIT")?;
    Ok(Live {
        names,
        shot: admitted.then_some(Shot { tables }),
    })
}

fn table_name(row: &[String], code: &'static str) -> Result<String, Failure> {
    let [name] = row else {
        return Err(unreadable(code));
    };
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    Ok(name.clone())
}

fn read_table(
    client: &mut Client,
    table: &str,
    code: &'static str,
) -> Result<Option<ShotTable>, Failure> {
    if !zero(
        client,
        &format!("SELECT COUNT(*) FROM information_schema.table_constraints WHERE table_schema = 'public' AND table_name = '{table}'"),
        code,
    )? || !zero(
        client,
        &format!("SELECT COUNT(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relname = '{table}'"),
        code,
    )? {
        return Ok(None);
    }
    let described = client.exec(&format!("SELECT column_name, data_type, is_nullable, CASE WHEN column_default IS NULL THEN 'NULL' ELSE column_default END, is_identity, COALESCE(character_maximum_length::text, ''), COALESCE(numeric_precision::text, ''), COALESCE(numeric_scale::text, ''), COALESCE(datetime_precision::text, ''), COALESCE(is_generated, 'NEVER'), COALESCE(domain_name, '') FROM information_schema.columns WHERE table_schema = 'public' AND table_name = '{table}' ORDER BY ordinal_position"))?;
    if described.is_empty() || described.len() > MAX_COLUMNS {
        return Err(unreadable(code));
    }
    let mut columns = Vec::new();
    for row in &described {
        match admit_column(row, &columns, code)? {
            Some(column) => columns.push(column),
            None => return Ok(None),
        }
    }
    let rows = read_rows(client, table, &columns, code)?;
    Ok(Some(ShotTable {
        name: table.to_owned(),
        collation: String::new(),
        columns,
        rows,
    }))
}

fn admit_column(
    row: &[String],
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Option<ShotColumn>, Failure> {
    if row.len() != 11 {
        return Err(unreadable(code));
    }
    let name = &row[0];
    let kind = &row[1];
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    if row[2] != "YES"
        || row[3] != "NULL"
        || row[4] != "NO"
        || row[9] != "NEVER"
        || !row[10].is_empty()
        || !postgres_type(kind)
        || !modifiers_fit(kind, &row[5..9])
        || columns.iter().any(|column| &column.name == name)
    {
        return Ok(None);
    }
    Ok(Some(ShotColumn {
        name: name.clone(),
        kind: kind.clone(),
        collation: String::new(),
    }))
}

fn modifiers_fit(kind: &str, fields: &[String]) -> bool {
    let [chars, precision, scale, datetime] = fields else {
        return false;
    };
    if !chars.is_empty() {
        return false;
    }
    match kind {
        "smallint" | "integer" | "bigint" => {
            datetime.is_empty() && (scale.is_empty() || scale == "0")
        }
        "boolean" | "text" | "date" => {
            precision.is_empty() && scale.is_empty() && datetime.is_empty()
        }
        "timestamp without time zone" => {
            precision.is_empty() && scale.is_empty() && (datetime.is_empty() || datetime == "6")
        }
        _ => false,
    }
}

fn read_rows(
    client: &mut Client,
    table: &str,
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Vec<Vec<Option<String>>>, Failure> {
    let fields = columns
        .iter()
        .map(postgres_expr)
        .collect::<Vec<_>>()
        .join(", ");
    let order = columns
        .iter()
        .map(|column| format!("\"{}\"", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let listed = client.exec(&format!(
        "SELECT {fields} FROM \"{SCHEMA_NAME}\".\"{table}\" ORDER BY {order}"
    ))?;
    if listed.len() > MAX_ROWS {
        return Err(too_many_rows(code));
    }
    let mut rows = Vec::new();
    for row in &listed {
        rows.push(parse_flagged_row(row, columns.len(), code)?);
    }
    Ok(rows)
}

fn postgres_expr(column: &ShotColumn) -> String {
    let quoted = format!("\"{}\"", column.name);
    let rendered = if column.kind == "timestamp without time zone" {
        format!("to_char({quoted}, 'YYYY-MM-DD HH24:MI:SS.US')")
    } else if column.kind == "date" {
        format!("to_char({quoted}, 'YYYY-MM-DD')")
    } else {
        format!("{quoted}::text")
    };
    format!(
        "CASE WHEN {quoted} IS NULL THEN 'N' ELSE 'V' END, COALESCE(encode(convert_to({rendered}, 'UTF8'), 'hex'), '')"
    )
}

fn apply_postgres(
    client: &mut Client,
    current: &[String],
    staging: &[String],
    shot: &Shot,
) -> Result<(), Failure> {
    client.exec("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    for (table, stage) in shot.tables.iter().zip(staging) {
        let defs = table
            .columns
            .iter()
            .map(|column| format!("\"{}\" {}", column.name, column.kind))
            .collect::<Vec<_>>()
            .join(", ");
        client.exec(&format!(
            "CREATE TABLE \"{SCHEMA_NAME}\".\"{stage}\" ({defs})"
        ))?;
        if !table.rows.is_empty() {
            client.exec(&insert_sql(stage, table))?;
        }
        let got = read_rows(client, stage, &table.columns, RESTORE_FAILED)?;
        if got != table.rows {
            return Err(Failure::new(
                "postgres.not_converged",
                "the staged table did not hold the snapshot",
            ));
        }
    }
    for name in current {
        client.exec(&format!("DROP TABLE \"{SCHEMA_NAME}\".\"{name}\""))?;
    }
    for (table, stage) in shot.tables.iter().zip(staging) {
        client.exec(&format!(
            "ALTER TABLE \"{SCHEMA_NAME}\".\"{stage}\" RENAME TO \"{}\"",
            table.name
        ))?;
    }
    for table in &shot.tables {
        let got = read_rows(client, &table.name, &table.columns, RESTORE_FAILED)?;
        if got != table.rows {
            return Err(Failure::new(
                "postgres.not_converged",
                "the staged table did not hold the snapshot",
            ));
        }
    }
    client.exec("COMMIT")?;
    Ok(())
}

fn insert_sql(table: &str, shot: &ShotTable) -> String {
    let names = shot
        .columns
        .iter()
        .map(|column| format!("\"{}\"", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let values = shot
        .rows
        .iter()
        .map(|row| {
            let fields = row
                .iter()
                .zip(&shot.columns)
                .map(|(value, column)| postgres_literal(&column.kind, value.as_ref()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({fields})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO \"{SCHEMA_NAME}\".\"{table}\" ({names}) VALUES {values}")
}

fn postgres_literal(kind: &str, value: Option<&String>) -> String {
    let Some(text) = value else {
        return "NULL".to_owned();
    };
    format!(
        "CAST(convert_from(decode('{}', 'hex'), 'UTF8') AS {kind})",
        hex_encode(text)
    )
}

fn zero(client: &mut Client, sql: &str, code: &'static str) -> Result<bool, Failure> {
    let rows = client.exec(sql)?;
    let [row] = rows.as_slice() else {
        return Err(unreadable(code));
    };
    let [value] = row.as_slice() else {
        return Err(unreadable(code));
    };
    if value == "0" {
        Ok(true)
    } else if value.bytes().all(|byte| byte.is_ascii_digit()) {
        Ok(false)
    } else {
        Err(unreadable(code))
    }
}

fn fresh_names(
    blocked: &[String],
    count: usize,
    code: &'static str,
) -> Result<Vec<String>, Failure> {
    let mut names = Vec::new();
    let mut n = 0_u32;
    while names.len() < count {
        let candidate = format!("s{n:08x}");
        n = n.checked_add(1).ok_or_else(|| unreadable(code))?;
        if blocked.iter().any(|name| name == &candidate)
            || names.iter().any(|name| name == &candidate)
        {
            continue;
        }
        names.push(candidate);
    }
    Ok(names)
}
