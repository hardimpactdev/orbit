//! `mysql.database.ensure`, `mysql.role.ensure` and `mysql.grant.ensure`: one `MySQL` database, one `MySQL` role, or one
//! privilege set of one role on one database. The Gateway names the object and the session. The client is fixed here.
//!
//! The session password is read from the file the order names and passed as `MYSQL_PWD`. A present role also names
//! `credential_file`. That credential is installed while the account is locked, and the account is unlocked only after it
//! is installed. Neither value is an argument, and neither is copied into a receipt, a result or a log line.

use std::io::Write as _;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::snapshot::{
    checked_slug, encode_snapshot, hex_encode, load_snapshot, mysql_type, parse_flagged_row,
    publish_snapshot, too_many_rows, too_many_tables, unreadable, Client, Origin, Shot, ShotColumn,
    ShotTable, SnapshotCodes, MAX_COLUMNS, MAX_ROWS, MAX_TABLES, SCHEMA_UNSUPPORTED,
};
use crate::{parse, Failure, System};

pub(crate) use crate::snapshot::{identifier, Dumped};

const FAILED: &str = "mysql.ensure_failed";
const DIVERGED: &str = "mysql.not_converged";
const PASSWORD: &str = "mysql.password_unreadable";
/// A password file longer than this, after one trailing newline, is refused.
const MAX_PASSWORD: usize = 4096;
/// A `MySQL` identifier, schema and account name included, holds at most 64 bytes.
const MAX_NAME: usize = 64;

/// Privileges one grant manages, in the order of the `mysql.db` columns the read asks for.
const PRIVILEGES: &[(&str, &str)] = &[
    ("SELECT", "Select_priv"),
    ("INSERT", "Insert_priv"),
    ("UPDATE", "Update_priv"),
    ("DELETE", "Delete_priv"),
    ("CREATE", "Create_priv"),
    ("DROP", "Drop_priv"),
    ("REFERENCES", "References_priv"),
    ("INDEX", "Index_priv"),
    ("ALTER", "Alter_priv"),
    ("CREATE TEMPORARY TABLES", "Create_tmp_table_priv"),
    ("LOCK TABLES", "Lock_tables_priv"),
    ("EXECUTE", "Execute_priv"),
    ("CREATE VIEW", "Create_view_priv"),
    ("SHOW VIEW", "Show_view_priv"),
    ("CREATE ROUTINE", "Create_routine_priv"),
    ("ALTER ROUTINE", "Alter_routine_priv"),
    ("EVENT", "Event_priv"),
    ("TRIGGER", "Trigger_priv"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Presence {
    Present,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lock {
    Locked,
    Unlocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Credential {
    Installed,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Account {
    lock: Lock,
    credential: Credential,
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
    credential_file: Option<String>,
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

/// Creates the named database, or drops it. A database that already holds the state answers 0. A neighbor is not named.
///
/// # Errors
///
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.ensure_failed` or `mysql.not_converged`.
pub fn mysql_database_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: DatabaseInput = parse(input)?;
    let name = name(&parsed.database, "database")?;
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!(
        "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{name}';\n"
    );
    let exists = read_database(&args, &password, &query, &name)?;
    let wanted = parsed.state == Presence::Present;
    if exists == wanted {
        return Ok(0);
    }
    let statement = if wanted {
        format!("CREATE DATABASE `{name}`;\n")
    } else {
        format!("DROP DATABASE `{name}`;\n")
    };
    run_sql("mysql", "MYSQL_PWD", &args, &password, &statement, FAILED)?;
    if read_database(&args, &password, &query, &name)? != wanted {
        return Err(Failure::new(DIVERGED, "the database read back differs"));
    }
    Ok(1)
}

/// Creates the account `role`@`%` locked, installs the credential from `credential_file` while it stays locked, and unlocks
/// it only after that credential is installed, or drops the account. A failed install or unlock leaves the account locked.
/// An account that already holds the state answers 0. An account of the same name at another host is not named.
///
/// # Errors
///
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.ensure_failed` or `mysql.not_converged`.
pub fn mysql_role_ensure(_system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let parsed: RoleInput = parse(input)?;
    let role = name(&parsed.role, "role")?;
    let secret = credential_secret(input, parsed.state)?;
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let query = format!(
        "SELECT account_locked, IF(authentication_string = '', 'N', 'Y') FROM mysql.user WHERE User = '{role}' AND Host = '%';\n"
    );
    let held = read_account(&args, &password, &query)?;
    match (parsed.state, held) {
        (
            Presence::Present,
            Some(Account {
                lock: Lock::Unlocked,
                credential: Credential::Installed,
            }),
        )
        | (Presence::Absent, None) => Ok(0),
        (Presence::Present, _) => {
            let Some(secret) = secret else {
                return Err(crate::invalid("a present role names a credential file"));
            };
            install_credential(&args, &password, &role, &secret, &query)?;
            Ok(1)
        }
        (Presence::Absent, Some(_)) => {
            run_sql(
                "mysql",
                "MYSQL_PWD",
                &args,
                &password,
                &format!("DROP USER '{role}'@'%';\n"),
                FAILED,
            )?;
            if read_account(&args, &password, &query)?.is_some() {
                return Err(Failure::new(DIVERGED, "the role read back differs"));
            }
            Ok(1)
        }
    }
}

/// Grants the named privileges on one database to one role, or revokes every managed privilege. The read compares the
/// held set with the named set and changes only the difference. A repeat answers 0. A grant on another database or role
/// is not named.
///
/// # Errors
///
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.ensure_failed` or `mysql.not_converged`.
pub fn mysql_grant_ensure(
    _system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let parsed: GrantInput = parse(input)?;
    let database = name(&parsed.database, "database")?;
    let role = name(&parsed.role, "role")?;
    let allowed: Vec<&str> = PRIVILEGES.iter().map(|(privilege, _)| *privilege).collect();
    let wanted = match parsed.state {
        Presence::Present => present_privileges(input, &allowed)?,
        Presence::Absent => absent_privileges(input)?,
    };
    let (args, password) = open(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
    )?;
    let target = grant_database(&args, &password, &database)?;
    let columns = PRIVILEGES
        .iter()
        .map(|(_, column)| *column)
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!("SELECT {columns} FROM mysql.db WHERE User = '{role}' AND Host = '%' AND Db = '{target}';\n");
    let held = read_privileges(&args, &password, &query)?;
    if held == wanted {
        return Ok(0);
    }
    apply_grant(&args, &password, &target, &role, &held, &wanted)?;
    if read_privileges(&args, &password, &query)? != wanted {
        return Err(Failure::new(DIVERGED, "the grant read back differs"));
    }
    Ok(1)
}

fn read_database(
    args: &[String],
    password: &str,
    query: &str,
    name: &str,
) -> Result<bool, Failure> {
    match rows(&run_sql(
        "mysql",
        "MYSQL_PWD",
        args,
        password,
        query,
        FAILED,
    )?)?
    .as_slice()
    {
        [] => Ok(false),
        [held] if *held == name => Ok(true),
        _ => Err(Failure::new(FAILED, "the database read cannot be read")),
    }
}

/// `None` when the account is absent. Otherwise the lock and whether `authentication_string` holds a credential.
fn read_account(args: &[String], password: &str, query: &str) -> Result<Option<Account>, Failure> {
    match rows(&run_sql(
        "mysql",
        "MYSQL_PWD",
        args,
        password,
        query,
        FAILED,
    )?)?
    .as_slice()
    {
        [] => Ok(None),
        [row] => match row.split('\t').collect::<Vec<_>>().as_slice() {
            [lock, credential] => Ok(Some(Account {
                lock: account_lock(lock)?,
                credential: account_credential(credential)?,
            })),
            _ => Err(Failure::new(FAILED, "the role read cannot be read")),
        },
        _ => Err(Failure::new(FAILED, "the role read cannot be read")),
    }
}

fn account_lock(value: &str) -> Result<Lock, Failure> {
    match value {
        "Y" => Ok(Lock::Locked),
        "N" => Ok(Lock::Unlocked),
        _ => Err(Failure::new(FAILED, "the role read cannot be read")),
    }
}

fn account_credential(value: &str) -> Result<Credential, Failure> {
    match value {
        "Y" => Ok(Credential::Installed),
        "N" => Ok(Credential::Missing),
        _ => Err(Failure::new(FAILED, "the role read cannot be read")),
    }
}

/// The credential a present role installs. An absent role names no credential file.
fn credential_secret(
    input: &serde_json::Value,
    state: Presence,
) -> Result<Option<String>, Failure> {
    match (state, input.get("credential_file")) {
        (Presence::Absent, None) => Ok(None),
        (Presence::Absent, Some(_)) => {
            Err(crate::invalid("an absent role names no credential file"))
        }
        (Presence::Present, Some(serde_json::Value::String(path))) => {
            Ok(Some(read_password(path, PASSWORD)?))
        }
        (Presence::Present, _) => Err(crate::invalid("a present role names a credential file")),
    }
}

/// Creates a missing account locked, installs `secret` while the account stays locked, then unlocks it.
fn install_credential(
    args: &[String],
    password: &str,
    role: &str,
    secret: &str,
    query: &str,
) -> Result<(), Failure> {
    if read_account(args, password, query)?.is_none() {
        run_sql(
            "mysql",
            "MYSQL_PWD",
            args,
            password,
            &format!("CREATE USER '{role}'@'%' ACCOUNT LOCK;\n"),
            FAILED,
        )?;
        match read_account(args, password, query)? {
            Some(Account {
                lock: Lock::Locked,
                credential: Credential::Missing,
            }) => {}
            _ => return Err(Failure::new(DIVERGED, "the role read back differs")),
        }
    }
    let quoted = sql_literal(secret);
    let escaped = quoted[1..quoted.len() - 1].to_owned();
    run_sql_hiding(
        "mysql",
        "MYSQL_PWD",
        args,
        password,
        &format!("ALTER USER '{role}'@'%' IDENTIFIED BY {quoted} ACCOUNT LOCK;\n"),
        FAILED,
        &[secret, &escaped],
    )?;
    match read_account(args, password, query)? {
        Some(Account {
            lock: Lock::Locked,
            credential: Credential::Installed,
        }) => {}
        _ => return Err(Failure::new(DIVERGED, "the role read back differs")),
    }
    run_sql(
        "mysql",
        "MYSQL_PWD",
        args,
        password,
        &format!("ALTER USER '{role}'@'%' ACCOUNT UNLOCK;\n"),
        FAILED,
    )?;
    match read_account(args, password, query)? {
        Some(Account {
            lock: Lock::Unlocked,
            credential: Credential::Installed,
        }) => Ok(()),
        _ => Err(Failure::new(DIVERGED, "the role read back differs")),
    }
}

/// A MySQL single-quoted literal. `\` and `'` are escaped so the credential stays one token.
fn sql_literal(value: &str) -> String {
    let mut literal = String::with_capacity(value.len() + 2);
    literal.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => literal.push_str("\\\\"),
            '\'' => literal.push_str("''"),
            _ => literal.push(ch),
        }
    }
    literal.push('\'');
    literal
}

fn read_privileges(args: &[String], password: &str, query: &str) -> Result<Vec<String>, Failure> {
    let text = run_sql("mysql", "MYSQL_PWD", args, password, query, FAILED)?;
    let lines = rows(&text)?;
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    if lines.len() != 1 {
        return Err(Failure::new(FAILED, "the grant read cannot be read"));
    }
    let fields: Vec<&str> = lines[0].split('\t').collect();
    if fields.len() != PRIVILEGES.len() {
        return Err(Failure::new(FAILED, "the grant read cannot be read"));
    }
    let mut held = Vec::new();
    for (field, (privilege, _)) in fields.iter().zip(PRIVILEGES) {
        match *field {
            "Y" => held.push((*privilege).to_owned()),
            "N" => {}
            _ => return Err(Failure::new(FAILED, "the grant read cannot be read")),
        }
    }
    Ok(held)
}

/// Formats `database` as a literal `MySQL` grant target and `mysql.db.Db` key for the server's `partial_revokes` mode.
fn grant_database(args: &[String], password: &str, database: &str) -> Result<String, Failure> {
    if !database.contains(['_', '%']) || read_partial_revokes(args, password)? {
        Ok(database.to_owned())
    } else {
        Ok(escape_grant_database(database))
    }
}

/// Reads whether the server treats `_` and `%` literally in database-level grants.
/// Servers without `partial_revokes` return no rows and interpret wildcards.
fn read_partial_revokes(args: &[String], password: &str) -> Result<bool, Failure> {
    let text = run_sql(
        "mysql",
        "MYSQL_PWD",
        args,
        password,
        "SHOW GLOBAL VARIABLES WHERE Variable_name = 'partial_revokes';\n",
        FAILED,
    )?;
    match rows(&text)?.as_slice() {
        [] => Ok(false),
        [row] => match row.split('\t').collect::<Vec<_>>().as_slice() {
            [variable, value] if variable.eq_ignore_ascii_case("partial_revokes") => {
                if value.eq_ignore_ascii_case("ON") || *value == "1" {
                    Ok(true)
                } else if value.eq_ignore_ascii_case("OFF") || *value == "0" {
                    Ok(false)
                } else {
                    Err(Failure::new(
                        FAILED,
                        "the partial_revokes setting cannot be read",
                    ))
                }
            }
            _ => Err(Failure::new(
                FAILED,
                "the partial_revokes setting cannot be read",
            )),
        },
        _ => Err(Failure::new(
            FAILED,
            "the partial_revokes setting cannot be read",
        )),
    }
}

/// Escapes `MySQL` database-grant wildcards so `_` and `%` match only themselves when `partial_revokes` is `OFF`.
pub(crate) fn escape_grant_database(database: &str) -> String {
    let mut escaped = String::with_capacity(database.len());
    for ch in database.chars() {
        if matches!(ch, '_' | '%') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn apply_grant(
    args: &[String],
    password: &str,
    target: &str,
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
            "REVOKE {} ON `{target}`.* FROM '{role}'@'%';\n",
            revoke.join(", ")
        );
        run_sql("mysql", "MYSQL_PWD", args, password, &statement, FAILED)?;
    }
    if !grant.is_empty() {
        let statement = format!(
            "GRANT {} ON `{target}`.* TO '{role}'@'%';\n",
            grant.join(", ")
        );
        run_sql("mysql", "MYSQL_PWD", args, password, &statement, FAILED)?;
    }
    Ok(())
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

/// A host name or an address the client can take as one argument: no leading `-`, no space, at most 253 bytes.
pub(crate) fn host_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'-' | b'_'))
}

pub(crate) fn checked_session(
    host: &str,
    port: u16,
    user: &str,
    catalog: &str,
    max: usize,
) -> Result<(), Failure> {
    if !host_name(host) {
        return Err(crate::invalid("host is not a host name or address"));
    }
    if port == 0 {
        return Err(crate::invalid("port is outside 1 to 65535"));
    }
    if !identifier(user, max) {
        return Err(crate::invalid("user is not one unquoted identifier"));
    }
    if !identifier(catalog, max) {
        return Err(crate::invalid("catalog is not one unquoted identifier"));
    }
    Ok(())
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
    Ok((mysql_args(host, port, user, catalog), password))
}

fn mysql_args(host: &str, port: u16, user: &str, catalog: &str) -> Vec<String> {
    vec![
        "--no-defaults".to_owned(),
        "--skip-commands".to_owned(),
        "--skip-system-command".to_owned(),
        "--protocol=TCP".to_owned(),
        "--host".to_owned(),
        host.to_owned(),
        "--port".to_owned(),
        port.to_string(),
        "--user".to_owned(),
        user.to_owned(),
        "--database".to_owned(),
        catalog.to_owned(),
        "--batch".to_owned(),
        "--skip-column-names".to_owned(),
    ]
}

/// An absent grant names no privilege list.
pub(crate) fn absent_privileges(input: &serde_json::Value) -> Result<Vec<String>, Failure> {
    if input.get("privileges").is_some() {
        Err(crate::invalid("an absent grant names no privileges"))
    } else {
        Ok(Vec::new())
    }
}

/// The privilege list of a present grant, in the managed order.
pub(crate) fn present_privileges(
    input: &serde_json::Value,
    allowed: &[&str],
) -> Result<Vec<String>, Failure> {
    let Some(serde_json::Value::Array(items)) = input.get("privileges") else {
        return Err(crate::invalid("a present grant names privileges"));
    };
    if items.is_empty() {
        return Err(crate::invalid("a present grant names a privilege"));
    }
    let mut names = Vec::new();
    for item in items {
        let Some(privilege) = item.as_str() else {
            return Err(crate::invalid("a privilege is not a string"));
        };
        if !allowed.contains(&privilege) {
            return Err(crate::invalid("a privilege is outside the managed set"));
        }
        if names.iter().any(|held: &String| held == privilege) {
            return Err(crate::invalid("a privilege is named twice"));
        }
        names.push(privilege.to_owned());
    }
    names.sort_by_key(|privilege| {
        allowed
            .iter()
            .position(|item| item == privilege)
            .unwrap_or(usize::MAX)
    });
    Ok(names)
}

/// Reads the password file without following a link. The open is nonblocking, and only a regular file is read, so a FIFO
/// cannot wait. The detail never includes the bytes.
pub(crate) fn read_password(path: &str, code: &'static str) -> Result<String, Failure> {
    let refused = || Failure::new(code, "the password file cannot be read");
    if !crate::absolute(path) {
        return Err(crate::invalid("password_file is not an absolute path"));
    }
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|_| refused())?;
    let meta = rustix::fs::fstat(&fd).map_err(|_| refused())?;
    if rustix::fs::FileType::from_raw_mode(meta.st_mode) != rustix::fs::FileType::RegularFile {
        return Err(refused());
    }
    let mut file = std::fs::File::from(fd);
    let mut bytes = vec![0_u8; MAX_PASSWORD + 2];
    let read = std::io::Read::read(&mut file, &mut bytes).map_err(|_| refused())?;
    if read == bytes.len() {
        return Err(refused());
    }
    bytes.truncate(read);
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.is_empty()
        || bytes.len() > MAX_PASSWORD
        || bytes.contains(&0)
        || bytes.contains(&b'\n')
        || bytes.contains(&b'\r')
    {
        return Err(refused());
    }
    String::from_utf8(bytes).map_err(|_| refused())
}

/// Runs `program` under `timeout` with a clean environment. `password_var` carries the password. The argument list is `args`.
/// Standard input is `sql`. Standard output is returned with one trailing newline removed. A failure's detail names the
/// exit and the scrubbed standard error, never the password and never the statement.
pub(crate) fn run_sql(
    program: &str,
    password_var: &str,
    args: &[String],
    password: &str,
    sql: &str,
    code: &'static str,
) -> Result<String, Failure> {
    run_sql_hiding(program, password_var, args, password, sql, code, &[])
}

/// [`run_sql`], also removing every string in `redact` from a failure detail. The session password is always removed.
fn run_sql_hiding(
    program: &str,
    password_var: &str,
    args: &[String],
    password: &str,
    sql: &str,
    code: &'static str,
    redact: &[&str],
) -> Result<String, Failure> {
    let path = std::env::var("PATH").unwrap_or_else(|_| crate::CLEAN_PATH.to_owned());
    let mut command = Command::new(crate::TIMEOUT);
    command.arg("30").arg(program).args(args);
    command
        .env_clear()
        .env("PATH", path)
        .env(password_var, password);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|_| Failure::new(code, format!("{program} cannot start")))?;
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(sql.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|_| Failure::new(code, format!("{program} cannot start")))?;
    if !output.status.success() {
        let status = output
            .status
            .code()
            .map_or_else(|| "signal".to_owned(), |exit| exit.to_string());
        let mut secrets = Vec::with_capacity(redact.len() + 1);
        secrets.push(password);
        secrets.extend_from_slice(redact);
        let err = scrub(&String::from_utf8_lossy(&output.stderr), &secrets);
        let err = err.trim();
        let err: String = err.chars().take(300).collect();
        let detail = if err.is_empty() {
            format!("{program} exited {status}")
        } else {
            format!("{program} exited {status}: {err}")
        };
        return Err(Failure::new(code, detail));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Failure::new(code, format!("{program} answered bytes that are not UTF-8")))?;
    Ok(text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut ordered: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty())
        .collect();
    ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut scrubbed = text.to_owned();
    for secret in ordered {
        scrubbed = scrubbed.replace(secret, "[redacted]");
    }
    scrubbed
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

const DUMP_FAILED: &str = "mysql.dump_failed";
const RESTORE_FAILED: &str = "mysql.restore_failed";
const DIGEST_MISMATCH: &str = "mysql.digest_mismatch";
const ARTIFACT_CORRUPT: &str = "mysql.artifact_corrupt";
const ENGINE_MISMATCH: &str = "mysql.engine_mismatch";
const SOURCE_MISMATCH: &str = "mysql.source_mismatch";
const SCHEMA: &str = "mysql.schema_unsupported";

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
    collation: String,
}

/// Writes one snapshot of one database. One client reads every table inside one consistent snapshot. A file that already
/// holds the same bytes at mode `0600` answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.schema_unsupported`, `mysql.dump_failed`.
pub fn mysql_dump(_system: &impl System, input: &serde_json::Value) -> Result<Dumped, Failure> {
    let parsed: DumpInput = parse(input)?;
    let origin = origin(
        &parsed.server,
        &parsed.connection,
        &parsed.database,
        "database",
    )?;
    let (args, password, database) = connect(&parsed)?;
    let mut client = Client::open("mysql", "MYSQL_PWD", &args, &password, DUMP_FAILED)?;
    let live = read_live(&mut client, &database, DUMP_FAILED)?;
    client.close()?;
    let Some(shot) = live.shot else {
        return Err(Failure::new(SCHEMA, SCHEMA_UNSUPPORTED));
    };
    let bytes = encode_snapshot(
        &Origin {
            engine: "mysql",
            server: &origin.0,
            connection: &origin.1,
            database: &database,
        },
        &shot,
        MAX_NAME,
        mysql_type,
    )
    .map_err(|()| Failure::new(DUMP_FAILED, "the snapshot cannot be written"))?;
    publish_snapshot(&parsed.path, &bytes, DUMP_FAILED)
}

/// Replaces the named database's base tables with the snapshot. The digest, the engine, the server, the connection and the
/// source are checked before a client runs. Each stage is created as `InnoDB` and its admitted schema is read back before one
/// rename puts the tables in place. A database that already holds the snapshot answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.digest_mismatch`, `mysql.artifact_corrupt`,
/// `mysql.engine_mismatch`, `mysql.source_mismatch`, `mysql.restore_failed` or `mysql.not_converged`.
pub fn mysql_restore(_system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let parsed: RestoreInput = parse(input)?;
    let (server, connection, source) =
        origin(&parsed.server, &parsed.connection, &parsed.source, "source")?;
    let shot = load_snapshot(
        &parsed.path,
        &parsed.sha256,
        &Origin {
            engine: "mysql",
            server: &server,
            connection: &connection,
            database: &source,
        },
        MAX_NAME,
        mysql_type,
        SnapshotCodes {
            corrupt: ARTIFACT_CORRUPT,
            digest: DIGEST_MISMATCH,
            engine: ENGINE_MISMATCH,
            source: SOURCE_MISMATCH,
        },
    )?;
    let (args, password, database) = connect_restore(&parsed)?;
    let mut client = Client::open("mysql", "MYSQL_PWD", &args, &password, RESTORE_FAILED)?;
    let live = read_live(&mut client, &database, RESTORE_FAILED)?;
    client.close()?;
    if live.shot.as_ref() == Some(&shot) {
        return Ok(0);
    }
    let staging = fresh_names(&live.names, shot.tables.len(), 's', RESTORE_FAILED)?;
    let mut blocked = live.names.clone();
    blocked.extend(staging.iter().cloned());
    let retired = fresh_names(&blocked, live.names.len(), 'o', RESTORE_FAILED)?;
    let mut client = Client::open("mysql", "MYSQL_PWD", &args, &password, RESTORE_FAILED)?;
    let applied = apply_mysql(
        &mut client,
        &database,
        &live.collation,
        &live.names,
        &retired,
        &staging,
        &shot,
    );
    if let Err(failure) = applied {
        drop(client);
        let _ = drop_mysql(&args, &password, &database, &staging);
        return Err(failure);
    }
    client.close()?;
    let mut client = Client::open("mysql", "MYSQL_PWD", &args, &password, RESTORE_FAILED)?;
    let after = read_live(&mut client, &database, RESTORE_FAILED)?;
    client.close()?;
    if after.shot.as_ref() != Some(&shot) {
        return Err(Failure::new(
            "mysql.not_converged",
            "the database did not hold the snapshot",
        ));
    }
    Ok(1)
}

fn connect(input: &DumpInput) -> Result<(Vec<String>, String, String), Failure> {
    checked_session(
        &input.host,
        input.port,
        &input.user,
        &input.catalog,
        MAX_NAME,
    )?;
    let database = name(&input.database, "database")?;
    let password = read_password(&input.password_file, PASSWORD)?;
    Ok((
        mysql_args(&input.host, input.port, &input.user, &database),
        password,
        database,
    ))
}

fn origin(
    server: &str,
    connection: &str,
    database: &str,
    database_label: &str,
) -> Result<(String, String, String), Failure> {
    Ok((
        checked_slug(server, "server")?,
        checked_slug(connection, "connection")?,
        name(database, database_label)?,
    ))
}

fn connect_restore(input: &RestoreInput) -> Result<(Vec<String>, String, String), Failure> {
    checked_session(
        &input.host,
        input.port,
        &input.user,
        &input.catalog,
        MAX_NAME,
    )?;
    let database = name(&input.database, "database")?;
    let password = read_password(&input.password_file, PASSWORD)?;
    Ok((
        mysql_args(&input.host, input.port, &input.user, &database),
        password,
        database,
    ))
}

fn read_live(client: &mut Client, database: &str, code: &'static str) -> Result<Live, Failure> {
    client.exec("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    client.exec("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
    let collation = database_collation(client, database, code)?;
    let listed = client.exec(&format!("SELECT table_name, engine FROM information_schema.tables WHERE table_schema = '{database}' AND table_type = 'BASE TABLE' ORDER BY table_name"))?;
    if listed.len() > MAX_TABLES {
        return Err(too_many_tables(code));
    }
    let mut names = Vec::new();
    let mut tables = Vec::new();
    let mut admitted = true;
    let mut previous = String::new();
    for row in listed {
        let (name, engine) = table_row(&row, code)?;
        if name.as_str() <= previous.as_str() {
            return Err(unreadable(code));
        }
        previous.clone_from(&name);
        names.push(name.clone());
        if !admitted {
            continue;
        }
        match read_table(client, database, &name, &engine, &collation, code)? {
            Some(table) => tables.push(table),
            None => admitted = false,
        }
    }
    client.exec("COMMIT")?;
    Ok(Live {
        names,
        shot: admitted.then_some(Shot { tables }),
        collation,
    })
}

fn database_collation(
    client: &mut Client,
    database: &str,
    code: &'static str,
) -> Result<String, Failure> {
    let rows = client.exec(&format!(
        "SELECT default_collation_name FROM information_schema.schemata WHERE schema_name = '{database}'"
    ))?;
    let [row] = rows.as_slice() else {
        return Err(unreadable(code));
    };
    let [name] = row.as_slice() else {
        return Err(unreadable(code));
    };
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(unreadable(code));
    }
    Ok(name.clone())
}

fn table_row(row: &[String], code: &'static str) -> Result<(String, String), Failure> {
    let [name, engine] = row else {
        return Err(unreadable(code));
    };
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    Ok((name.clone(), engine.clone()))
}

fn read_table(
    client: &mut Client,
    database: &str,
    table: &str,
    engine: &str,
    collation: &str,
    code: &'static str,
) -> Result<Option<ShotTable>, Failure> {
    if engine != "InnoDB" {
        return Ok(None);
    }
    if !zero(
        client,
        &format!("SELECT COUNT(*) FROM information_schema.table_constraints WHERE table_schema = '{database}' AND table_name = '{table}'"),
        code,
    )? || !zero(
        client,
        &format!("SELECT COUNT(*) FROM information_schema.statistics WHERE table_schema = '{database}' AND table_name = '{table}'"),
        code,
    )? {
        return Ok(None);
    }
    let described = client.exec(&format!("SELECT column_name, column_type, is_nullable, CASE WHEN column_default IS NULL THEN 'NULL' ELSE column_default END, IFNULL(extra, ''), IFNULL(collation_name, '') FROM information_schema.columns WHERE table_schema = '{database}' AND table_name = '{table}' ORDER BY ordinal_position"))?;
    if described.is_empty() || described.len() > MAX_COLUMNS {
        return Err(unreadable(code));
    }
    let mut columns = Vec::new();
    for row in &described {
        match admit_column(row, &columns, collation, code)? {
            Some(column) => columns.push(column),
            None => return Ok(None),
        }
    }
    let rows = read_rows(client, database, table, &columns, code)?;
    Ok(Some(ShotTable {
        name: table.to_owned(),
        columns,
        rows,
    }))
}

fn admit_column(
    row: &[String],
    columns: &[ShotColumn],
    collation: &str,
    code: &'static str,
) -> Result<Option<ShotColumn>, Failure> {
    let [name, kind, nullable, default, extra, column_collation] = row else {
        return Err(unreadable(code));
    };
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    if nullable != "YES"
        || default != "NULL"
        || !extra.is_empty()
        || !mysql_type(kind)
        || !collation_fits(kind, column_collation, collation)
        || columns.iter().any(|column| column.name == *name)
    {
        return Ok(None);
    }
    Ok(Some(ShotColumn {
        name: name.clone(),
        kind: kind.clone(),
    }))
}

/// A text column keeps only the database default collation. Any other collation, and a collation on another type, is refused.
fn collation_fits(kind: &str, column: &str, database: &str) -> bool {
    let textual = matches!(kind, "text" | "tinytext" | "mediumtext" | "longtext");
    if textual {
        !database.is_empty() && column == database
    } else {
        column.is_empty()
    }
}

fn read_rows(
    client: &mut Client,
    database: &str,
    table: &str,
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Vec<Vec<Option<String>>>, Failure> {
    let fields = columns
        .iter()
        .map(|column| {
            format!(
                "IF(`{0}` IS NULL, 'N', 'V'), IFNULL(LOWER(HEX(CAST(`{0}` AS CHAR))), '')",
                column.name
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let order = columns
        .iter()
        .map(|column| format!("`{}`", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let listed = client.exec(&format!(
        "SELECT {fields} FROM `{database}`.`{table}` ORDER BY {order}"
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

fn apply_mysql(
    client: &mut Client,
    database: &str,
    collation: &str,
    current: &[String],
    retired: &[String],
    staging: &[String],
    shot: &Shot,
) -> Result<(), Failure> {
    for (table, stage) in shot.tables.iter().zip(staging) {
        let defs = table
            .columns
            .iter()
            .map(|column| format!("`{}` {}", column.name, column.kind))
            .collect::<Vec<_>>()
            .join(", ");
        client.exec(&format!(
            "CREATE TABLE `{database}`.`{stage}` ({defs}) ENGINE=InnoDB"
        ))?;
        if !table.rows.is_empty() {
            client.exec(&insert_sql(database, stage, table))?;
        }
        if !staged_matches(client, database, stage, collation, table)? {
            return Err(Failure::new(
                "mysql.not_converged",
                "the staged table did not hold the snapshot",
            ));
        }
    }
    let mut pairs = Vec::new();
    for (name, old) in current.iter().zip(retired) {
        pairs.push(format!("`{database}`.`{name}` TO `{database}`.`{old}`"));
    }
    for (table, stage) in shot.tables.iter().zip(staging) {
        pairs.push(format!(
            "`{database}`.`{stage}` TO `{database}`.`{}`",
            table.name
        ));
    }
    if !pairs.is_empty() {
        client.exec(&format!("RENAME TABLE {}", pairs.join(", ")))?;
    }
    if !retired.is_empty() {
        let list = retired
            .iter()
            .map(|name| format!("`{database}`.`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        client.exec(&format!("DROP TABLE {list}"))?;
    }
    Ok(())
}

fn staged_matches(
    client: &mut Client,
    database: &str,
    stage: &str,
    collation: &str,
    table: &ShotTable,
) -> Result<bool, Failure> {
    let rows = client.exec(&format!(
        "SELECT engine FROM information_schema.tables WHERE table_schema = '{database}' AND table_name = '{stage}'"
    ))?;
    let [row] = rows.as_slice() else {
        return Err(unreadable(RESTORE_FAILED));
    };
    let [engine] = row.as_slice() else {
        return Err(unreadable(RESTORE_FAILED));
    };
    let Some(found) = read_table(client, database, stage, engine, collation, RESTORE_FAILED)?
    else {
        return Ok(false);
    };
    Ok(found.columns == table.columns && found.rows == table.rows)
}

fn insert_sql(database: &str, table: &str, shot: &ShotTable) -> String {
    let names = shot
        .columns
        .iter()
        .map(|column| format!("`{}`", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let values = shot
        .rows
        .iter()
        .map(|row| {
            let fields = row
                .iter()
                .zip(&shot.columns)
                .map(|(value, column)| mysql_literal(&column.kind, value.as_ref()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({fields})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO `{database}`.`{table}` ({names}) VALUES {values}")
}

fn mysql_literal(kind: &str, value: Option<&String>) -> String {
    let Some(text) = value else {
        return "NULL".to_owned();
    };
    let converted = format!("CONVERT(UNHEX('{}') USING utf8mb4)", hex_encode(text));
    match kind {
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" => {
            format!("CAST({converted} AS SIGNED)")
        }
        "date" => format!("CAST({converted} AS DATE)"),
        "datetime" | "timestamp" => format!("CAST({converted} AS DATETIME)"),
        _ => converted,
    }
}

fn drop_mysql(
    args: &[String],
    password: &str,
    database: &str,
    tables: &[String],
) -> Result<(), Failure> {
    if tables.is_empty() {
        return Ok(());
    }
    let list = tables
        .iter()
        .map(|name| format!("`{database}`.`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut client = Client::open("mysql", "MYSQL_PWD", args, password, RESTORE_FAILED)?;
    client.exec(&format!("DROP TABLE IF EXISTS {list}"))?;
    client.close()
}

fn fresh_names(
    blocked: &[String],
    count: usize,
    prefix: char,
    code: &'static str,
) -> Result<Vec<String>, Failure> {
    let mut names = Vec::new();
    let mut n = 0_u32;
    while names.len() < count {
        let candidate = format!("{prefix}{n:08x}");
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
