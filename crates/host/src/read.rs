//! Reads Node paths without following a final symlink. A regular file's digest can guard a subsequent write.
//! Each requested byte range is read from the same open file as its digest.

use std::fs as stdfs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};

use serde::Serialize;

use crate::fs::NOFOLLOW;
use crate::{absolute, invalid, Failure, System};

/// `O_PATH`: the descriptor names the path itself, a link included, and opens nothing for reading.
const PATH: i32 = 0o10_000_000;
/// `O_NONBLOCK`: a pipe swapped in for the file never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `O_NOATIME`: reading the bytes leaves the access time as it was. The kernel refuses it (`EPERM`) to a caller that neither
/// owns the file nor holds `CAP_FOWNER`; that read fails rather than open plainly, so a read never writes.
const NOATIME: i32 = 0o1_000_000;
/// The most bytes one range holds: its base64 (about 43.7 KiB) and the rest of the answer fit one reply.
const MOST: u32 = 32 * 1024;
/// `O_DIRECTORY`: the open fails unless the path is a folder.
const DIRECTORY: i32 = 0o200_000;
/// The most directory names one `entries` answer holds, and the most a stored symlink target holds.
const LIST_LIMIT: u32 = 64;
const TARGET_BOUND: usize = 4096;
/// How many directory names are read before the answer is truncated without a further scan.
const SCAN: usize = 4096;

/// A Node path and an optional request for file bytes or directory entries.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize), serde(deny_unknown_fields))]
pub struct FileRead {
    /// Absolute path on the Node.
    pub path: String,
    /// Optional byte range of a regular file.
    pub content: Option<ReadRange>,
    /// Optional directory page or symlink target.
    pub entries: Option<ReadEntries>,
}

/// The byte range to include alongside a regular file's digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize), serde(deny_unknown_fields))]
pub struct ReadRange {
    /// Starting byte offset.
    pub offset: u64,
    /// Number of bytes requested, between 1 and 32768.
    pub length: u32,
}

/// A page of directory entries. A symlink returns its stored target.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize), serde(deny_unknown_fields))]
pub struct ReadEntries {
    /// Maximum number of names, between 1 and 64.
    pub limit: u32,
    /// Last directory name from the previous page.
    pub after: Option<String>,
}

/// What `entries` adds. A symlink's `target` is the stored text. A directory's `names` are its own names, at most `limit`,
/// sorted. `truncated` is a target or a directory that does not fit. `absent` is any other type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Listing {
    /// The stored symlink target, not followed.
    Target {
        /// The target stored in the link.
        target: String,
    },
    /// The stored target or the directory does not fit the bound.
    Truncated,
    /// The directory's own names.
    Names {
        /// Sorted child names in this page.
        names: Vec<String>,
        /// Whether more names might follow.
        truncated: bool,
    },
    /// The path is not a symlink and not a directory.
    Absent,
}

/// The bytes of the asked range: `length` of them from `offset`, fewer at the end of the file, none at or past it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Content {
    /// Where the range starts, as asked.
    pub offset: u64,
    /// How many bytes it holds.
    pub length: u32,
    /// The bytes, in standard base64 with padding.
    pub base64: String,
}

/// What the path holds. `sha256` is set for a plain file only; owner, group and mode are those of the path itself, also of
/// a link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Read {
    /// Nothing is at the path.
    Absent,
    /// Something is at the path.
    Present {
        /// `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`.
        #[serde(rename = "type")]
        kind: &'static str,
        /// The SHA-256 of a plain file's bytes, in lower-case hex; `None` for anything else.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// The owner's user id.
        uid: u32,
        /// The owner's group id.
        gid: u32,
        /// Octal permission bits, such as `0644`.
        mode: String,
        /// The asked range of a plain file, read in the open that `sha256` digests; `None` when the order asks none.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Content>,
        /// The plain file's length in bytes, with `content` only.
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        /// With `entries`: the stored symlink target or the directory's names. Absent from every other answer.
        #[serde(skip_serializing_if = "Option::is_none")]
        listing: Option<Listing>,
    },
}

/// Reads the path itself and optionally includes the requested byte range or directory page.
///
/// # Errors
///
/// Returns `host.input_invalid` for invalid paths or options and `file.read_failed` for failed reads.
pub fn file_read(system: &impl System, input: &FileRead) -> Result<Read, Failure> {
    let FileRead {
        path,
        content,
        entries,
    } = input;
    if !absolute(path) || (entries.is_some() && !crate::bounded(path)) {
        return Err(invalid("path"));
    }
    if content.is_some() && entries.is_some() {
        return Err(invalid("entries: request without content"));
    }
    if entries.as_ref().is_some_and(|entries| {
        !(1..=LIST_LIMIT).contains(&entries.limit)
            || entries.after.as_ref().is_some_and(|after| !one_name(after))
    }) {
        return Err(invalid("entries limit or pagination name"));
    }
    if content
        .as_ref()
        .is_some_and(|range| !(1..=MOST).contains(&range.length))
    {
        return Err(invalid("content length: 1 to 32768"));
    }
    match entries {
        Some(entries) => read_listed(system, path, entries),
        None => read_node(system, path, content.as_ref()),
    }
}

/// The Node's own path, read without following a final link.
fn read_node(
    system: &impl System,
    shown: &str,
    range: Option<&ReadRange>,
) -> Result<Read, Failure> {
    let failed =
        |error: std::io::Error| Failure::new("file.read_failed", format!("{shown}: {error}"));
    let path = system.path(shown);
    let held = match stdfs::File::options()
        .read(true)
        .custom_flags(PATH | NOFOLLOW)
        .open(&path)
    {
        Ok(held) => held,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Read::Absent),
        Err(error) => return Err(failed(error)),
    };
    let meta = held.metadata().map_err(failed)?;
    let kind = meta.file_type();
    let kind = if kind.is_file() {
        "file"
    } else if kind.is_dir() {
        "directory"
    } else if kind.is_symlink() {
        "symlink"
    } else if kind.is_fifo() {
        "fifo"
    } else if kind.is_socket() {
        "socket"
    } else if kind.is_char_device() {
        "char_device"
    } else {
        "block_device"
    };
    if range.is_some() && kind != "file" {
        return Err(failed(std::io::Error::other(format!(
            "content of a {kind}"
        ))));
    }
    let (sha256, content, size) = if kind == "file" {
        // A path descriptor cannot be read: the file opens again, and it must still be the file just looked at.
        let mut stream = stdfs::File::options()
            .read(true)
            .custom_flags(NOFOLLOW | NONBLOCK | NOATIME)
            .open(&path)
            .map_err(failed)?;
        let again = stream.metadata().map_err(failed)?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(failed(std::io::Error::other(
                "the path changed during the read",
            )));
        }
        let (sha256, content, size) = pass(&mut stream, range).map_err(failed)?;
        (Some(sha256), content, size)
    } else {
        (None, None, None)
    };
    Ok(Read::Present {
        kind,
        sha256,
        uid: meta.uid(),
        gid: meta.gid(),
        mode: format!("{:04o}", meta.mode() & 0o7777),
        content,
        size,
        listing: None,
    })
}

/// The Node path with `entries`: a symlink answers its stored target, a directory its own names up to `limit`, and any
/// other type answers the listing absent. The open does not follow a final link, and a name is never joined onto the path.
fn read_listed(system: &impl System, shown: &str, entries: &ReadEntries) -> Result<Read, Failure> {
    let failed =
        |error: std::io::Error| Failure::new("file.read_failed", format!("{shown}: {error}"));
    let path = system.path(shown);
    let held = match stdfs::File::options()
        .read(true)
        .custom_flags(PATH | NOFOLLOW)
        .open(&path)
    {
        Ok(held) => held,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Read::Absent),
        Err(error) => return Err(failed(error)),
    };
    let meta = held.metadata().map_err(failed)?;
    let kind = meta.file_type();
    let (kind, listing) = if kind.is_symlink() {
        if entries.after.is_some() {
            return Err(invalid("entries after: a directory"));
        }
        // The empty path reads this descriptor, so a name replaced underneath cannot supply a different target.
        let target =
            rustix::fs::readlinkat(&held, "", Vec::new()).map_err(|error| failed(error.into()))?;
        let listing = match target.to_str() {
            Ok(text) if text.len() <= TARGET_BOUND => Listing::Target {
                target: text.to_owned(),
            },
            Ok(_) => Listing::Truncated,
            Err(_) => return Err(failed(std::io::Error::other("a target that is not UTF-8"))),
        };
        ("symlink", listing)
    } else if kind.is_dir() {
        let dir = stdfs::File::options()
            .read(true)
            .custom_flags(NOFOLLOW | DIRECTORY | NOATIME)
            .open(&path)
            .map_err(failed)?;
        let again = dir.metadata().map_err(failed)?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(failed(std::io::Error::other(
                "the path changed during the read",
            )));
        }
        let mut names = Vec::new();
        let mut scanned_out = false;
        let errno = |error| failed(std::io::Error::from(error));
        for entry in rustix::fs::Dir::read_from(&dir).map_err(errno)? {
            let name = entry.map_err(errno)?.file_name().to_owned();
            if name == c"." || name == c".." {
                continue;
            }
            let Ok(text) = name.to_str() else {
                return Err(failed(std::io::Error::other("a name that is not UTF-8")));
            };
            if text.contains('/') || text.contains('\0') || text == "." || text == ".." {
                return Err(failed(std::io::Error::other(
                    "a name that leaves the directory",
                )));
            }
            if names.len() == SCAN {
                scanned_out = true;
                break;
            }
            names.push(text.to_owned());
        }
        names.sort();
        let after = entries.after.as_deref();
        let mut rest = names
            .into_iter()
            .filter(|name| after.is_none_or(|after| name.as_str() > after))
            .peekable();
        let limit = usize::try_from(entries.limit).unwrap_or(usize::MAX);
        let mut chosen = Vec::new();
        while chosen.len() < limit {
            let Some(name) = rest.next() else { break };
            chosen.push(name);
        }
        let mut truncated = rest.peek().is_some() || scanned_out;
        let present = |names: Vec<String>, truncated: bool| Read::Present {
            kind: "directory",
            sha256: None,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: format!("{:04o}", meta.mode() & 0o7777),
            content: None,
            size: None,
            listing: Some(Listing::Names { names, truncated }),
        };
        while !listing_fits(&present(chosen.clone(), truncated)) {
            if chosen.pop().is_none() {
                return Err(failed(std::io::Error::other(
                    "the listing does not fit one reply",
                )));
            }
            truncated = true;
        }
        return Ok(present(chosen, truncated));
    } else if kind.is_file() {
        if entries.after.is_some() {
            return Err(invalid("entries after: a directory"));
        }
        ("file", Listing::Absent)
    } else {
        return Err(failed(std::io::Error::other(
            "entries of a path that is not a file, directory or symlink",
        )));
    };
    Ok(Read::Present {
        kind,
        sha256: None,
        uid: meta.uid(),
        gid: meta.gid(),
        mode: format!("{:04o}", meta.mode() & 0o7777),
        content: None,
        size: None,
        listing: Some(listing),
    })
}

/// One directory name: no slash, no NUL, and neither `.` nor `..`.
fn one_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\0'])
        && name != "."
        && name != ".."
}

/// The answer's JSON string, escapes included, fits the relay's output bound.
fn listing_fits(read: &Read) -> bool {
    crate::output_fits(&serde_json::json!(read).to_string())
}

fn pass(
    stream: &mut impl std::io::Read,
    range: Option<&ReadRange>,
) -> std::io::Result<(String, Option<Content>, Option<u64>)> {
    let mut tee = Tee {
        hasher: sha2::Sha256::default(),
        at: 0,
        range,
        bytes: Vec::new(),
    };
    std::io::copy(stream, &mut tee)?;
    let content = match range {
        Some(range) => Some(Content {
            offset: range.offset,
            length: u32::try_from(tee.bytes.len()).map_err(std::io::Error::other)?,
            base64: (base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &tee.bytes,
            )),
        }),
        None => None,
    };
    let size = range.is_some().then_some(tee.at);
    Ok((hex(tee.hasher), content, size))
}

/// One pass over a file's bytes: every byte goes to the digest, and those inside the asked range are kept, so the range and
/// the digest come from the same bytes. The file is read in pieces, so a large file never sits in memory.
struct Tee<'a> {
    hasher: sha2::Sha256,
    /// How many bytes have passed: the file's length once the pass ends.
    at: u64,
    range: Option<&'a ReadRange>,
    bytes: Vec<u8>,
}

impl std::io::Write for Tee<'_> {
    fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(&mut self.hasher, piece);
        let after = self
            .at
            .saturating_add(u64::try_from(piece.len()).map_err(std::io::Error::other)?);
        if let Some(range) = self.range {
            let end = range.offset.saturating_add(u64::from(range.length));
            let start = range.offset.max(self.at);
            let stop = end.min(after);
            if start < stop {
                let from = usize::try_from(start - self.at).map_err(std::io::Error::other)?;
                let to = usize::try_from(stop - self.at).map_err(std::io::Error::other)?;
                self.bytes.extend_from_slice(&piece[from..to]);
            }
        }
        self.at = after;
        Ok(piece.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The lower-case hex of a finished digest.
fn hex(hasher: sha2::Sha256) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}
