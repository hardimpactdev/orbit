//! Snapshot file, private publication, and one client session shared by `mysql` and `psql`.
//!
//! The file records the engine and the source database. The client is one process: a statement, then
//! `SELECT '.snap-end.'`, so an empty answer is not an empty line. A failure reports a status or SQLSTATE and not the
//! client's text.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use serde::Serialize;

use crate::Failure;

const MAX_SNAPSHOT: usize = 8 * 1024 * 1024;
pub(crate) const MAX_TABLES: usize = 128;
pub(crate) const MAX_COLUMNS: usize = 32;
pub(crate) const MAX_ROWS: usize = 10_000;
const SENTINEL: &str = ".snap-end.";
static NEXT_PART: AtomicU64 = AtomicU64::new(1);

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

/// One base table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShotTable {
    pub name: String,
    pub columns: Vec<ShotColumn>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// One column's name and the plain type the snapshot can restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShotColumn {
    pub name: String,
    pub kind: String,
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
    engine: &str,
    source: &str,
    shot: &Shot,
    max_name: usize,
    type_ok: fn(&str) -> bool,
) -> Result<Vec<u8>, ()> {
    if !matches!(engine, "mysql" | "postgres") || !identifier(source, max_name) {
        return Err(());
    }
    if shot.tables.len() > MAX_TABLES {
        return Err(());
    }
    let mut text = format!("DBSNAP 1\n{engine}\n{source}\n{}\n", shot.tables.len());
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
        let mut seen = BTreeSet::new();
        for column in &table.columns {
            if !identifier(&column.name, max_name)
                || !type_ok(&column.kind)
                || !seen.insert(column.name.as_str())
            {
                return Err(());
            }
            let _ = writeln!(text, "{}\t{}", column.name, column.kind);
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
    let columns = number(lines.next().ok_or(())?)?;
    if columns == 0 || columns > MAX_COLUMNS {
        return Err(());
    }
    let mut defs = Vec::new();
    let mut seen = BTreeSet::new();
    for _ in 0..columns {
        let line = lines.next().ok_or(())?;
        let Some((column, kind)) = line.split_once('\t') else {
            return Err(());
        };
        if !identifier(column, max_name)
            || !type_ok(kind)
            || kind.contains('\t')
            || !seen.insert(column)
        {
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
        body.push(decode_row(lines.next().ok_or(())?, defs.len())?);
    }
    Ok(ShotTable {
        name,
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

/// Splits one batch line on real tabs and unescapes a field. A tab written as the two bytes `\t` stays inside the field.
pub(crate) fn split_batch(line: &str) -> Result<Vec<String>, ()> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut chars = line.chars();
    while let Some(char) = chars.next() {
        if char == '\\' {
            match chars.next() {
                Some('\\') => field.push('\\'),
                Some('t') => field.push('\t'),
                Some('n') => field.push('\n'),
                Some('r') => field.push('\r'),
                Some('0') => field.push('\0'),
                Some('b') => field.push('\u{8}'),
                Some('Z') => field.push('\u{1a}'),
                Some(other) => {
                    field.push('\\');
                    field.push(other);
                }
                None => return Err(()),
            }
        } else if char == '\t' {
            fields.push(std::mem::take(&mut field));
        } else {
            field.push(char);
        }
    }
    fields.push(field);
    Ok(fields)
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
            if meta.permissions().mode() & 0o777 == 0o600 {
                return Ok(dumped(bytes, 0));
            }
            return Err(Failure::new(code, "the snapshot file is not private"));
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

/// Reads a snapshot after its digest, engine and source match. A link, a mismatch, or a bad file never reaches a client.
pub(crate) fn load_snapshot(
    path: &str,
    digest: &str,
    engine: &str,
    source: &str,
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
    if decoded.engine != engine {
        return Err(Failure::new(
            codes.engine,
            "the snapshot engine does not match",
        ));
    }
    if decoded.source != source {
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

/// The detail of a client failure: the exit status and, when the text has one, the SQLSTATE. The client's own text stays out.
pub(crate) fn status_detail(program: &str, status: &str, stderr: &str) -> String {
    match sqlstate(stderr) {
        Some(state) => format!("{program} exited {status} SQLSTATE {state}"),
        None => format!("{program} exited {status}"),
    }
}

fn sqlstate(text: &str) -> Option<String> {
    for (marker, skip) in [("SQLSTATE", 8), ("ERROR:", 6)] {
        if let Some(found) = state_after(text, marker, skip) {
            return Some(found);
        }
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 6 < bytes.len() {
        if bytes[index] == b'(' && bytes[index + 6] == b')' {
            let code = &text[index + 1..index + 6];
            if code
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
            {
                return Some(code.to_owned());
            }
        }
        index += 1;
    }
    None
}

fn state_after(text: &str, marker: &str, skip: usize) -> Option<String> {
    let start = text.find(marker)? + skip;
    let rest = text[start..].trim_start_matches([' ', ':']);
    let code: String = rest
        .chars()
        .take_while(|char| char.is_ascii_digit() || char.is_ascii_uppercase())
        .collect();
    if code.len() == 5 {
        Some(code)
    } else {
        None
    }
}

/// One `mysql` or `psql` process. Each statement's answer ends at the sentinel line.
pub(crate) struct Client {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<std::process::ChildStdout>>,
    stderr: Option<Receiver<Vec<u8>>>,
    program: &'static str,
    code: &'static str,
}

impl Client {
    pub(crate) fn open(
        program: &'static str,
        password_var: &str,
        args: &[String],
        password: &str,
        code: &'static str,
    ) -> Result<Self, Failure> {
        let path = std::env::var("PATH").unwrap_or_else(|_| crate::CLEAN_PATH.to_owned());
        let mut command = Command::new(crate::TIMEOUT);
        command
            .arg("30")
            .arg("/usr/bin/stdbuf")
            .arg("-oL")
            .arg("-eL")
            .arg(program)
            .args(args);
        command
            .env_clear()
            .env("PATH", path)
            .env(password_var, password)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|_| Failure::new(code, format!("{program} cannot start")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Failure::new(code, format!("{program} cannot start")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Failure::new(code, format!("{program} cannot start")))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Failure::new(code, format!("{program} cannot start")))?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut reader = stderr;
            let _ = std::io::Read::read_to_end(&mut reader, &mut buf);
            let _ = sender.send(buf);
        });
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(BufReader::new(stdout)),
            stderr: Some(receiver),
            program,
            code,
        })
    }

    pub(crate) fn exec(&mut self, sql: &str) -> Result<Vec<Vec<String>>, Failure> {
        self.write_statement(sql)?;
        self.write_statement(&format!("SELECT '{SENTINEL}'"))?;
        let mut rows = Vec::new();
        loop {
            let mut line = String::new();
            let read = self
                .stdout
                .as_mut()
                .ok_or_else(|| unreadable(self.code))?
                .read_line(&mut line);
            let Ok(read) = read else {
                return Err(self.died());
            };
            if read == 0 {
                return Err(self.died());
            }
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            if line == SENTINEL {
                break;
            }
            rows.push(split_batch(&line).map_err(|()| unreadable(self.code))?);
        }
        Ok(rows)
    }

    pub(crate) fn close(&mut self) -> Result<(), Failure> {
        self.stdin.take();
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let status = child
            .wait()
            .map_err(|_| Failure::new(self.code, format!("{} cannot start", self.program)))?;
        let stderr = self.take_stderr();
        if status.success() {
            Ok(())
        } else {
            let code = status
                .code()
                .map_or_else(|| "signal".to_owned(), |exit| exit.to_string());
            Err(Failure::new(
                self.code,
                status_detail(self.program, &code, &String::from_utf8_lossy(&stderr)),
            ))
        }
    }

    fn write_statement(&mut self, sql: &str) -> Result<(), Failure> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.died());
        };
        let written = writeln!(stdin, "{sql};");
        if written.is_err() {
            return Err(self.died());
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.died());
        };
        if stdin.flush().is_err() {
            return Err(self.died());
        }
        Ok(())
    }

    fn died(&mut self) -> Failure {
        let status = self.child.take().and_then(|mut child| child.wait().ok());
        let stderr = self.take_stderr();
        let code = status.map_or_else(
            || "signal".to_owned(),
            |exit| {
                exit.code()
                    .map_or_else(|| "signal".to_owned(), |value| value.to_string())
            },
        );
        Failure::new(
            self.code,
            status_detail(self.program, &code, &String::from_utf8_lossy(&stderr)),
        )
    }

    fn take_stderr(&mut self) -> Vec<u8> {
        self.stderr
            .take()
            .and_then(|receiver| receiver.recv().ok())
            .unwrap_or_default()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Barrier, Mutex};

    use super::{publish_with, split_batch, status_detail};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("snap-pub-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    #[test]
    fn split_batch_keeps_an_escaped_tab_inside_a_field() {
        let fields = split_batch("V\t\\\\t\tV\t").expect("line");
        assert_eq!(fields, vec!["V", "\\t", "V", ""]);
        let fields = split_batch("V\t\\t\tV\t").expect("escaped");
        assert_eq!(fields, vec!["V", "\t", "V", ""]);
    }

    #[test]
    fn status_detail_reports_sqlstate_and_drops_the_row() {
        let stderr = "ERROR:  45000: Failing row contains (ROWMARKER9f3a) SQL INSERT INTO t VALUES ('ROWMARKER9f3a')";
        let detail = status_detail("psql", "1", stderr);
        assert_eq!(detail, "psql exited 1 SQLSTATE 45000");
        assert!(!detail.contains("ROWMARKER9f3a"));
        assert!(!detail.contains("INSERT"));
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
