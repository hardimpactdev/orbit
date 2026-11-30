//! The Node's link policy: the destinations `file.ensure` `state: "link"` with `at` may make a link at. The Rust code holds no
//! destination. The Node's converge writes the file, the system names where it is ([`crate::System::link_policy`]), and every
//! order's path is matched against it here.
//!
//! The file is opened `O_NOFOLLOW`, and must be a regular file owned by root and writable by no group or other user, of at
//! most 64 KiB. Each line is a blank line, a `#` comment, or one absolute destination:
//! - its parent folder is exact: no `*`, `?` or `[` in it, no empty, `.` or `..` component;
//! - its leaf name is exact, or a pattern where `*` matches one or more bytes and `[…]` one byte of a set such as `[0-9a-f]`.
//!   A pattern never matches a name that starts with `.`, unless the pattern itself does.
//!
//! A missing, unreadable or unsafe file, or one with a line outside this grammar, admits no destination.

use std::path::Path;

use rustix::fs::{FileType, Mode, OFlags};

use crate::System;

/// The most bytes the policy may hold.
const BOUND: u64 = 64 * 1024;

/// Whether the Node's policy admits `path` as a link's destination; `Err` when the policy is missing or unsafe.
pub(crate) fn admits(system: &impl System, path: &str) -> Result<bool, String> {
    let file = system.link_policy().ok_or("this system has no link policy")?;
    let lines = read(system, file)?;
    Ok(lines.iter().any(|line| matches(line, path)))
}

/// The policy's destinations, read safely; a line outside the grammar fails the whole file.
fn read(system: &impl System, file: &Path) -> Result<Vec<String>, String> {
    let failed = |detail: String| format!("the link policy {}: {detail}", file.display());
    let opened = rustix::fs::open(file, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).map_err(|error| failed(error.to_string()))?;
    let stat = rustix::fs::fstat(&opened).map_err(|error| failed(error.to_string()))?;
    let (uid, _) = system.root_ids();
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(failed("not a regular file".to_owned()));
    }
    if stat.st_uid != uid || stat.st_mode & 0o022 != 0 {
        return Err(failed("not owned by root, or writable by a group or other users".to_owned()));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::from(opened), BOUND + 1), &mut bytes).map_err(|error| failed(error.to_string()))?;
    if u64::try_from(bytes.len()).map_or(true, |len| len > BOUND) {
        return Err(failed("larger than 64 KiB".to_owned()));
    }
    let text = String::from_utf8(bytes).map_err(|_| failed("not UTF-8".to_owned()))?;
    let lines: Vec<String> = text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_owned).collect();
    if let Some(bad) = lines.iter().find(|line| !valid(line)) {
        return Err(failed(format!("the line {bad:?} is not a destination")));
    }
    Ok(lines)
}

/// Whether `line` is an absolute destination with an exact parent and a leaf whose sets are closed.
fn valid(line: &str) -> bool {
    let Some((parent, leaf)) = line.rsplit_once('/') else { return false };
    line.starts_with('/')
        && !leaf.is_empty()
        && !parent.contains(['*', '?', '['])
        && parent.split('/').skip(1).all(|part| !part.is_empty() && part != "." && part != "..")
        && leaf != "."
        && leaf != ".."
        && pattern(leaf).is_some()
}

/// One piece of a leaf pattern.
enum Piece {
    Byte(u8),
    Any,
    Set(Vec<(u8, u8)>),
}

/// A leaf pattern as its pieces; `None` for an unclosed or empty set, or a `?`.
fn pattern(leaf: &str) -> Option<Vec<Piece>> {
    let bytes = leaf.as_bytes();
    let mut pieces = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'*' => pieces.push(Piece::Any),
            b'?' => return None,
            b'[' => {
                let close = bytes[at..].iter().position(|byte| *byte == b']')? + at;
                let inner = &bytes[at + 1..close];
                let mut ranges = Vec::new();
                let mut i = 0;
                while i < inner.len() {
                    if i + 2 < inner.len() && inner[i + 1] == b'-' {
                        ranges.push((inner[i], inner[i + 2]));
                        i += 3;
                    } else {
                        ranges.push((inner[i], inner[i]));
                        i += 1;
                    }
                }
                if ranges.is_empty() || ranges.iter().any(|(low, high)| low > high) {
                    return None;
                }
                pieces.push(Piece::Set(ranges));
                at = close;
            }
            byte => pieces.push(Piece::Byte(byte)),
        }
        at += 1;
    }
    Some(pieces)
}

/// Whether `path` is the destination `line` names: the same parent, and a leaf the line's leaf matches.
pub(crate) fn matches(line: &str, path: &str) -> bool {
    let (Some((parent, leaf)), Some((want, name))) = (line.rsplit_once('/'), path.rsplit_once('/')) else { return false };
    if parent != want || name.is_empty() || name.contains('/') {
        return false;
    }
    if name.starts_with('.') && !leaf.starts_with('.') {
        return false;
    }
    pattern(leaf).is_some_and(|pieces| fits(&pieces, name.as_bytes()))
}

/// Whether the pieces match all of `name`.
fn fits(pieces: &[Piece], name: &[u8]) -> bool {
    match pieces.split_first() {
        None => name.is_empty(),
        Some((Piece::Byte(byte), rest)) => name.first() == Some(byte) && fits(rest, &name[1..]),
        Some((Piece::Set(ranges), rest)) => name.first().is_some_and(|byte| ranges.iter().any(|(low, high)| (low..=high).contains(&byte))) && fits(rest, &name[1..]),
        Some((Piece::Any, rest)) => (1..=name.len()).any(|taken| fits(rest, &name[taken..])),
    }
}
