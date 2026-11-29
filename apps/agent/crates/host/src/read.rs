//! `file.read`: the digest, type, owner and mode of one path, read only, and a plain file's bytes only when asked, by range. It
//! never follows a final link: the Gateway sends the digest back as a guard (`from_sha256`) on the write that follows, and
//! joins the ranges of a file larger than one reply against that one digest.

use std::fs as stdfs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};

use serde::{Deserialize, Serialize};

use crate::fs::NOFOLLOW;
use crate::{absolute, invalid, parse, Failure, System};

/// `O_PATH`: the descriptor names the path itself, a link included, and opens nothing for reading.
const PATH: i32 = 0o10_000_000;
/// `O_NONBLOCK`: a pipe swapped in for the file never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `O_NOATIME`: reading the bytes leaves the access time as it was. The kernel refuses it (`EPERM`) to a caller that neither
/// owns the file nor holds `CAP_FOWNER`; that read fails rather than open plainly, so a read never writes.
const NOATIME: i32 = 0o1_000_000;
/// The most bytes one range holds: its base64 (about 43.7 KiB) and the rest of the answer fit one reply.
const MOST: u32 = 32 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
}

/// The range `content` asks for. It is read by name only, from an object, so a positional order decodes as before it existed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    offset: u64,
    length: u32,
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
    },
}

/// Reads the path without following a final link and answers what it holds, with `content` also the bytes of one range of a
/// plain file. Changes nothing.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `file.read_failed` for any read that fails or `content`
/// on anything but a plain file: only a path that is not there answers absent.
pub fn file_read(system: &impl System, input: &serde_json::Value) -> Result<Read, Failure> {
    let (input, range) = match input {
        serde_json::Value::Object(fields) if fields.contains_key("content") => {
            let mut fields = fields.clone();
            let range = fields.remove("content");
            (serde_json::Value::Object(fields), range)
        }
        _ => (input.clone(), None),
    };
    let input: Input = parse(&input)?;
    if !absolute(&input.path) {
        return Err(invalid("path"));
    }
    // Present at all, `null` included, it is an object of `offset` and a `length` of 1 to 32 KiB.
    let range = match range {
        None => None,
        Some(range @ serde_json::Value::Object(_)) => Some(parse::<Range>(&range)?),
        Some(_) => return Err(invalid("content: an object")),
    };
    if range.as_ref().is_some_and(|range| range.length == 0 || range.length > MOST) {
        return Err(invalid("content length: 1 to 32768"));
    }
    let shown = &input.path;
    let failed = |error: std::io::Error| Failure::new("file.read_failed", format!("{shown}: {error}"));
    let path = system.path(shown);
    let held = match stdfs::File::options().read(true).custom_flags(PATH | NOFOLLOW).open(&path) {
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
        return Err(failed(std::io::Error::other(format!("content of a {kind}"))));
    }
    let (sha256, content, size) = if kind == "file" {
        // A path descriptor cannot be read: the file opens again, and it must still be the file just looked at.
        let mut stream = stdfs::File::options().read(true).custom_flags(NOFOLLOW | NONBLOCK | NOATIME).open(&path).map_err(failed)?;
        let again = stream.metadata().map_err(failed)?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(failed(std::io::Error::other("the path changed during the read")));
        }
        let mut tee = Tee { hasher: sha2::Sha256::default(), at: 0, range: range.as_ref(), bytes: Vec::new() };
        std::io::copy(&mut stream, &mut tee).map_err(failed)?;
        let content = match range.as_ref() {
            Some(range) => Some(Content {
                offset: range.offset,
                length: u32::try_from(tee.bytes.len()).map_err(std::io::Error::other).map_err(failed)?,
                base64: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &tee.bytes),
            }),
            None => None,
        };
        let size = range.is_some().then_some(tee.at);
        (Some(hex(tee.hasher)), content, size)
    } else {
        (None, None, None)
    };
    Ok(Read::Present { kind, sha256, uid: meta.uid(), gid: meta.gid(), mode: format!("{:04o}", meta.mode() & 0o7777), content, size })
}

/// One pass over a file's bytes: every byte goes to the digest, and those inside the asked range are kept, so the range and
/// the digest come from the same bytes. The file is read in pieces, so a large file never sits in memory.
struct Tee<'a> {
    hasher: sha2::Sha256,
    /// How many bytes have passed: the file's length once the pass ends.
    at: u64,
    range: Option<&'a Range>,
    bytes: Vec<u8>,
}

impl std::io::Write for Tee<'_> {
    fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(&mut self.hasher, piece);
        let after = self.at.saturating_add(u64::try_from(piece.len()).map_err(std::io::Error::other)?);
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
    hasher.finalize().iter().fold(String::with_capacity(64), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
