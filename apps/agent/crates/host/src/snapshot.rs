//! Snapshot file, private publication, and one sqlx session shared by `mysql.dump`/`restore` and `postgres.dump`/`restore`.
//!
//! The file records the engine, the source server, the source connection and the source database. The session runs in the
//! executor's own process: no client program starts. A failure reports what failed and the server's SQLSTATE, never the
//! server's text, which can quote a row.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Read as _, Write};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::Failure;

const MAX_SNAPSHOT: usize = 8 * 1024 * 1024;
pub(crate) const MAX_TABLES: usize = 128;
pub(crate) const MAX_COLUMNS: usize = 32;
pub(crate) const MAX_ROWS: usize = 10_000;
/// `O_NONBLOCK`: a FIFO swapped in for the file never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `ELOOP`: an `O_NOFOLLOW` open met a link.
const LOOP: i32 = 40;
static NEXT_PART: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
thread_local! {
    static AFTER_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Runs the test hook after the snapshot path is open and before that descriptor is judged.
fn after_open() {
    #[cfg(test)]
    if let Some(hook) = AFTER_OPEN.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
}

/// The bytes a dump wrote, and whether the file changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dumped {
    /// The SHA-256 of the snapshot file.
    pub sha256: String,
    /// The file's size.
    pub bytes: u64,
    /// 0 when the path already held these bytes at mode `0600`, else 1.
    pub changes: u32,
}

/// One database's tables, in name order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shot {
    pub tables: Vec<ShotTable>,
}

/// One base table. `collation` is the MySQL table collation, and empty for PostgreSQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShotTable {
    pub name: String,
    pub collation: String,
    pub columns: Vec<ShotColumn>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// One column's name, plain type, and collation. The collation is empty when the column has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShotColumn {
    pub name: String,
    pub kind: String,
    pub collation: String,
}

/// The server, connection and database a snapshot was read from.
pub(crate) struct Origin<'a> {
    pub engine: &'a str,
    pub server: &'a str,
    pub connection: &'a str,
    pub database: &'a str,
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

/// A Database server or connection slug: lowercase letters, digits and single hyphens, at most 63 bytes.
pub(crate) fn slug(value: &str) -> bool {
    let mut parts = value.split('-');
    match parts.next() {
        Some(first) if !first.is_empty() && value.len() <= 63 => {
            let part = |text: &str| {
                !text.is_empty()
                    && text
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            };
            part(first) && parts.all(part)
        }
        _ => false,
    }
}

/// `label` is `server` or `connection`. Anything else fails `host.input_invalid`.
pub(crate) fn checked_slug(value: &str, label: &str) -> Result<String, Failure> {
    if slug(value) {
        Ok(value.to_owned())
    } else {
        Err(crate::invalid(&format!("{label} is not a slug")))
    }
}

/// A MySQL collation name: letters, digits and `_`, at most 64 bytes.
pub(crate) fn collation_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn mysql_textual(kind: &str) -> bool {
    matches!(kind, "text" | "tinytext" | "mediumtext" | "longtext")
}

fn table_collation_ok(engine: &str, collation: &str) -> bool {
    match engine {
        "mysql" => collation_name(collation),
        "postgres" => collation.is_empty(),
        _ => false,
    }
}

fn column_collation_ok(engine: &str, kind: &str, collation: &str) -> bool {
    match engine {
        "mysql" if mysql_textual(kind) => collation_name(collation),
        "mysql" | "postgres" => collation.is_empty(),
        _ => false,
    }
}

fn stored_collation(value: &str) -> bool {
    value.is_empty() || collation_name(value)
}

fn shot_matches_engine(engine: &str, shot: &Shot) -> bool {
    shot.tables.iter().all(|table| {
        table_collation_ok(engine, &table.collation)
            && table
                .columns
                .iter()
                .all(|column| column_collation_ok(engine, &column.kind, &column.collation))
    })
}

/// A `MySQL` column type this snapshot can restore: a bare name, with no width and no attribute.
pub(crate) fn mysql_type(value: &str) -> bool {
    matches!(
        value,
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "bigint"
            | "text"
            | "tinytext"
            | "mediumtext"
            | "longtext"
            | "date"
            | "datetime"
            | "timestamp"
    )
}

/// A `PostgreSQL` column type this snapshot can restore, with no modifier.
pub(crate) fn postgres_type(value: &str) -> bool {
    matches!(
        value,
        "smallint"
            | "integer"
            | "bigint"
            | "boolean"
            | "text"
            | "date"
            | "timestamp without time zone"
    )
}

pub(crate) fn encode_snapshot(
    origin: &Origin<'_>,
    shot: &Shot,
    max_name: usize,
    type_ok: fn(&str) -> bool,
) -> Result<Vec<u8>, ()> {
    if !matches!(origin.engine, "mysql" | "postgres")
        || !slug(origin.server)
        || !slug(origin.connection)
        || !identifier(origin.database, max_name)
    {
        return Err(());
    }
    if shot.tables.len() > MAX_TABLES {
        return Err(());
    }
    let mut text = format!(
        "DBSNAP 1\n{}\n{}\n{}\n{}\n{}\n",
        origin.engine,
        origin.server,
        origin.connection,
        origin.database,
        shot.tables.len()
    );
    let mut previous = String::new();
    for table in &shot.tables {
        if table.name.as_str() <= previous.as_str() || !identifier(&table.name, max_name) {
            return Err(());
        }
        previous.clone_from(&table.name);
        if table.columns.is_empty()
            || table.columns.len() > MAX_COLUMNS
            || table.rows.len() > MAX_ROWS
            || !table_collation_ok(origin.engine, &table.collation)
        {
            return Err(());
        }
        let _ = writeln!(text, "{}", table.name);
        let _ = writeln!(text, "{}", table.collation);
        let _ = writeln!(text, "{}", table.columns.len());
        let mut seen = BTreeSet::new();
        for column in &table.columns {
            if !identifier(&column.name, max_name)
                || !type_ok(&column.kind)
                || !column_collation_ok(origin.engine, &column.kind, &column.collation)
                || !seen.insert(column.name.as_str())
            {
                return Err(());
            }
            let _ = writeln!(
                text,
                "{}\t{}\t{}",
                column.name, column.kind, column.collation
            );
        }
        let _ = writeln!(text, "{}", table.rows.len());
        for row in &table.rows {
            if row.len() != table.columns.len() {
                return Err(());
            }
            let _ = write!(text, "{}", row.len());
            for value in row {
                text.push('\t');
                match value {
                    None => text.push_str("\\N"),
                    Some(field) => text.push_str(&hex_encode(field)),
                }
            }
            text.push('\n');
        }
    }
    let bytes = text.into_bytes();
    if bytes.len() > MAX_SNAPSHOT {
        return Err(());
    }
    Ok(bytes)
}

pub(crate) struct Decoded {
    pub engine: String,
    pub server: String,
    pub connection: String,
    pub source: String,
    pub shot: Shot,
}

pub(crate) fn decode_snapshot(
    bytes: &[u8],
    max_name: usize,
    type_ok: fn(&str) -> bool,
) -> Result<Decoded, ()> {
    if bytes.len() > MAX_SNAPSHOT {
        return Err(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let mut lines = text.split('\n');
    if lines.next() != Some("DBSNAP 1") {
        return Err(());
    }
    let engine = lines.next().ok_or(())?.to_owned();
    if !matches!(engine.as_str(), "mysql" | "postgres") {
        return Err(());
    }
    let server = lines.next().ok_or(())?.to_owned();
    let connection = lines.next().ok_or(())?.to_owned();
    if !slug(&server) || !slug(&connection) {
        return Err(());
    }
    let source = lines.next().ok_or(())?.to_owned();
    if !identifier(&source, max_name) {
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
    Ok(Decoded {
        engine,
        server,
        connection,
        source,
        shot: Shot { tables },
    })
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
    let collation = lines.next().ok_or(())?.to_owned();
    if !stored_collation(&collation) {
        return Err(());
    }
    let columns = number(lines.next().ok_or(())?)?;
    if columns == 0 || columns > MAX_COLUMNS {
        return Err(());
    }
    let mut defs = Vec::new();
    let mut seen = BTreeSet::new();
    for _ in 0..columns {
        let line = lines.next().ok_or(())?;
        let mut parts = line.split('\t');
        let Some(column) = parts.next() else {
            return Err(());
        };
        let Some(kind) = parts.next() else {
            return Err(());
        };
        let Some(column_collation) = parts.next() else {
            return Err(());
        };
        if parts.next().is_some()
            || !identifier(column, max_name)
            || !type_ok(kind)
            || !stored_collation(column_collation)
            || !seen.insert(column)
        {
            return Err(());
        }
        defs.push(ShotColumn {
            name: column.to_owned(),
            kind: kind.to_owned(),
            collation: column_collation.to_owned(),
        });
    }
    let rows = number(lines.next().ok_or(())?)?;
    if rows > MAX_ROWS {
        return Err(());
    }
    let mut body = Vec::new();
    for _ in 0..rows {
        body.push(decode_row(lines.next().ok_or(())?, defs.len())?);
    }
    Ok(ShotTable {
        name,
        collation,
        columns: defs,
        rows: body,
    })
}

fn decode_row(line: &str, columns: usize) -> Result<Vec<Option<String>>, ()> {
    let mut parts = line.split('\t');
    let count = number(parts.next().ok_or(())?)?;
    let mut values = Vec::new();
    for field in parts {
        values.push(decode_field(field)?);
    }
    if count != columns || values.len() != columns {
        return Err(());
    }
    Ok(values)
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

pub(crate) fn decode_hex_field(field: &str) -> Result<String, ()> {
    decode_field(field)?.ok_or(())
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

/// One result row of flag/hex pairs: `N` is SQL null and `V` is the hex text of the value.
pub(crate) fn parse_flagged_row(
    row: &[String],
    columns: usize,
    code: &'static str,
) -> Result<Vec<Option<String>>, Failure> {
    if row.len() != columns * 2 {
        return Err(unreadable(code));
    }
    let mut values = Vec::new();
    let mut index = 0;
    while index < row.len() {
        let flag = row[index].as_str();
        let field = &row[index + 1];
        index += 2;
        match flag {
            "N" => values.push(None),
            "V" => values.push(Some(
                decode_hex_field(field).map_err(|()| unreadable(code))?,
            )),
            _ => return Err(unreadable(code)),
        }
    }
    Ok(values)
}

fn rename_paths(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Writes the snapshot beside `path` and renames it over the path when the bytes differ.
pub(crate) fn publish_snapshot(
    path: &str,
    bytes: &[u8],
    code: &'static str,
) -> Result<Dumped, Failure> {
    publish_with(path, bytes, code, rename_paths)
}

pub(crate) fn publish_with(
    path: &str,
    bytes: &[u8],
    code: &'static str,
    rename: impl for<'a, 'b> FnOnce(&'a Path, &'b Path) -> std::io::Result<()>,
) -> Result<Dumped, Failure> {
    if !crate::absolute(path) {
        return Err(crate::invalid("path is not an absolute path"));
    }
    let target = Path::new(path);
    match open_held(target) {
        Ok(Some(held)) if held.bytes == bytes => {
            if held.mode == 0o600 {
                return Ok(dumped(bytes, 0));
            }
            return Err(Failure::new(code, "the snapshot file is not private"));
        }
        Ok(_) => {}
        Err(OpenError::Link) => return Err(Failure::new(code, "the snapshot path is a link")),
        Err(OpenError::NotFile) => {
            return Err(Failure::new(code, "the snapshot path is not a file"));
        }
        Err(OpenError::Read) => {
            return Err(Failure::new(code, "the snapshot path cannot be read"));
        }
    }
    let scratch = scratch_path(target, code)?;
    let mut part = Part {
        path: scratch,
        armed: false,
    };
    let failed = || Failure::new(code, "the snapshot path cannot be written");
    let fd = rustix::fs::open(
        &part.path,
        rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::EXCL
            | rustix::fs::OFlags::WRONLY
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::from_raw_mode(0o600),
    )
    .map_err(|_| failed())?;
    part.armed = true;
    rustix::fs::fchmod(&fd, rustix::fs::Mode::from_raw_mode(0o600)).map_err(|_| failed())?;
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes).map_err(|_| failed())?;
    file.sync_all().map_err(|_| failed())?;
    drop(file);
    rename(&part.path, target).map_err(|_| failed())?;
    part.armed = false;
    Ok(dumped(bytes, 1))
}

struct Held {
    bytes: Vec<u8>,
    mode: u32,
}

enum OpenError {
    Link,
    NotFile,
    Read,
}

/// The plain file at `target`, from one descriptor opened without following a link. The mode and the bytes both come
/// from that descriptor. `Ok(None)` when the path is missing.
fn open_held(target: &Path) -> Result<Option<Held>, OpenError> {
    let opened = std::fs::File::options()
        .read(true)
        .custom_flags(crate::fs::NOFOLLOW | NONBLOCK)
        .open(target);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(LOOP) => return Err(OpenError::Link),
        Err(_) => return Err(OpenError::Read),
    };
    after_open();
    let meta = file.metadata().map_err(|_| OpenError::Read)?;
    if !meta.file_type().is_file() {
        return Err(OpenError::NotFile);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|_| OpenError::Read)?;
    Ok(Some(Held {
        bytes,
        mode: meta.permissions().mode() & 0o777,
    }))
}

fn scratch_path(target: &Path, code: &'static str) -> Result<PathBuf, Failure> {
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| Failure::new(code, "the snapshot path cannot be written"))?;
    let base = target
        .file_name()
        .and_then(|item| item.to_str())
        .ok_or_else(|| Failure::new(code, "the snapshot path cannot be written"))?;
    let n = NEXT_PART.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".{base}.{}.{n}.part", std::process::id())))
}

struct Part {
    path: PathBuf,
    armed: bool,
}

impl Drop for Part {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn dumped(bytes: &[u8], changes: u32) -> Dumped {
    Dumped {
        sha256: crate::sha256(bytes),
        bytes: u64::try_from(bytes.len()).expect("a snapshot length fits in u64"),
        changes,
    }
}

/// The failure codes `load_snapshot` returns before a client starts.
#[derive(Clone, Copy)]
pub(crate) struct SnapshotCodes {
    /// The file is a link, missing, or not this snapshot.
    pub corrupt: &'static str,
    /// The digest does not match the file.
    pub digest: &'static str,
    /// The file names another engine.
    pub engine: &'static str,
    /// The file names another source database.
    pub source: &'static str,
}

/// Reads a snapshot after its digest, engine, server, connection and database match. A link, a mismatch, or a bad file
/// never reaches a client.
pub(crate) fn load_snapshot(
    path: &str,
    digest: &str,
    origin: &Origin<'_>,
    max_name: usize,
    type_ok: fn(&str) -> bool,
    codes: SnapshotCodes,
) -> Result<Shot, Failure> {
    if !crate::absolute(path) {
        return Err(crate::invalid("path is not an absolute path"));
    }
    if !crate::DIGEST.is_match(digest) {
        return Err(crate::invalid("sha256 is not a digest"));
    }
    let target = Path::new(path);
    let meta = std::fs::symlink_metadata(target)
        .map_err(|_| Failure::new(codes.corrupt, "the snapshot cannot be read"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Failure::new(codes.corrupt, "the snapshot cannot be read"));
    }
    if meta.len() > u64::try_from(MAX_SNAPSHOT).expect("the snapshot limit fits in u64") {
        return Err(Failure::new(codes.corrupt, "the snapshot cannot be read"));
    }
    let bytes = std::fs::read(target)
        .map_err(|_| Failure::new(codes.corrupt, "the snapshot cannot be read"))?;
    if crate::sha256(&bytes) != digest {
        return Err(Failure::new(
            codes.digest,
            "the snapshot digest does not match",
        ));
    }
    let decoded = decode_snapshot(&bytes, max_name, type_ok)
        .map_err(|()| Failure::new(codes.corrupt, "the snapshot cannot be read"))?;
    if decoded.engine != origin.engine {
        return Err(Failure::new(
            codes.engine,
            "the snapshot engine does not match",
        ));
    }
    if !shot_matches_engine(&decoded.engine, &decoded.shot) {
        return Err(Failure::new(codes.corrupt, "the snapshot cannot be read"));
    }
    if decoded.server != origin.server
        || decoded.connection != origin.connection
        || decoded.source != origin.database
    {
        return Err(Failure::new(
            codes.source,
            "the snapshot source does not match",
        ));
    }
    Ok(decoded.shot)
}

pub(crate) const SCHEMA_UNSUPPORTED: &str = "the schema is not one a snapshot can restore";

pub(crate) fn too_many_tables(code: &'static str) -> Failure {
    Failure::new(code, "the database has more tables than a snapshot holds")
}

pub(crate) fn too_many_rows(code: &'static str) -> Failure {
    Failure::new(code, "the table has more rows than a snapshot holds")
}

pub(crate) fn unreadable(code: &'static str) -> Failure {
    Failure::new(code, "the client answer cannot be read")
}

/// The engine of one snapshot session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Engine {
    Mysql,
    Postgres,
}

impl Engine {
    fn name(self) -> &'static str {
        match self {
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
        }
    }
}

/// How long one session may take, as the client's own bound did before (`timeout 30`).
const SESSION_SECONDS: u64 = 30;

/// The detail of a session failure: what failed and, when the server answered with one, the SQLSTATE. The server's own
/// text, which can quote a row or the statement, stays out.
pub(crate) fn session_detail(engine: Engine, what: &str, error: &sqlx::Error) -> String {
    match error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
    {
        Some(state) if sqlstate_shaped(&state) => {
            format!("{} {what} SQLSTATE {state}", engine.name())
        }
        _ => format!("{} {what}", engine.name()),
    }
}

/// Five digits or upper-case letters, as a SQLSTATE is.
fn sqlstate_shaped(state: &str) -> bool {
    state.len() == 5
        && state
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
}

enum Connection {
    My(sqlx::mysql::MySqlConnection),
    Pg(sqlx::postgres::PgConnection),
}

/// One database session over sqlx, in the executor's own process. Each statement is sent as text through the simple query
/// protocol, and each answer comes back as rows of text fields, as the server renders them. A failed statement ends the
/// session, as the client's `ON_ERROR_STOP` and batch mode did: every later statement fails, and dropping the session
/// closes the connection, so the server rolls back an open transaction.
pub(crate) struct Client {
    // Declared before the runtime: the connection drops first, inside it.
    connection: Option<Connection>,
    runtime: tokio::runtime::Runtime,
    deadline: tokio::time::Instant,
    engine: Engine,
    code: &'static str,
}

impl Client {
    /// Opens one session as `user` on `database` at `host`:`port`. TLS is used when the server offers it, as the clients'
    /// defaults did (`--ssl-mode=PREFERRED`, `sslmode=prefer`). The password stays in this process.
    pub(crate) fn open(
        engine: Engine,
        host: &str,
        port: u16,
        user: &str,
        password: &str,
        database: &str,
        code: &'static str,
    ) -> Result<Self, Failure> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Failure::new(code, format!("{} session cannot start", engine.name())))?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(SESSION_SECONDS);
        let connected = runtime.block_on(async {
            tokio::time::timeout_at(deadline, connect(engine, host, port, user, password, database)).await
        });
        let connection = match connected {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => {
                return Err(Failure::new(code, session_detail(engine, "login failed", &error)))
            }
            Err(_) => {
                return Err(Failure::new(code, format!("{} login timed out", engine.name())))
            }
        };
        Ok(Self {
            connection: Some(connection),
            runtime,
            deadline,
            engine,
            code,
        })
    }

    /// Runs one statement and answers its rows, each a list of text fields. A `NULL` field reads as the clients printed it:
    /// `NULL` for `MySQL`, the empty string for `PostgreSQL`.
    pub(crate) fn exec(&mut self, sql: &str) -> Result<Vec<Vec<String>>, Failure> {
        let Some(mut connection) = self.connection.take() else {
            return Err(Failure::new(self.code, format!("{} session ended", self.engine.name())));
        };
        let engine = self.engine;
        let answered = self.runtime.block_on(async {
            tokio::time::timeout_at(self.deadline, run(&mut connection, sql)).await
        });
        match answered {
            Ok(Ok(rows)) => {
                self.connection = Some(connection);
                rows.ok_or_else(|| unreadable(self.code))
            }
            Ok(Err(error)) => {
                self.discard(connection);
                Err(Failure::new(self.code, session_detail(engine, "statement failed", &error)))
            }
            Err(_) => {
                self.discard(connection);
                Err(Failure::new(self.code, format!("{} session timed out", engine.name())))
            }
        }
    }

    /// Ends the session. A session a failed statement ended has nothing left to close.
    pub(crate) fn close(&mut self) -> Result<(), Failure> {
        let Some(connection) = self.connection.take() else {
            return Ok(());
        };
        let closed = self.runtime.block_on(async {
            tokio::time::timeout_at(self.deadline, async {
                match connection {
                    Connection::My(connection) => sqlx::Connection::close(connection).await,
                    Connection::Pg(connection) => sqlx::Connection::close(connection).await,
                }
            })
            .await
        });
        match closed {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Failure::new(self.code, session_detail(self.engine, "close failed", &error))),
            Err(_) => Err(Failure::new(self.code, format!("{} session timed out", self.engine.name()))),
        }
    }

    /// Drops a connection without a goodbye, inside the runtime that owns its socket.
    fn discard(&self, connection: Connection) {
        let _entered = self.runtime.enter();
        drop(connection);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            self.discard(connection);
        }
    }
}

async fn connect(
    engine: Engine,
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    database: &str,
) -> Result<Connection, sqlx::Error> {
    use sqlx::ConnectOptions as _;
    Ok(match engine {
        Engine::Mysql => Connection::My(
            sqlx::mysql::MySqlConnectOptions::new()
                .host(host)
                .port(port)
                .username(user)
                .password(password)
                .database(database)
                .ssl_mode(sqlx::mysql::MySqlSslMode::Preferred)
                // Keep the server's time zone, as the client did: sqlx would set `+00:00`, which changes how a
                // `TIMESTAMP` column reads and how a restored one is stored.
                .timezone(None)
                .disable_statement_logging()
                .connect()
                .await?,
        ),
        Engine::Postgres => Connection::Pg(
            sqlx::postgres::PgConnectOptions::new()
                .host(host)
                .port(port)
                .username(user)
                .password(password)
                .database(database)
                .ssl_mode(sqlx::postgres::PgSslMode::Prefer)
                .disable_statement_logging()
                .connect()
                .await?,
        ),
    })
}

/// One statement through the simple query protocol. `None` when a field is not UTF-8 text.
async fn run(connection: &mut Connection, sql: &str) -> Result<Option<Vec<Vec<String>>>, sqlx::Error> {
    let statement = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()));
    Ok(match connection {
        Connection::My(connection) => text_rows(&statement.fetch_all(connection).await?, "NULL"),
        Connection::Pg(connection) => text_rows(&statement.fetch_all(connection).await?, ""),
    })
}

fn text_rows<R: sqlx::Row>(rows: &[R], null: &str) -> Option<Vec<Vec<String>>>
where
    usize: sqlx::ColumnIndex<R>,
    for<'r> Option<String>: sqlx::Decode<'r, R::Database>,
{
    rows.iter()
        .map(|row| {
            (0..row.len())
                .map(|index| {
                    row.try_get_unchecked::<Option<String>, _>(index)
                        .ok()
                        .map(|field| field.unwrap_or_else(|| null.to_owned()))
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Barrier, Mutex};

    use super::{publish_with, sqlstate_shaped};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("snap-pub-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    #[test]
    fn only_a_sqlstate_shaped_code_reaches_a_detail() {
        assert!(sqlstate_shaped("23502"));
        assert!(sqlstate_shaped("HY000"));
        assert!(sqlstate_shaped("28P01"));
        assert!(!sqlstate_shaped("2350"));
        assert!(!sqlstate_shaped("hy000"));
        assert!(!sqlstate_shaped("ROWMARKER9f3a"));
    }


    #[test]
    fn a_failed_rename_removes_the_private_temp_file() {
        let dir = scratch("rename");
        let target = dir.join("db.snap");
        let bytes = b"DBSNAP 1\nmysql\napp\n0\n";
        let error = publish_with(
            target.to_str().expect("path"),
            bytes,
            "mysql.dump_failed",
            |from, _to| {
                let mode = std::fs::metadata(from).expect("temp").permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
                assert_eq!(std::fs::read(from).expect("bytes"), bytes);
                Err(std::io::Error::other("rename failed"))
            },
        )
        .expect_err("rename");
        assert_eq!(error.detail, "the snapshot path cannot be written");
        assert!(!target.exists());
        assert_eq!(part_files(&dir).len(), 0);
    }

    #[test]
    fn simultaneous_publishes_use_distinct_private_files() {
        let dir = scratch("race");
        let target = dir.join("db.snap");
        let path = target.to_str().expect("path").to_owned();
        let seen = Mutex::new(Vec::new());
        let barrier = Barrier::new(2);
        let left: &[u8] = b"one-payload-aaaa";
        let right: &[u8] = b"two-payload-bbbb";
        std::thread::scope(|scope| {
            for bytes in [left, right] {
                let path = path.clone();
                let seen = &seen;
                let barrier = &barrier;
                scope.spawn(move || {
                    publish_with(&path, bytes, "mysql.dump_failed", |from, to| {
                        let mode =
                            std::fs::metadata(from).expect("temp").permissions().mode() & 0o777;
                        let read = std::fs::read(from).expect("temp");
                        seen.lock()
                            .expect("seen")
                            .push((from.to_path_buf(), read, mode));
                        barrier.wait();
                        std::fs::rename(from, to)
                    })
                    .expect("publish");
                });
            }
        });
        let seen = seen.into_inner().expect("seen");
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0].0, seen[1].0);
        assert_eq!(seen[0].2, 0o600);
        assert_eq!(seen[1].2, 0o600);
        let mut payloads = [seen[0].1.clone(), seen[1].1.clone()];
        payloads.sort();
        assert_eq!(payloads[0], left);
        assert_eq!(payloads[1], right);
        let final_bytes = std::fs::read(&target).expect("final");
        assert!(final_bytes.as_slice() == left || final_bytes.as_slice() == right);
        assert_eq!(part_files(&dir).len(), 0);
        assert!(!dir.join(".db.snap.snapshot").exists());
    }

    #[test]
    fn an_identical_file_must_already_be_private() {
        let dir = scratch("mode");
        let target = dir.join("db.snap");
        let path = target.to_str().expect("path");
        let bytes = b"DBSNAP 1\nmysql\napp\n0\n";
        assert_eq!(
            publish_with(path, bytes, "mysql.dump_failed", rename)
                .expect("write")
                .changes,
            1
        );
        assert_eq!(
            publish_with(path, bytes, "mysql.dump_failed", rename)
                .expect("same")
                .changes,
            0
        );
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).expect("mode");
        let error = publish_with(path, bytes, "mysql.dump_failed", rename).expect_err("open");
        assert_eq!(error.detail, "the snapshot file is not private");
        assert_eq!(std::fs::read(&target).expect("bytes"), bytes);
        assert_eq!(
            std::fs::metadata(&target)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).expect("mode");
        assert_eq!(
            publish_with(path, bytes, "mysql.dump_failed", rename)
                .expect("private")
                .changes,
            0
        );
    }

    #[test]
    fn a_rotation_cannot_pair_the_old_mode_with_the_new_bytes() {
        let dir = scratch("rotate");
        let target = dir.join("db.snap");
        let path = target.to_str().expect("path").to_owned();
        let published = b"DBSNAP 1\nmysql\nalpha\nalpha-app\napp\n0\n".to_vec();
        std::fs::write(&target, b"private-old-bytes").expect("old");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).expect("mode");
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&ran);
        super::AFTER_OPEN.with(|slot| {
            let path = path.clone();
            let body = published.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                std::fs::remove_file(&path).expect("remove");
                std::fs::write(&path, body).expect("replacement");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                    .expect("mode");
            }));
        });
        let dumped = publish_with(&path, &published, "mysql.dump_failed", rename).expect("publish");
        assert!(ran.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(dumped.changes, 1);
        assert_eq!(std::fs::read(&target).expect("bytes"), published);
        assert_eq!(
            std::fs::metadata(&target)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".part"))
            })
            .collect()
    }
}
