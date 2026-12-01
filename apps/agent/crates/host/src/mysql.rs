//! `mysql.database.ensure`, `mysql.role.ensure` and `mysql.grant.ensure`: one `MySQL` database, one `MySQL` role, or one
//! privilege set of one role on one database. The Gateway names the object and the session. The client is fixed here.
//!
//! The session password is read from the file the order names and passed as `MYSQL_PWD`. A present role also names
//! `credential_file`. That credential is installed while the account is locked, and the account is unlocked only after it
//! is installed. Neither value is an argument, and neither is copied into a receipt, a result or a log line.

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::{parse, Failure, System};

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

/// One unquoted identifier: a letter or `_`, then letters, digits or `_`, at most `max` bytes.
pub(crate) fn identifier(value: &str, max: usize) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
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

const MAX_SNAPSHOT: usize = 8 * 1024 * 1024;
const MAX_TABLES: usize = 128;
const MAX_COLUMNS: usize = 32;
const MAX_ROWS: usize = 10_000;

/// The bytes `mysql.dump` and `postgres.dump` wrote, and whether the file changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dumped {
    /// The SHA-256 of the snapshot file.
    pub sha256: String,
    /// The file's size.
    pub bytes: u64,
    /// 0 when the file already held these bytes, else 1.
    pub changes: u32,
}

/// One database's tables, in name order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shot {
    pub tables: Vec<ShotTable>,
}

/// One base table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShotTable {
    pub name: String,
    pub columns: Vec<ShotColumn>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// One column's name and the type text the server reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShotColumn {
    pub name: String,
    pub kind: String,
}

/// A `MySQL` column type this snapshot will write back: a name, or a name and one numeric width.
pub(crate) fn mysql_type(value: &str) -> bool {
    let (base, rest) = value.split_once('(').unwrap_or((value, ""));
    let base_ok = base.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && base
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if !base_ok || base.len() > 64 {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    let Some(inner) = rest.strip_suffix(')') else {
        return false;
    };
    let mut parts = inner.split(',');
    let width = parts
        .next()
        .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    let scale = match parts.next() {
        None => true,
        Some(part) => !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()),
    };
    width && scale && parts.next().is_none()
}

/// A `PostgreSQL` `data_type`: words, such as `integer` or `character varying`.
pub(crate) fn postgres_type(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.contains("  ")
        && !value.ends_with(' ')
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b' ')
}

pub(crate) fn encode_snapshot(
    shot: &Shot,
    max_name: usize,
    type_ok: fn(&str) -> bool,
) -> Result<Vec<u8>, ()> {
    if shot.tables.len() > MAX_TABLES {
        return Err(());
    }
    let mut text = format!("ORBITDB 1\n{}\n", shot.tables.len());
    let mut previous = String::new();
    for table in &shot.tables {
        if table.name.as_str() <= previous.as_str() || !identifier(&table.name, max_name) {
            return Err(());
        }
        previous.clone_from(&table.name);
        if table.columns.is_empty()
            || table.columns.len() > MAX_COLUMNS
            || table.rows.len() > MAX_ROWS
        {
            return Err(());
        }
        let _ = writeln!(text, "{}", table.name);
        let _ = writeln!(text, "{}", table.columns.len());
        for column in &table.columns {
            if !identifier(&column.name, max_name) || !type_ok(&column.kind) {
                return Err(());
            }
            let _ = writeln!(text, "{}\t{}", column.name, column.kind);
        }
        let _ = writeln!(text, "{}", table.rows.len());
        for row in &table.rows {
            if row.len() != table.columns.len() {
                return Err(());
            }
            let mut line = String::new();
            for (index, value) in row.iter().enumerate() {
                if index > 0 {
                    line.push('\t');
                }
                match value {
                    None => line.push_str("\\N"),
                    Some(text) => line.push_str(&hex_encode(text)),
                }
            }
            let _ = writeln!(text, "{line}");
        }
    }
    let bytes = text.into_bytes();
    if bytes.len() > MAX_SNAPSHOT {
        return Err(());
    }
    Ok(bytes)
}

pub(crate) fn decode_snapshot(
    bytes: &[u8],
    max_name: usize,
    type_ok: fn(&str) -> bool,
) -> Result<Shot, ()> {
    if bytes.len() > MAX_SNAPSHOT {
        return Err(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let mut lines = text.split('\n');
    if lines.next() != Some("ORBITDB 1") {
        return Err(());
    }
    let count = number(lines.next().ok_or(())?)?;
    if count > MAX_TABLES {
        return Err(());
    }
    let mut tables = Vec::new();
    let mut previous = String::new();
    for _ in 0..count {
        let table = decode_table(&mut lines, max_name, type_ok, &previous)?;
        previous.clone_from(&table.name);
        tables.push(table);
    }
    if lines.next() != Some("") || lines.next().is_some() {
        return Err(());
    }
    Ok(Shot { tables })
}

fn decode_table<'a>(
    lines: &mut impl Iterator<Item = &'a str>,
    max_name: usize,
    type_ok: fn(&str) -> bool,
    previous: &str,
) -> Result<ShotTable, ()> {
    let name = lines.next().ok_or(())?.to_owned();
    if name.as_str() <= previous || !identifier(&name, max_name) {
        return Err(());
    }
    let columns = number(lines.next().ok_or(())?)?;
    if columns == 0 || columns > MAX_COLUMNS {
        return Err(());
    }
    let mut defs = Vec::new();
    for _ in 0..columns {
        let line = lines.next().ok_or(())?;
        let Some((column, kind)) = line.split_once('\t') else {
            return Err(());
        };
        if !identifier(column, max_name) || !type_ok(kind) || kind.contains('\t') {
            return Err(());
        }
        defs.push(ShotColumn {
            name: column.to_owned(),
            kind: kind.to_owned(),
        });
    }
    let rows = number(lines.next().ok_or(())?)?;
    if rows > MAX_ROWS {
        return Err(());
    }
    let mut body = Vec::new();
    for _ in 0..rows {
        let line = lines.next().ok_or(())?;
        let mut values = Vec::new();
        for field in line.split('\t') {
            values.push(decode_field(field)?);
        }
        if values.len() != defs.len() {
            return Err(());
        }
        body.push(values);
    }
    Ok(ShotTable {
        name,
        columns: defs,
        rows: body,
    })
}

fn decode_field(field: &str) -> Result<Option<String>, ()> {
    if field == "\\N" {
        return Ok(None);
    }
    if !field.len().is_multiple_of(2)
        || !field
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(());
    }
    let mut bytes = Vec::with_capacity(field.len() / 2);
    let digits = field.as_bytes();
    let mut index = 0;
    while index < digits.len() {
        let high = hex_value(digits[index])?;
        let low = hex_value(digits[index + 1])?;
        bytes.push((high << 4) | low);
        index += 2;
    }
    String::from_utf8(bytes).map(Some).map_err(|_| ())
}

fn hex_value(byte: u8) -> Result<u8, ()> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(()),
    }
}

fn number(text: &str) -> Result<usize, ()> {
    if text.is_empty()
        || (text.starts_with('0') && text != "0")
        || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(());
    }
    text.parse().map_err(|_| ())
}

pub(crate) fn hex_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for byte in text.as_bytes() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Writes the snapshot beside `path` and renames it over the path when the bytes differ.
pub(crate) fn publish_snapshot(
    path: &str,
    bytes: &[u8],
    code: &'static str,
) -> Result<Dumped, Failure> {
    if !crate::absolute(path) {
        return Err(crate::invalid("path is not an absolute path"));
    }
    let target = Path::new(path);
    if let Ok(meta) = std::fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err(Failure::new(code, "the snapshot path is a link"));
        }
        if !meta.is_file() {
            return Err(Failure::new(code, "the snapshot path is not a file"));
        }
        let existing = std::fs::read(target)
            .map_err(|_| Failure::new(code, "the snapshot path cannot be read"))?;
        if existing == bytes {
            return Ok(dumped(bytes, 0));
        }
    }
    let name = target
        .file_name()
        .and_then(|item| item.to_str())
        .ok_or_else(|| Failure::new(code, "the snapshot path cannot be written"))?;
    let temporary = target.with_file_name(format!(".{name}.snapshot"));
    let failed = || Failure::new(code, "the snapshot path cannot be written");
    std::fs::write(&temporary, bytes).map_err(|_| failed())?;
    let mut mode = std::fs::metadata(&temporary)
        .map_err(|_| failed())?
        .permissions();
    mode.set_mode(0o600);
    std::fs::set_permissions(&temporary, mode).map_err(|_| failed())?;
    std::fs::rename(&temporary, target).map_err(|_| failed())?;
    Ok(dumped(bytes, 1))
}

fn dumped(bytes: &[u8], changes: u32) -> Dumped {
    Dumped {
        sha256: crate::sha256(bytes),
        bytes: u64::try_from(bytes.len()).expect("a snapshot length fits in u64"),
        changes,
    }
}

/// Reads a snapshot after its digest matches. A link, a mismatch, or a bad file never reaches a client.
pub(crate) fn load_snapshot(
    path: &str,
    digest: &str,
    max_name: usize,
    type_ok: fn(&str) -> bool,
    corrupt: &'static str,
    mismatch: &'static str,
) -> Result<Shot, Failure> {
    if !crate::absolute(path) {
        return Err(crate::invalid("path is not an absolute path"));
    }
    if !crate::DIGEST.is_match(digest) {
        return Err(crate::invalid("sha256 is not a digest"));
    }
    let target = Path::new(path);
    let meta = std::fs::symlink_metadata(target)
        .map_err(|_| Failure::new(corrupt, "the snapshot cannot be read"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Failure::new(corrupt, "the snapshot cannot be read"));
    }
    if meta.len() > u64::try_from(MAX_SNAPSHOT).expect("the snapshot limit fits in u64") {
        return Err(Failure::new(corrupt, "the snapshot cannot be read"));
    }
    let bytes =
        std::fs::read(target).map_err(|_| Failure::new(corrupt, "the snapshot cannot be read"))?;
    if crate::sha256(&bytes) != digest {
        return Err(Failure::new(mismatch, "the snapshot digest does not match"));
    }
    decode_snapshot(&bytes, max_name, type_ok)
        .map_err(|()| Failure::new(corrupt, "the snapshot cannot be read"))
}

pub(crate) fn answer_lines(text: &str, code: &'static str) -> Result<Vec<String>, Failure> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.split('\n').any(str::is_empty) {
        return Err(Failure::new(code, "the client answer cannot be read"));
    }
    Ok(text.split('\n').map(str::to_owned).collect())
}

pub(crate) fn normalize_field(field: &str) -> Result<Option<String>, ()> {
    if field == "\\N" {
        return Ok(None);
    }
    decode_field(&field.to_ascii_lowercase())
}

const DUMP_FAILED: &str = "mysql.dump_failed";
const RESTORE_FAILED: &str = "mysql.restore_failed";
const DIGEST_MISMATCH: &str = "mysql.digest_mismatch";
const ARTIFACT_CORRUPT: &str = "mysql.artifact_corrupt";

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
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.dump_failed`.
pub fn mysql_dump(_system: &impl System, input: &serde_json::Value) -> Result<Dumped, Failure> {
    let parsed: DumpInput = parse(input)?;
    let (args, password, database) = connect(&parsed)?;
    let shot = read_shot(&args, &password, &database, DUMP_FAILED)?;
    let bytes = encode_snapshot(&shot, MAX_NAME, mysql_type)
        .map_err(|()| Failure::new(DUMP_FAILED, "the snapshot cannot be written"))?;
    publish_snapshot(&parsed.path, &bytes, DUMP_FAILED)
}

/// Replaces the named database's base tables with the snapshot. The digest and the file are checked before a client runs.
/// A database that already holds the snapshot answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `mysql.password_unreadable`, `mysql.digest_mismatch`, `mysql.artifact_corrupt`,
/// `mysql.restore_failed` or `mysql.not_converged`.
pub fn mysql_restore(_system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let parsed: RestoreInput = parse(input)?;
    let shot = load_snapshot(
        &parsed.path,
        &parsed.sha256,
        MAX_NAME,
        mysql_type,
        ARTIFACT_CORRUPT,
        DIGEST_MISMATCH,
    )?;
    let (args, password, database) = connect_restore(&parsed)?;
    let current = read_shot(&args, &password, &database, RESTORE_FAILED)?;
    if current == shot {
        return Ok(0);
    }
    apply_shot(&args, &password, &current, &shot, RESTORE_FAILED)?;
    if read_shot(&args, &password, &database, RESTORE_FAILED)? != shot {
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

fn read_shot(
    args: &[String],
    password: &str,
    database: &str,
    code: &'static str,
) -> Result<Shot, Failure> {
    let mut tables = Vec::new();
    for table in query(args, password, &format!("SELECT table_name FROM information_schema.tables WHERE table_schema = '{database}' AND table_type = 'BASE TABLE' ORDER BY table_name"), code)? {
        if !identifier(&table, MAX_NAME) {
            return Err(Failure::new(code, "the client answer cannot be read"));
        }
        let columns = read_columns(args, password, database, &table, code)?;
        let rows = read_rows(args, password, database, &table, &columns, code)?;
        tables.push(ShotTable { name: table, columns, rows });
    }
    if tables.len() > MAX_TABLES {
        return Err(Failure::new(
            code,
            "the database has more tables than a snapshot holds",
        ));
    }
    Ok(Shot { tables })
}

fn read_columns(
    args: &[String],
    password: &str,
    database: &str,
    table: &str,
    code: &'static str,
) -> Result<Vec<ShotColumn>, Failure> {
    let sql = format!("SELECT CONCAT(column_name, CHAR(9), column_type) FROM information_schema.columns WHERE table_schema = '{database}' AND table_name = '{table}' ORDER BY ordinal_position");
    let mut columns = Vec::new();
    for line in query(args, password, &sql, code)? {
        let Some((name, kind)) = line.split_once('\t') else {
            return Err(Failure::new(code, "the client answer cannot be read"));
        };
        if !identifier(name, MAX_NAME) || !mysql_type(kind) {
            return Err(Failure::new(code, "the client answer cannot be read"));
        }
        columns.push(ShotColumn {
            name: name.to_owned(),
            kind: kind.to_owned(),
        });
    }
    if columns.is_empty() || columns.len() > MAX_COLUMNS {
        return Err(Failure::new(code, "the client answer cannot be read"));
    }
    Ok(columns)
}

fn read_rows(
    args: &[String],
    password: &str,
    database: &str,
    table: &str,
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Vec<Vec<Option<String>>>, Failure> {
    let fields = columns
        .iter()
        .map(|column| {
            format!(
                "IF(`{0}` IS NULL, '\\\\N', LOWER(HEX(CAST(`{0}` AS CHAR))))",
                column.name
            )
        })
        .collect::<Vec<_>>()
        .join(", CHAR(9), ");
    let order = columns
        .iter()
        .map(|column| format!("`{}`", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT CONCAT({fields}) FROM `{database}`.`{table}` ORDER BY {order}");
    let mut rows = Vec::new();
    for line in query(args, password, &sql, code)? {
        let mut values = Vec::new();
        for field in line.split('\t') {
            values.push(
                normalize_field(field)
                    .map_err(|()| Failure::new(code, "the client answer cannot be read"))?,
            );
        }
        if values.len() != columns.len() {
            return Err(Failure::new(code, "the client answer cannot be read"));
        }
        rows.push(values);
    }
    if rows.len() > MAX_ROWS {
        return Err(Failure::new(
            code,
            "the table has more rows than a snapshot holds",
        ));
    }
    Ok(rows)
}

fn apply_shot(
    args: &[String],
    password: &str,
    current: &Shot,
    shot: &Shot,
    code: &'static str,
) -> Result<(), Failure> {
    for table in &current.tables {
        if !shot.tables.iter().any(|kept| kept.name == table.name) {
            query(
                args,
                password,
                &format!("DROP TABLE `{}`", table.name),
                code,
            )?;
        }
    }
    for table in &shot.tables {
        let defs = table
            .columns
            .iter()
            .map(|column| format!("`{}` {}", column.name, column.kind))
            .collect::<Vec<_>>()
            .join(", ");
        query(
            args,
            password,
            &format!("CREATE TABLE IF NOT EXISTS `{}` ({defs})", table.name),
            code,
        )?;
        query(
            args,
            password,
            &format!("DELETE FROM `{}`", table.name),
            code,
        )?;
        if table.rows.is_empty() {
            continue;
        }
        let names = table
            .columns
            .iter()
            .map(|column| format!("`{}`", column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let values = table
            .rows
            .iter()
            .map(|row| {
                let fields = row
                    .iter()
                    .map(|value| mysql_literal(value.as_ref()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({fields})")
            })
            .collect::<Vec<_>>()
            .join(", ");
        query(
            args,
            password,
            &format!("INSERT INTO `{}` ({names}) VALUES {values}", table.name),
            code,
        )?;
    }
    Ok(())
}

fn mysql_literal(value: Option<&String>) -> String {
    match value {
        None => "NULL".to_owned(),
        Some(text) => format!("CONVERT(UNHEX('{}') USING utf8mb4)", hex_encode(text)),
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
            "mysql",
            "MYSQL_PWD",
            args,
            password,
            &format!("{sql};\n"),
            code,
        )?,
        code,
    )
}
