//! `dotenv.ensure`: keys of one dotenv file. Lifted from `Site::url_line` of the route family, for any key.
//!
//! With `at`, the file is inside one verified local container. Its user is resolved from that instance's account files, the
//! entry must be a regular file under the read bound, and a changed file is staged beside the path and renamed over it.

use std::fs as stdfs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::at::{self, At};
use crate::fs;
use crate::guest::RegularFile;
use crate::{absolute, invalid, parse, Failure, Ids, System, NAME};

static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").expect("a valid pattern"));

/// The UTF-8 BOM phpdotenv strips from the first line before it reads a name.
const BOM: &[u8] = &[0xef, 0xbb, 0xbf];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    /// The user the file must belong to: a link to another user's file is refused.
    user: String,
    /// Each key's desired value, in order.
    values: Vec<Pair>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    key: String,
    value: String,
}

/// One assignment's first and last line, as phpdotenv groups a multiline value into one entry.
struct Span {
    start: usize,
    end: usize,
}

/// A multiline value that has opened and not yet closed.
struct Opened {
    index: usize,
    line: Vec<u8>,
}

/// How many unescaped quotes close a value: the opening line needs a second quote, a later line needs one.
#[derive(Clone, Copy)]
enum QuoteScan {
    Opening,
    Later,
}

/// The bytes, guest uid, guest gid and mode of one plain file inside the instance.
struct HeldBytes {
    bytes: Vec<u8>,
    uid: u32,
    gid: u32,
    mode: u32,
}

/// Sets each key in an existing file. On the Node, the last `KEY=` line is replaced, or the line is appended. Inside an
/// instance, an existing assignment that holds an unescaped `${` stays, every ordinary duplicate is updated, and every other
/// byte stays. The file keeps its owner and mode, and a missing file fails. Answers `1` when the file changed and `0` on a
/// repeat.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `dotenv.ensure_failed` for a missing file, a file of
/// another user, a guest entry that is not a regular file under the read bound, a refused guest assignment, or a failed write.
pub fn dotenv_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let (body, at) = at::take(input)?;
    let input: Input = parse(&body)?;
    if !absolute(&input.path)
        || !NAME.is_match(&input.user)
        || input.values.is_empty()
        || !input.values.iter().all(|pair| KEY.is_match(&pair.key) && !pair.value.contains(['\n', '\r', '\0']))
    {
        return Err(invalid("dotenv"));
    }
    let mut keys: Vec<&str> = input.values.iter().map(|pair| pair.key.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    if keys.len() != input.values.len() {
        return Err(invalid("a key named twice"));
    }
    match at {
        Some(at) => dotenv_at(system, &input, &at),
        None => dotenv_node(system, &input),
    }
}

/// The file on the Node.
fn dotenv_node(system: &impl System, input: &Input) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("dotenv.ensure_failed", detail);
    let real = stdfs::canonicalize(system.path(&input.path)).map_err(|error| failed(error.to_string()))?;
    let uid = system.user(&input.user).map_err(failed)?;
    let meta = stdfs::metadata(&real).map_err(|error| failed(error.to_string()))?;
    if meta.uid() != uid {
        return Err(failed(not_own(&input.path)));
    }
    let text = stdfs::read_to_string(&real).map_err(|error| failed(error.to_string()))?;
    let Some(content) = revised(&text, &input.values) else {
        return Ok(0);
    };
    fs::replace(&real, content.as_bytes(), Ids { uid: meta.uid(), gid: meta.gid(), mode: meta.mode() & 0o7777 }).map_err(|error| failed(error.to_string()))?;
    if stdfs::read(&real).map_err(|error| failed(error.to_string()))? != content.as_bytes() {
        return Err(failed(format!("{} read-back", input.path)));
    }
    Ok(1)
}

/// The file inside the instance. A path that is not that user's regular file, or that is at least the read bound, fails
/// before a push. The new bytes are written beside the file and renamed over it only when their owner and mode match.
fn dotenv_at(system: &impl System, input: &Input, at: &At) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("dotenv.ensure_failed", detail);
    let guest = at.guest(system).map_err(failed)?;
    let (parent, leaf) = crate::guest::split(&input.path).ok_or_else(|| failed(not_own(&input.path)))?;
    let folder = guest.folder(parent).map_err(failed)?.ok_or_else(|| failed(not_own(&input.path)))?;
    match crate::guest::regular(&folder, leaf, crate::read::STAGED).map_err(failed)? {
        RegularFile::Absent => return Err(failed(not_own(&input.path))),
        RegularFile::Fits => {}
    }
    let held = read_held(system, at, &input.path).map_err(failed)?;
    let owner = crate::account::user_in(system, at, &input.user).map_err(failed)?.ok_or_else(|| failed(not_own(&input.path)))?;
    if held.uid != owner.uid {
        return Err(failed(not_own(&input.path)));
    }
    let Some(content) = edited(&held.bytes, &input.values).map_err(failed)? else {
        return Ok(0);
    };
    at.still(system, &guest).map_err(failed)?;
    stage(system, at, &folder, GuestFile { parent, leaf, path: &input.path }, &held, &content).map_err(failed)?;
    if crate::guest::regular(&folder, leaf, crate::read::STAGED).map_err(failed)? != RegularFile::Fits {
        return Err(failed(format!("{} read-back", input.path)));
    }
    let back = read_held(system, at, &input.path).map_err(failed)?;
    let mode = held.mode & 0o7777;
    if back.bytes != content || back.uid != held.uid || back.gid != held.gid || (back.mode & 0o7777) != mode {
        return Err(failed(format!("{} read-back", input.path)));
    }
    at.still(system, &guest).map_err(failed)?;
    Ok(1)
}

fn not_own(path: &str) -> String {
    format!("{path} is not the user's own file")
}

/// The file at `path` through one bounded `incus file pull --archive`: its bytes and the uid, gid and mode inside the instance.
fn read_held(system: &impl System, at: &At, path: &str) -> Result<HeldBytes, String> {
    at.archived(system, path, Some(crate::read::STAGED), |copy| {
        let (uid, gid, mode) = system.owner_of(copy)?;
        let bytes = std::fs::read(copy).map_err(|error| error.to_string())?;
        Ok(HeldBytes { bytes, uid, gid, mode })
    })?
    .ok_or_else(|| not_own(path))
}

/// Where the guest file sits, and the name of its replacement in the same directory.
#[derive(Clone, Copy)]
struct GuestFile<'a> {
    parent: &'a str,
    leaf: &'a str,
    path: &'a str,
}

/// Writes `content` beside the file, checks that copy's bytes, owner and mode against the live file, and renames it over
/// the file only when they match. A push that stops is discarded, and the live file is not opened for writing.
fn stage(system: &impl System, at: &At, folder: &OwnedFd, place: GuestFile<'_>, held: &HeldBytes, content: &[u8]) -> Result<(), String> {
    let name = crate::guest::temporary(place.leaf);
    let staged = join_path(place.parent, &name);
    let mode = held.mode & 0o7777;
    push_aside(system, at, &staged, content, held, mode)?;
    if !staged_matches(system, at, &staged, place.path, content, held, mode)? {
        let _ = at.delete(system, &staged);
        return Err(format!("{}: the staged file does not match", place.path));
    }
    if let Err(error) = rustix::fs::renameat(folder, name.as_str(), folder, place.leaf) {
        let _ = at.delete(system, &staged);
        return Err(format!("{}: rename: {error}", place.path));
    }
    crate::guest::sync(folder)
}

/// `incus file push` of the replacement. A stopped push is removed, so a partial copy never stays beside the file.
fn push_aside(system: &impl System, at: &At, staged: &str, content: &[u8], held: &HeldBytes, mode: u32) -> Result<(), String> {
    if let Err(error) = at.push(system, staged, content, held.uid, held.gid, mode) {
        let _ = at.delete(system, staged);
        return Err(error);
    }
    Ok(())
}

/// The staged copy holds `content` with the live file's owner and mode, and the live file still has that owner and mode.
fn staged_matches(system: &impl System, at: &At, staged: &str, path: &str, content: &[u8], held: &HeldBytes, mode: u32) -> Result<bool, String> {
    let got = match read_held(system, at, staged) {
        Ok(got) => got,
        Err(error) => {
            let _ = at.delete(system, staged);
            return Err(error);
        }
    };
    let live = match read_held(system, at, path) {
        Ok(live) => live,
        Err(error) => {
            let _ = at.delete(system, staged);
            return Err(error);
        }
    };
    let copy = got.bytes == content && got.uid == held.uid && got.gid == held.gid && (got.mode & 0o7777) == mode;
    let owner = live.uid == held.uid && live.gid == held.gid && (live.mode & 0o7777) == mode;
    Ok(copy && owner)
}

fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" { format!("/{name}") } else { format!("{parent}/{name}") }
}

/// The file with each named key's last line replaced, or the line appended. A value is copied as text, so `$VAR` and
/// `${VAR}` stay those characters. Keys the order does not name stay. `None` when the bytes already hold the keys.
fn revised(text: &str, values: &[Pair]) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut changed = false;
    for pair in values {
        let wanted = format!("{}={}", pair.key, pair.value);
        let prefix = format!("{}=", pair.key);
        match lines.iter().rposition(|line| line.starts_with(&prefix)) {
            Some(index) if lines[index] == wanted => {}
            Some(index) => {
                lines[index] = wanted;
                changed = true;
            }
            None => {
                lines.push(wanted);
                changed = true;
            }
        }
    }
    if !changed {
        return None;
    }
    let mut content = lines.join("\n");
    content.push('\n');
    (content.as_bytes() != text.as_bytes()).then_some(content)
}

/// The guest file with the order's keys applied, or `None` when every byte already matches. An existing assignment whose
/// text holds an unescaped `${` stays. Every ordinary duplicate is replaced. Every byte that is not one of those lines stays,
/// including its line ending. A bare carriage return, an unclosed multiline value, or a multiline value of a named key fails.
fn edited(data: &[u8], values: &[Pair]) -> Result<Option<Vec<u8>>, String> {
    if bare_cr(data) {
        return Err("line endings".to_owned());
    }
    let mut lines: Vec<Vec<u8>> = data.split(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect();
    let found = assignments(&lines)?;
    let mut order: Vec<&Pair> = values.iter().collect();
    order.sort_by(|one, other| one.key.cmp(&other.key));
    let mut appended = Vec::new();
    for pair in order {
        let rendered = format!("{}={}", pair.key, pair.value).into_bytes();
        let Some(spans) = found.get(pair.key.as_bytes()) else {
            appended.push(rendered);
            continue;
        };
        if spans.iter().any(|span| referenced(&lines, span)) {
            continue;
        }
        if let Some(span) = spans.iter().find(|span| span.start != span.end) {
            return Err(format!("line {}", span.start + 1));
        }
        for span in spans {
            let mut next = Vec::new();
            if span.start == 0 && lines[0].starts_with(BOM) {
                next.extend_from_slice(BOM);
            }
            next.extend_from_slice(&rendered);
            if lines[span.start].ends_with(b"\r") {
                next.push(b'\r');
            }
            if lines[span.start] != next {
                lines[span.start] = next;
            }
        }
    }
    if !appended.is_empty() {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(Vec::new());
        }
        lines.pop();
        lines.append(&mut appended);
        lines.push(Vec::new());
    }
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
    }
    Ok((out != data).then_some(out))
}

/// A carriage return that is not the start of a CRLF pair: this editor accepts LF and CRLF files only.
fn bare_cr(data: &[u8]) -> bool {
    data.iter().enumerate().any(|(index, byte)| *byte == b'\r' && data.get(index + 1) != Some(&b'\n'))
}

/// Whether the assignment's own bytes hold an unescaped `${`.
fn referenced(lines: &[Vec<u8>], span: &Span) -> bool {
    let mut joined = Vec::new();
    for (offset, index) in (span.start..=span.end).enumerate() {
        if offset > 0 {
            joined.push(b'\n');
        }
        joined.extend_from_slice(&lines[index]);
    }
    joined.windows(2).enumerate().any(|(index, pair)| pair == b"${" && (index == 0 || joined[index - 1] != b'\\'))
}

/// Each key's assignment spans. An unclosed multiline value fails with its opening line.
fn assignments(lines: &[Vec<u8>]) -> Result<std::collections::BTreeMap<Vec<u8>, Vec<Span>>, String> {
    let mut found: std::collections::BTreeMap<Vec<u8>, Vec<Span>> = std::collections::BTreeMap::new();
    let mut opened: Option<Opened> = None;
    for (index, raw) in lines.iter().enumerate() {
        let mut line = raw.strip_suffix(b"\r").unwrap_or(raw).to_vec();
        if index == 0 && line.starts_with(BOM) {
            line.drain(..BOM.len());
        }
        if opened.is_none() && opens_multiline(&line) {
            opened = Some(Opened { index, line });
            continue;
        }
        let start = if let Some(open) = &opened {
            if !closes_quotes(&line, QuoteScan::Later) {
                continue;
            }
            let start = open.index;
            line.clone_from(&open.line);
            opened = None;
            start
        } else {
            index
        };
        if blank_or_comment(&line) {
            continue;
        }
        if let Some(name) = entry_name(&line) {
            found.entry(name).or_default().push(Span { start, end: index });
        }
    }
    if let Some(open) = opened {
        return Err(format!("line {}", open.index + 1));
    }
    Ok(found)
}

/// phpdotenv's multiline start: a `="` before any `#`, not closed on this line.
fn opens_multiline(line: &[u8]) -> bool {
    let Some(pos) = line.windows(2).position(|pair| pair == b"=\"") else {
        return false;
    };
    if line.iter().position(|byte| *byte == b'#').is_some_and(|hash| hash < pos) {
        return false;
    }
    !closes_quotes(line, QuoteScan::Opening)
}

/// phpdotenv's quote count, after backslash pairs are removed: an opening line closes only with a second quote.
fn closes_quotes(line: &[u8], scan: QuoteScan) -> bool {
    let mut stripped = Vec::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        if index + 1 < line.len() && line[index] == b'\\' && line[index + 1] == b'\\' {
            index += 2;
            continue;
        }
        stripped.push(line[index]);
        index += 1;
    }
    let quotes = stripped.iter().enumerate().filter(|(at, byte)| **byte == b'"' && (*at == 0 || stripped[*at - 1] != b'\\')).count();
    match scan {
        QuoteScan::Opening => quotes > 1,
        QuoteScan::Later => quotes >= 1,
    }
}

fn blank_or_comment(line: &[u8]) -> bool {
    matches!(trim(line).first(), None | Some(b'#'))
}

/// The assignment's name: text before the first `=`, trimmed, without a leading `export` and one layer of quotes.
fn entry_name(entry: &[u8]) -> Option<Vec<u8>> {
    let eq = entry.iter().position(|byte| *byte == b'=')?;
    let mut name = trim(&entry[..eq]).to_vec();
    if name.len() > 6 && name.starts_with(b"export") && matches!(name[6], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        let rest = name[6..].iter().position(|byte| !matches!(*byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)).unwrap_or(name.len() - 6);
        name = name[6 + rest..].to_vec();
    }
    if name.len() >= 3 && (name[0] == b'"' || name[0] == b'\'') && name[0] == name[name.len() - 1] {
        name = name[1..name.len() - 1].to_vec();
    }
    Some(name)
}

/// phpdotenv's trim set for names and comment lines.
fn trim(bytes: &[u8]) -> &[u8] {
    let is_trim = |byte: u8| matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | 0 | 0x0b);
    let start = bytes.iter().position(|byte| !is_trim(*byte)).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|byte| !is_trim(*byte)).map_or(start, |index| index + 1);
    &bytes[start..end]
}

#[cfg(test)]
mod edit_tests {
    use super::Pair;

    fn pairs(values: &[(&str, &str)]) -> Vec<Pair> {
        values.iter().map(|(key, value)| Pair { key: (*key).to_owned(), value: (*value).to_owned() }).collect()
    }

    #[test]
    fn a_reference_stays_duplicates_are_updated_and_other_bytes_stay() {
        let before = b"DB_HOST=old\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nexport DB_PORT=3308\nDB_DATABASE=a\nDB_DATABASE=b\n";
        let values = pairs(&[("DB_HOST", "\"10.44.0.7\""), ("DB_PASSWORD", "\"pw-Secret\\$1\\\"x\""), ("DB_PORT", "\"3306\""), ("DB_DATABASE", "\"servauto\"")]);
        let edited = super::edited(before, &values).expect("edit");
        assert_eq!(
            edited.as_deref(),
            Some(&b"DB_HOST=\"10.44.0.7\"\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nDB_PORT=\"3306\"\nDB_DATABASE=\"servauto\"\nDB_DATABASE=\"servauto\"\n"[..])
        );
    }

    #[test]
    fn line_endings_a_multiline_value_and_an_escaped_reference_follow_the_editor() {
        let crlf = b"OTHER=stay\r\nDB_HOST=old\r\n";
        assert_eq!(super::edited(crlf, &pairs(&[("DB_HOST", "\"x\"")])).expect("crlf").as_deref(), Some(&b"OTHER=stay\r\nDB_HOST=\"x\"\r\n"[..]));
        let bare = b"A=1\rDB_HOST=old\r";
        assert_eq!(super::edited(bare, &pairs(&[("DB_HOST", "x")])).expect_err("bare cr"), "line endings");
        let open = b"DB_HOST=\"open\nnever closes\n";
        assert_eq!(super::edited(open, &pairs(&[("DB_HOST", "x")])).expect_err("unclosed"), "line 1");
        let multi = b"DB_HOST=\"a\nb\"\n";
        assert_eq!(super::edited(multi, &pairs(&[("DB_HOST", "x")])).expect_err("multiline"), "line 1");
        let escaped = b"DB_PASSWORD=\"a\\${b\"\n";
        assert_eq!(super::edited(escaped, &pairs(&[("DB_PASSWORD", "new")])).expect("escaped").as_deref(), Some(&b"DB_PASSWORD=new\n"[..]));
        let odd = b"# \xff\nDB_HOST=old\n";
        assert_eq!(super::edited(odd, &pairs(&[("DB_HOST", "new")])).expect("bytes").as_deref(), Some(&b"# \xff\nDB_HOST=new\n"[..]));
        let order = pairs(&[("NEW", "n"), ("APP", "a")]);
        assert_eq!(super::edited(b"Z=1", &order).expect("append").as_deref(), Some(&b"Z=1\nAPP=a\nNEW=n\n"[..]));
    }
}
