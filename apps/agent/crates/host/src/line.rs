//! `file.line.ensure`: one line, or one block of lines between a begin and an end marker, in one existing file, present or
//! absent. The default selectors preserve all other bytes. The first-key selector uses LF when it rewrites a file.
//! Written with `file.ensure`'s guards: the file opens without following a link, `from_sha256` guards it, the new bytes
//! go beside it with the old owner, mode and access list and move in place only while the old file is still as read, the
//! folder is synced, and the file is read back.
//!
//! With `at`, the file is inside one verified local container, edited through its init's root ([`crate::guest`]). The same
//! render decides the bytes. The file keeps the owner and mode `fstat` reports in the executor's user namespace, so a
//! shifted id stays the host id the guest already sees. The Node path is not written.

use std::fs as stdfs;
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use serde::Deserialize;

use crate::acl::ACCESS;
use crate::at;
use crate::fs;
use crate::guest;
use crate::{absolute, invalid, parse, sha256, Failure, Ids, System, DIGEST};

/// `O_NONBLOCK`: a FIFO swapped in for the file never holds the open or the read.
const NONBLOCK: i32 = 0o4000;
/// `ELOOP`: an `O_NOFOLLOW` open met a link.
const LOOP: i32 = 40;

/// The steps of [`read`], each of which a test can make fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Open,
    Metadata,
    Content,
    Acl,
}

#[cfg(test)]
thread_local! {
    /// The read step that fails with `EIO` in this test thread.
    pub(crate) static FAULT: std::cell::Cell<Option<Step>> = const { std::cell::Cell::new(None) };
}

/// `EIO` when a test made `step` fail; nothing outside the tests.
#[cfg_attr(not(test), expect(clippy::unnecessary_wraps, reason = "the tests make a read step fail through it"))]
fn fault(step: Step) -> std::io::Result<()> {
    #[cfg(test)]
    if FAULT.with(|fault| fault.get() == Some(step)) {
        return Err(std::io::Error::from_raw_os_error(5));
    }
    let _ = step;
    Ok(())
}

/// What one plain file holds, read through one descriptor opened without following a link.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    content: Vec<u8>,
    ids: Ids,
    identity: fs::Identity,
    links: u64,
    /// Its access list, `None` when it has only its mode bits.
    acl: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Present,
    Absent,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    state: State,
    /// The whole line. With `key`, the one line whose first field is the key becomes it; without, the exact line.
    line: Option<String>,
    /// A line's first field, split on spaces and tabs, such as `127.0.1.1` or `hosts:`.
    key: Option<String>,
    block: Option<Block>,
    existing: Option<Existing>,
    /// The first whitespace-delimited field to replace, or prepend when missing.
    first_key: Option<String>,
    /// When set, the live file must still hold this digest, or already the result, else nothing changes.
    from_sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Block {
    begin: String,
    end: String,
    /// The lines between the markers: required when present, refused when absent.
    lines: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Existing {
    section: String,
    prefix: String,
    #[serde(default)]
    insert_if_missing: bool,
}

/// What the order names in the file, checked.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    /// The exact line.
    Line(&'a str),
    /// The line whose first field is the key; `None` to remove every such line.
    Keyed(&'a str, Option<&'a str>),
    FirstKey(&'a str, &'a str),
    Existing { section: &'a str, prefix: &'a str, line: &'a str, insert_if_missing: bool },
    /// The block between the markers; `None` to remove it.
    Block(&'a str, &'a str, Option<&'a [String]>),
}

/// Converges the line or block and answers `1` when the file changed, `0` on a repeat.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape; `file.line_missing` for a missing file when present;
/// `file.line_link`, `file.line_not_file` and `file.line_shared` for a link, anything that is not a plain file, and a file
/// with more than one hard link; `file.line_ambiguous` for two lines with the key, or markers that do not make one block;
/// `owned_revision_conflict` when a guarded file changed outside the render; and `file.line_failed` for a failed read,
/// write, sync or read-back.
pub fn line_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let (body, at) = at::take(input)?;
    let input: Input = parse(&body)?;
    let target = target(&input)?;
    if let Some(at) = at {
        return line_at(system, &input, &target, &at);
    }
    let failed = |detail: String| Failure::new("file.line_failed", detail);
    let path = &input.path;
    let dest = system.path(path);
    let Some(before) = held(system, &dest, path)? else {
        // A missing file holds no line: absent holds already, present has no file to edit.
        return match input.state {
            State::Absent => Ok(0),
            State::Present => Err(Failure::new("file.line_missing", format!("{path} is missing"))),
        };
    };
    let wanted = render(&before.content, &target, input.state).map_err(|detail| Failure::new("file.line_ambiguous", format!("{path}: {detail}")))?;
    if let Some(from) = &input.from_sha256 {
        if sha256(&before.content) != *from && wanted.is_some() {
            return Err(Failure::new("owned_revision_conflict", format!("{path} changed outside this render")));
        }
    }
    let Some(wanted) = wanted else {
        return Ok(0);
    };
    swap(system, &dest, path, &wanted, &before)?;
    system.sync_dir(dest.parent().unwrap_or_else(|| Path::new("/"))).map_err(|error| failed(error.to_string()))?;
    match read(system, &dest, path, None)? {
        Some(after) if after.content == wanted && after.ids == before.ids && after.links == 1 && after.acl == before.acl => Ok(1),
        _ => Err(failed(format!("{path} read-back"))),
    }
}

/// The file inside the container. Its type, link count and access list come from the guest inode, before a byte is staged.
/// A link, anything else that is not a regular file, a second hard link, or a file past the read bound fails before a write.
/// The Node path is not used.
fn line_at(system: &impl System, input: &Input, target: &Target<'_>, at: &at::At) -> Result<u32, Failure> {
    let path = &input.path;
    let failed = |detail: String| Failure::new("file.line_failed", detail);
    let guest = at.guest(system).map_err(failed)?;
    let Some(place) = guest.place(system, path, guest::EDIT_BOUND).map_err(failed)? else {
        return missing_line(path, input.state);
    };
    let file = match place.entry {
        guest::Entry::Absent => return missing_line(path, input.state),
        guest::Entry::Other("symlink") => return Err(Failure::new("file.line_link", format!("{path} is a link"))),
        guest::Entry::Other(kind) => return Err(Failure::new("file.line_not_file", format!("{path} is a {kind}, not a plain file"))),
        guest::Entry::File(file) if file.links > 1 => return Err(Failure::new("file.line_shared", format!("{path} has {} hard links", file.links))),
        guest::Entry::File(file) => file,
    };
    let wanted = render(&file.bytes, target, input.state).map_err(|detail| Failure::new("file.line_ambiguous", format!("{path}: {detail}")))?;
    if let Some(from) = &input.from_sha256 {
        if sha256(&file.bytes) != *from && wanted.is_some() {
            return Err(Failure::new("owned_revision_conflict", format!("{path} changed outside this render")));
        }
    }
    let Some(wanted) = wanted else {
        return Ok(0);
    };
    let ids = Ids { uid: file.uid, gid: file.gid, mode: file.mode };
    at.still(system, &guest).map_err(failed)?;
    let expected_acl = match guest::replace_entry(system, &place.folder, &place.leaf, &wanted, ids, Some(&file), guest::EDIT_BOUND).map_err(failed)? {
        guest::Swap::Conflict => return Err(Failure::new("owned_revision_conflict", format!("{path} changed while it was edited"))),
        guest::Swap::Replaced(acl) => acl,
    };
    match guest::read_entry(system, &place.folder, &place.leaf, guest::EDIT_BOUND).map_err(failed)? {
        guest::Entry::File(after)
            if after.bytes == wanted
                && (after.uid, after.gid, after.mode, after.links) == (ids.uid, ids.gid, ids.mode, 1)
                && after.acl == file.acl
                && after.acl == expected_acl => {}
        _ => return Err(failed(format!("{path} read-back"))),
    }
    at.still(system, &guest).map_err(failed)?;
    Ok(1)
}

/// A path with nothing at it: absent already holds, and present has no file to edit.
fn missing_line(path: &str, state: State) -> Result<u32, Failure> {
    match state {
        State::Absent => Ok(0),
        State::Present => Err(Failure::new("file.line_missing", format!("{path} is missing"))),
    }
}

/// Writes `wanted` to a new file beside `dest` with the owner, mode and access list of `before`, exactly: an access list
/// the folder's default list gave the new file goes when `before` had none. It moves in place only when the live file is
/// still `before`, checked after the new file is synced, right before the rename.
fn swap(system: &impl System, dest: &Path, shown: &str, wanted: &[u8], before: &Held) -> Result<(), Failure> {
    let failed = |error: std::io::Error| Failure::new("file.line_failed", format!("{shown}: {error}"));
    let open = |path: &Path| stdfs::File::options().write(true).create_new(true).custom_flags(fs::NOFOLLOW).mode(0o600).open(path);
    let (temporary, mut stream) = fs::scratch(dest, "partial", open).map_err(failed)?;
    let Ids { uid, gid, mode } = before.ids;
    let result = (|| {
        fchown(&stream, Some(uid), Some(gid)).map_err(failed)?;
        stream.set_permissions(stdfs::Permissions::from_mode(mode)).map_err(failed)?;
        system.set_xattr(stream.as_fd(), ACCESS, before.acl.as_deref()).map_err(failed)?;
        stream.write_all(wanted).and_then(|()| stream.sync_all()).map_err(failed)?;
        let staged = stream.metadata().map_err(failed)?;
        let acl = system.xattr(stream.as_fd(), ACCESS).map_err(failed)?;
        if (staged.uid(), staged.gid(), staged.mode() & 0o7777) != (uid, gid, mode) || acl != before.acl {
            return Err(Failure::new("file.line_failed", format!("{shown}: the new file does not hold the old owner, mode and access list")));
        }
        // Any change to the live file since it was read, its type, link count and access list included, stops the rename;
        // a live file that cannot be read fails as a read.
        match read(system, dest, shown, Some(before.identity)) {
            Ok(Some(live)) if live == *before => {}
            Err(failure) if failure.code == "file.line_failed" => return Err(failure),
            _ => return Err(Failure::new("owned_revision_conflict", format!("{shown} changed while it was edited"))),
        }
        stdfs::rename(&temporary, dest).map_err(failed)
    })();
    if result.is_err() {
        let _ = stdfs::remove_file(&temporary);
    }
    result
}

/// The checked target, or `host.input_invalid`.
fn target(input: &Input) -> Result<Target<'_>, Failure> {
    let text = |value: &str| !value.contains(['\n', '\r', '\0']);
    let marker = |value: &str| !value.is_empty() && text(value);
    if !absolute(&input.path) || input.from_sha256.as_ref().is_some_and(|digest| !DIGEST.is_match(digest)) {
        return Err(invalid("file line"));
    }
    let present = input.state == State::Present;
    if let Some(first_key) = input.first_key.as_deref() {
        let line = input.line.as_deref().ok_or_else(|| invalid("first keyed line"))?;
        if present
            && input.key.is_none()
            && input.block.is_none()
            && input.existing.is_none()
            && input.from_sha256.is_some()
            && marker(line)
            && line.split_whitespace().next() == Some(first_key)
        {
            return Ok(Target::FirstKey(first_key, line));
        }
        return Err(invalid("first keyed line"));
    }
    if let Some(Existing { section, prefix, insert_if_missing }) = &input.existing {
        let line = input.line.as_deref().ok_or_else(|| invalid("existing section line"))?;
        if present
            && input.key.is_none()
            && input.block.is_none()
            && input.from_sha256.is_some()
            && marker(section)
            && !section.contains(['[', ']'])
            && marker(prefix)
            && marker(line)
            && line.starts_with(prefix)
        {
            return Ok(Target::Existing { section, prefix, line, insert_if_missing: *insert_if_missing });
        }
        return Err(invalid("existing section line"));
    }
    match (input.line.as_deref(), input.key.as_deref(), &input.block) {
        (Some(line), None, None) if marker(line) => Ok(Target::Line(line)),
        (Some(line), Some(key), None) if present && marker(line) && field(line.as_bytes()) == Some(key.as_bytes()) => Ok(Target::Keyed(key, Some(line))),
        (None, Some(key), None) if !present && marker(key) && field(key.as_bytes()) == Some(key.as_bytes()) => Ok(Target::Keyed(key, None)),
        (None, None, Some(Block { begin, end, lines })) if marker(begin) && marker(end) && begin != end && lines.is_some() == present => {
            let lines = lines.as_deref();
            if lines.is_some_and(|lines| !lines.iter().all(|line| text(line) && line != begin && line != end)) {
                return Err(invalid("block lines"));
            }
            Ok(Target::Block(begin, end, lines))
        }
        _ => Err(invalid("file line: exactly one of line, line with key, key when absent, and block")),
    }
}

/// The plain file at `dest` with one link, opened without following a link; `None` when missing.
fn held(system: &impl System, dest: &Path, shown: &str) -> Result<Option<Held>, Failure> {
    match stdfs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(Failure::new("file.line_link", format!("{shown} is a link"))),
        Ok(meta) if !meta.file_type().is_file() => return Err(Failure::new("file.line_not_file", format!("{shown} is not a plain file"))),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Failure::new("file.line_failed", format!("{shown}: {error}"))),
    }
    match read(system, dest, shown, None)? {
        // A new file moved in place of a shared inode would leave its other names with the old bytes.
        Some(held) if held.links > 1 => Err(Failure::new("file.line_shared", format!("{shown} has {} hard links", held.links))),
        held => Ok(held),
    }
}

/// What the plain file at `dest` holds, from one descriptor opened with `O_NOFOLLOW | O_NONBLOCK`, typed by `fstat` before
/// any read; `None` when missing. A link answers `file.line_link`, any other type `file.line_not_file`. With `first`, the
/// identity the file had at its first read, an open that fails on a path that is no longer that plain file, such as a
/// socket (`ENXIO`), answers `owned_revision_conflict`.
fn read(system: &impl System, dest: &Path, shown: &str, first: Option<fs::Identity>) -> Result<Option<Held>, Failure> {
    let failed = |error: std::io::Error| Failure::new("file.line_failed", format!("{shown}: {error}"));
    let opened = fault(Step::Open).and_then(|()| stdfs::File::options().read(true).custom_flags(fs::NOFOLLOW | NONBLOCK).open(dest));
    let mut stream = match opened {
        Ok(stream) => stream,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(LOOP) => return Err(Failure::new("file.line_link", format!("{shown} is a link"))),
        Err(error) => {
            if let Some(first) = first {
                let changed = || Failure::new("owned_revision_conflict", format!("{shown} changed while it was edited"));
                match stdfs::symlink_metadata(dest) {
                    Ok(meta) if !meta.file_type().is_file() || (meta.dev(), meta.ino()) != first => return Err(changed()),
                    Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
                    _ => {}
                }
            }
            return Err(failed(error));
        }
    };
    let meta = fault(Step::Metadata).and_then(|()| stream.metadata()).map_err(failed)?;
    if !meta.file_type().is_file() {
        return Err(Failure::new("file.line_not_file", format!("{shown} is not a plain file")));
    }
    let mut content = Vec::new();
    fault(Step::Content).and_then(|()| stream.read_to_end(&mut content)).map_err(failed)?;
    let acl = fault(Step::Acl).and_then(|()| system.xattr(stream.as_fd(), ACCESS)).map_err(failed)?;
    let ids = Ids { uid: meta.uid(), gid: meta.gid(), mode: meta.mode() & 0o7777 };
    Ok(Some(Held { content, ids, identity: (meta.dev(), meta.ino()), links: meta.nlink(), acl }))
}

/// A line's first field: the bytes after any leading spaces and tabs, up to the next one.
fn field(line: &[u8]) -> Option<&[u8]> {
    line.split(|byte| matches!(byte, b' ' | b'\t')).find(|part| !part.is_empty())
}

/// The file's bytes with the target in its state, or `None` when it holds already. An error names why the file
/// does not say where the target is.
#[expect(clippy::too_many_lines, reason = "Preserve the line and block cases in one renderer")]
fn render(current: &[u8], target: &Target<'_>, state: State) -> Result<Option<Vec<u8>>, &'static str> {
    // Each line with its own `\n`; the last one may have none.
    let lines: Vec<&[u8]> = current.split_inclusive(|byte| *byte == b'\n').collect();
    let text = |line: &[u8]| line.strip_suffix(b"\n").unwrap_or(line).to_vec();
    let join = |parts: &[&[u8]]| parts.concat();
    let mut out: Vec<u8>;
    match *target {
        Target::Line(line) => {
            let named: Vec<usize> = (0..lines.len()).filter(|index| text(lines[*index]) == line.as_bytes()).collect();
            match (state, named.is_empty()) {
                (State::Present, false) | (State::Absent, true) => return Ok(None),
                (State::Present, true) => out = appended(current, &[line]),
                (State::Absent, false) => out = join(&without(&lines, &named)),
            }
        }
        Target::Keyed(key, line) => {
            let named: Vec<usize> = (0..lines.len()).filter(|index| field(&text(lines[*index])) == Some(key.as_bytes())).collect();
            match (line, named.as_slice()) {
                (Some(_), [_, _, ..]) => return Err("more than one line has the key"),
                (Some(line), [index]) => {
                    let ending: &[u8] = if lines[*index].ends_with(b"\n") { b"\n" } else { b"" };
                    let replaced = [line.as_bytes(), ending].concat();
                    if replaced == lines[*index] {
                        return Ok(None);
                    }
                    let mut parts = lines.clone();
                    parts[*index] = &replaced;
                    out = join(&parts);
                }
                (Some(line), []) => out = appended(current, &[line]),
                (None, []) => return Ok(None),
                (None, named) => out = join(&without(&lines, named)),
            }
        }
        Target::FirstKey(key, line) => {
            let current = std::str::from_utf8(current).map_err(|_| "first keyed line requires UTF-8")?;
            let mut rows: Vec<&str> = current.lines().collect();
            if let Some(first) = rows.iter_mut().find(|row| row.split_whitespace().next() == Some(key)) {
                if *first == line {
                    return Ok(None);
                }
                *first = line;
            } else {
                rows.insert(0, line);
            }
            out = rows.join("\n").into_bytes();
            out.push(b'\n');
        }
        Target::Existing { section, prefix, line, insert_if_missing } => {
            let mut in_section = false;
            let mut section_index = None;
            let mut found = None;
            for (index, bytes) in lines.iter().enumerate() {
                let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
                let header = body.trim_ascii();
                if let Some(header) = header.strip_prefix(b"[") {
                    in_section = header.strip_suffix(b"]") == Some(section.as_bytes());
                    if in_section && section_index.replace(index).is_some() {
                        return Err("the section is named twice");
                    }
                } else if in_section && body.starts_with(prefix.as_bytes()) && found.replace(index).is_some() {
                    return Err("more than one line has the prefix");
                }
            }
            let index = match found {
                Some(index) => index,
                None if insert_if_missing => {
                    let header = section_index.ok_or("the named section is missing")?;
                    let split = lines[..=header].iter().map(|line| line.len()).sum();
                    let mut out = appended(&current[..split], &[line]);
                    out.extend_from_slice(&current[split..]);
                    return Ok(Some(out));
                }
                None => return Err("the existing section line is missing"),
            };
            let ending: &[u8] = if lines[index].ends_with(b"\r\n") {
                b"\r\n"
            } else if lines[index].ends_with(b"\n") {
                b"\n"
            } else {
                b""
            };
            let replaced = [line.as_bytes(), ending].concat();
            let mut parts = lines;
            parts[index] = &replaced;
            out = join(&parts);
        }
        Target::Block(begin, end, body) => {
            let at = |marker: &str| -> Vec<usize> { (0..lines.len()).filter(|index| text(lines[*index]) == marker.as_bytes()).collect() };
            let span = match (at(begin).as_slice(), at(end).as_slice()) {
                ([], []) => None,
                ([first], [last]) if first < last => Some((*first, *last)),
                ([], _) => return Err("an end marker without a begin marker"),
                (_, []) => return Err("a begin marker without an end marker"),
                ([_], [_]) => return Err("the end marker comes before the begin marker"),
                _ => return Err("a marker is named twice"),
            };
            let block: Option<Vec<&str>> = body.map(|body| std::iter::once(begin).chain(body.iter().map(String::as_str)).chain([end]).collect());
            match (span, block) {
                (None, None) => return Ok(None),
                (None, Some(block)) => out = appended(current, &block),
                (Some((first, last)), None) => out = join(&without(&lines, &(first..=last).collect::<Vec<_>>())),
                (Some((first, last)), Some(block)) => {
                    // The end marker keeps the line ending it had, so a block at the end of a file keeps its last byte.
                    let mut replaced = block.join("\n").into_bytes();
                    if lines[last].ends_with(b"\n") {
                        replaced.push(b'\n');
                    }
                    if replaced == lines[first..=last].concat() {
                        return Ok(None);
                    }
                    out = join(&lines[..first]);
                    out.extend_from_slice(&replaced);
                    out.extend_from_slice(&join(&lines[last + 1..]));
                }
            }
        }
    }
    Ok((out != current).then_some(out))
}

/// The lines whose indices are not named.
fn without<'a>(lines: &[&'a [u8]], named: &[usize]) -> Vec<&'a [u8]> {
    lines.iter().enumerate().filter(|(index, _)| !named.contains(index)).map(|(_, line)| *line).collect()
}

/// `current` with `added` after it, each with a `\n`. A last line without one gains it, so it stays its own line.
fn appended(current: &[u8], added: &[&str]) -> Vec<u8> {
    let mut out = current.to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    for line in added {
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
mod existing_tests {
    use super::*;

    #[test]
    fn guarded_section_insert_keeps_the_peer_section_and_other_hooks() {
        let target = Target::Existing {
            section: "Interface",
            prefix: "PostUp = managed ",
            line: "PostUp = managed new",
            insert_if_missing: true,
        };
        let current = b"[Interface]\nPostUp = other\n[Peer]\nPostUp = managed peer";
        let expected = b"[Interface]\nPostUp = managed new\nPostUp = other\n[Peer]\nPostUp = managed peer";
        assert_eq!(render(current, &target, State::Present).unwrap().as_deref(), Some(expected.as_slice()));
        assert_eq!(render(expected, &target, State::Present), Ok(None));
        assert!(render(b"[Peer]\nPostUp = managed peer", &target, State::Present).is_err());
    }

    #[test]
    fn guarded_existing_line_matches_only_one_hook_in_the_named_section() {
        let current = b"[Interface]\nPostUp = managed old\nPostUp = other\n[Peer]\nPostUp = managed peer";
        let input: Input = serde_json::from_value(serde_json::json!({
            "path": "/config",
            "state": "present",
            "line": "PostUp = managed new",
            "existing": {"section": "Interface", "prefix": "PostUp = managed "},
            "from_sha256": sha256(current),
        })).unwrap();
        let selector = target(&input).unwrap();
        let expected = b"[Interface]\nPostUp = managed new\nPostUp = other\n[Peer]\nPostUp = managed peer";
        assert_eq!(render(current, &selector, State::Present).unwrap().as_deref(), Some(expected.as_slice()));
        assert_eq!(render(expected, &selector, State::Present).unwrap(), None);
        assert!(render(b"[Interface]\nPostUp = other", &selector, State::Present).is_err());
        assert!(render(b"[Interface]\nPostUp = managed a\nPostUp = managed b", &selector, State::Present).is_err());
        assert!(render(b"[Interface]\nPostUp = managed a\n[Interface]", &selector, State::Present).is_err());
    }
}

#[cfg(test)]
mod first_key_tests {
    use super::*;

    #[test]
    fn guarded_first_key_replaces_only_the_first_match_or_prepends() {
        let current = b"127.0.0.1 localhost\r\n  127.0.1.1 old\r\n127.0.1.1 later";
        let line = "127.0.1.1\tnew";
        let mut order = serde_json::json!({
            "path": "/etc/hosts",
            "state": "present",
            "line": line,
            "first_key": "127.0.1.1",
            "from_sha256": sha256(current),
        });
        let input: Input = parse(&order).expect("input");
        let target = target(&input).expect("selector");
        let expected = b"127.0.0.1 localhost\n127.0.1.1\tnew\n127.0.1.1 later\n";
        assert_eq!(
            render(current, &target, State::Present).expect("replace").as_deref(),
            Some(expected.as_slice())
        );
        assert_eq!(render(expected, &target, State::Present), Ok(None));
        assert_eq!(render(b"127.0.0.1 localhost\r\n127.0.1.1\tnew", &target, State::Present), Ok(None));
        assert_eq!(
            render(b"127.0.0.1 localhost", &target, State::Present)
                .expect("prepend")
                .as_deref(),
            Some(b"127.0.1.1\tnew\n127.0.0.1 localhost\n".as_slice())
        );
        order.as_object_mut().expect("object").remove("from_sha256");
        let unguarded: Input = parse(&order).expect("input");
        assert!(super::target(&unguarded).is_err());
    }
}
