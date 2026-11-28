//! `file.line.ensure`: one line, or one block of lines between a begin and an end marker, in one existing file, present or
//! absent. Every other byte of the file stays as it is: its lines, their order, their whitespace and the final newline.
//! Written with `file.ensure`'s guards: the file opens without following a link, `from_sha256` guards it, the new bytes
//! go beside it and move in place, the folder is synced, and the file is read back.

use std::fs as stdfs;
use std::path::Path;

use serde::Deserialize;

use crate::fs;
use crate::{absolute, invalid, parse, sha256, Failure, Ids, System, DIGEST};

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

/// What the order names in the file, checked.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    /// The exact line.
    Line(&'a str),
    /// The line whose first field is the key; `None` to remove every such line.
    Keyed(&'a str, Option<&'a str>),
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
    let input: Input = parse(input)?;
    let target = target(&input)?;
    let failed = |detail: String| Failure::new("file.line_failed", detail);
    let path = &input.path;
    let dest = system.path(path);
    let Some((current, ids, identity)) = held(&dest, path)? else {
        // A missing file holds no line: absent holds already, present has no file to edit.
        return match input.state {
            State::Absent => Ok(0),
            State::Present => Err(Failure::new("file.line_missing", format!("{path} is missing"))),
        };
    };
    let wanted = render(&current, &target, input.state).map_err(|detail| Failure::new("file.line_ambiguous", format!("{path}: {detail}")))?;
    if let Some(from) = &input.from_sha256 {
        if sha256(&current) != *from && wanted.is_some() {
            return Err(Failure::new("owned_revision_conflict", format!("{path} changed outside this render")));
        }
    }
    let Some(wanted) = wanted else {
        return Ok(0);
    };
    // The file must still be the one read, byte for byte, when its replacement moves in.
    if held(&dest, path)? != Some((current, ids, identity)) {
        return Err(Failure::new("owned_revision_conflict", format!("{path} changed while it was edited")));
    }
    fs::replace(&dest, &wanted, ids).map_err(|error| failed(error.to_string()))?;
    system.sync_dir(dest.parent().unwrap_or_else(|| Path::new("/"))).map_err(|error| failed(error.to_string()))?;
    match fs::read_linked(&dest).map_err(|error| failed(error.to_string()))? {
        Some((content, held, _, 1)) if content == wanted && held == ids => Ok(1),
        _ => Err(failed(format!("{path} read-back"))),
    }
}

/// The checked target, or `host.input_invalid`.
fn target(input: &Input) -> Result<Target<'_>, Failure> {
    let text = |value: &str| !value.contains(['\n', '\r', '\0']);
    let marker = |value: &str| !value.is_empty() && text(value);
    if !absolute(&input.path) || input.from_sha256.as_ref().is_some_and(|digest| !DIGEST.is_match(digest)) {
        return Err(invalid("file line"));
    }
    let present = input.state == State::Present;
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

/// The plain file at `dest`, with its owner, mode and identity, opened without following a link; `None` when missing.
fn held(dest: &Path, shown: &str) -> Result<Option<(Vec<u8>, Ids, fs::Identity)>, Failure> {
    match stdfs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(Failure::new("file.line_link", format!("{shown} is a link"))),
        Ok(meta) if !meta.file_type().is_file() => return Err(Failure::new("file.line_not_file", format!("{shown} is not a plain file"))),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Failure::new("file.line_failed", format!("{shown}: {error}"))),
    }
    match fs::read_linked(dest).map_err(|error| Failure::new("file.line_failed", format!("{shown}: {error}")))? {
        // A new file moved in place of a shared inode would leave its other names with the old bytes.
        Some((_, _, _, links)) if links > 1 => Err(Failure::new("file.line_shared", format!("{shown} has {links} hard links"))),
        held => Ok(held.map(|(content, ids, identity, _)| (content, ids, identity))),
    }
}

/// A line's first field: the bytes after any leading spaces and tabs, up to the next one.
fn field(line: &[u8]) -> Option<&[u8]> {
    line.split(|byte| matches!(byte, b' ' | b'\t')).find(|part| !part.is_empty())
}

/// The file's bytes with the target in its state, or `None` when it holds already. Every line the target does not name
/// keeps its bytes and its line ending. An error names why the file does not say where the target is.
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
