//! `mysql.dump` and `mysql.restore`: one snapshot of one `MySQL` database, written to a private file or loaded back, through
//! one sqlx session in the executor's own process (no client program starts). The Gateway names the session and the
//! database.
//!
//! The session password is read from the file the order names. It stays in this process: it is never an argument, never
//! in a child's environment, and never copied into a receipt, a result or a log line.

use serde::Deserialize;

use crate::snapshot::{
    checked_slug, collation_name, encode_snapshot, hex_encode, load_snapshot, mysql_type,
    parse_flagged_row, publish_snapshot, too_many_rows, too_many_tables, unreadable, Client,
    Engine, Origin, Shot, ShotColumn, ShotTable, SnapshotCodes, MAX_COLUMNS, MAX_ROWS, MAX_TABLES,
    SCHEMA_UNSUPPORTED,
};
use crate::{parse, Failure, System};

pub(crate) use crate::snapshot::{identifier, Dumped};

const PASSWORD: &str = "mysql.password_unreadable";
/// A password file longer than this, after one trailing newline, is refused.
const MAX_PASSWORD: usize = 4096;
/// A `MySQL` identifier, schema and account name included, holds at most 64 bytes.
const MAX_NAME: usize = 64;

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
    let session = connect(&parsed)?;
    let database = session.database.clone();
    let mut client = session.open(DUMP_FAILED)?;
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
/// source are checked before a client runs. Each stage is created as `InnoDB` with the source collation, and its admitted
/// schema is read back before one rename puts the tables in place. A database that already holds the snapshot answers 0.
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
    let session = connect_restore(&parsed)?;
    let database = session.database.clone();
    let mut client = session.open(RESTORE_FAILED)?;
    let live = read_live(&mut client, &database, RESTORE_FAILED)?;
    client.close()?;
    if live.shot.as_ref() == Some(&shot) {
        return Ok(0);
    }
    let staging = fresh_names(&live.names, shot.tables.len(), 's', RESTORE_FAILED)?;
    let mut blocked = live.names.clone();
    blocked.extend(staging.iter().cloned());
    let retired = fresh_names(&blocked, live.names.len(), 'o', RESTORE_FAILED)?;
    let mut client = session.open(RESTORE_FAILED)?;
    let applied = apply_mysql(
        &mut client,
        &database,
        &live.names,
        &retired,
        &staging,
        &shot,
    );
    if let Err(failure) = applied {
        drop(client);
        let _ = drop_mysql(&session, &database, &staging);
        return Err(failure);
    }
    client.close()?;
    let mut client = session.open(RESTORE_FAILED)?;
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

/// One `MySQL` login: where, as whom, and on which database. The catalog is checked as before; the session opens on the
/// database itself, as the client's `--database` did.
struct Session {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.password);
    }
}

impl Session {
    fn checked(
        host: &str,
        port: u16,
        user: &str,
        password_file: &str,
        catalog: &str,
        database: &str,
    ) -> Result<Self, Failure> {
        checked_session(host, port, user, catalog, MAX_NAME)?;
        let database = name(database, "database")?;
        let password = read_password(password_file, PASSWORD)?;
        Ok(Self {
            host: host.to_owned(),
            port,
            user: user.to_owned(),
            password,
            database,
        })
    }

    fn open(&self, code: &'static str) -> Result<Client, Failure> {
        Client::open(
            Engine::Mysql,
            &self.host,
            self.port,
            &self.user,
            &self.password,
            &self.database,
            code,
        )
    }
}

fn connect(input: &DumpInput) -> Result<Session, Failure> {
    Session::checked(
        &input.host,
        input.port,
        &input.user,
        &input.password_file,
        &input.catalog,
        &input.database,
    )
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

fn connect_restore(input: &RestoreInput) -> Result<Session, Failure> {
    Session::checked(
        &input.host,
        input.port,
        &input.user,
        &input.password_file,
        &input.catalog,
        &input.database,
    )
}

fn read_live(client: &mut Client, database: &str, code: &'static str) -> Result<Live, Failure> {
    client.exec("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    client.exec("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
    let listed = client.exec(&format!("SELECT table_name, engine, IFNULL(table_collation, '') FROM information_schema.tables WHERE table_schema = '{database}' AND table_type = 'BASE TABLE' ORDER BY table_name"))?;
    if listed.len() > MAX_TABLES {
        return Err(too_many_tables(code));
    }
    let mut names = Vec::new();
    let mut tables = Vec::new();
    let mut admitted = true;
    let mut previous = String::new();
    for row in listed {
        let (name, engine, collation) = table_row(&row, code)?;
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
    })
}

fn table_row(row: &[String], code: &'static str) -> Result<(String, String, String), Failure> {
    let [name, engine, collation] = row else {
        return Err(unreadable(code));
    };
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    Ok((name.clone(), engine.clone(), collation.clone()))
}

fn read_table(
    client: &mut Client,
    database: &str,
    table: &str,
    engine: &str,
    collation: &str,
    code: &'static str,
) -> Result<Option<ShotTable>, Failure> {
    if engine != "InnoDB" || !collation_name(collation) {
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
        match admit_column(row, &columns, code)? {
            Some(column) => columns.push(column),
            None => return Ok(None),
        }
    }
    let rows = read_rows(client, database, table, &columns, code)?;
    Ok(Some(ShotTable {
        name: table.to_owned(),
        collation: collation.to_owned(),
        columns,
        rows,
    }))
}

fn admit_column(
    row: &[String],
    columns: &[ShotColumn],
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
        || !column_collation_fits(kind, column_collation)
        || columns.iter().any(|column| column.name == *name)
    {
        return Ok(None);
    }
    Ok(Some(ShotColumn {
        name: name.clone(),
        kind: kind.clone(),
        collation: column_collation.clone(),
    }))
}

/// A text column keeps the collation the source reported. Any other type keeps none.
fn column_collation_fits(kind: &str, collation: &str) -> bool {
    if matches!(kind, "text" | "tinytext" | "mediumtext" | "longtext") {
        collation_name(collation)
    } else {
        collation.is_empty()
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
    current: &[String],
    retired: &[String],
    staging: &[String],
    shot: &Shot,
) -> Result<(), Failure> {
    for (table, stage) in shot.tables.iter().zip(staging) {
        let defs = table
            .columns
            .iter()
            .map(column_sql)
            .collect::<Vec<_>>()
            .join(", ");
        client.exec(&format!(
            "CREATE TABLE `{database}`.`{stage}` ({defs}) ENGINE=InnoDB COLLATE={}",
            table.collation
        ))?;
        if !table.rows.is_empty() {
            client.exec(&insert_sql(database, stage, table))?;
        }
        if !staged_matches(client, database, stage, table)? {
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

fn column_sql(column: &ShotColumn) -> String {
    if column.collation.is_empty() {
        format!("`{}` {}", column.name, column.kind)
    } else {
        format!(
            "`{}` {} COLLATE {}",
            column.name, column.kind, column.collation
        )
    }
}

fn staged_matches(
    client: &mut Client,
    database: &str,
    stage: &str,
    table: &ShotTable,
) -> Result<bool, Failure> {
    let rows = client.exec(&format!(
        "SELECT engine, IFNULL(table_collation, '') FROM information_schema.tables WHERE table_schema = '{database}' AND table_name = '{stage}'"
    ))?;
    let [row] = rows.as_slice() else {
        return Err(unreadable(RESTORE_FAILED));
    };
    let [engine, collation] = row.as_slice() else {
        return Err(unreadable(RESTORE_FAILED));
    };
    let Some(found) = read_table(client, database, stage, engine, collation, RESTORE_FAILED)?
    else {
        return Ok(false);
    };
    Ok(found.collation == table.collation
        && found.columns == table.columns
        && found.rows == table.rows)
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
    session: &Session,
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
    let mut client = session.open(RESTORE_FAILED)?;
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
