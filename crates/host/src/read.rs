//! Reads Node paths without following a final symlink. Each requested range comes from the same
//! open file as its digest.

use std::fs as stdfs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};

use crate::fs::NOFOLLOW;
use crate::{absolute, invalid, Failure, System};

/// `O_PATH`: the descriptor names the path itself, a link included, and opens nothing for reading.
const PATH: i32 = 0o10_000_000;
/// `O_NONBLOCK`: a pipe swapped in for the file never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `O_NOATIME`: reading the bytes leaves the access time as it was. The kernel refuses it (`EPERM`) to a caller that neither
/// owns the file nor holds `CAP_FOWNER`; that read fails rather than open plainly, so a read never writes.
const NOATIME: i32 = 0o1_000_000;
/// Maximum number of bytes returned by one range read.
const MOST: u32 = 32 * 1024;

/// A Node path and an optional range of its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRead {
    /// Absolute path on the Node.
    pub path: String,
    /// Optional byte range of a regular file.
    pub content: Option<ReadRange>,
}

/// The byte range to include alongside a regular file's digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRange {
    /// Starting byte offset.
    pub offset: u64,
    /// Number of bytes requested, between 1 and 32768.
    pub length: u32,
}

/// Bytes returned from a requested range, shortened at the end of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    /// Where the range starts, as asked.
    pub offset: u64,
    /// File bytes in the range.
    pub bytes: Vec<u8>,
}

/// What the path holds. `sha256` is set for a plain file only; owner, group and mode are those of the path itself, also of
/// a link.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Read {
    /// Nothing is at the path.
    Absent,
    /// Something is at the path.
    Present {
        /// `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`.
        kind: &'static str,
        /// The SHA-256 of a plain file's bytes, in lower-case hex; `None` for anything else.
        sha256: Option<String>,
        /// The owner's user id.
        uid: u32,
        /// The owner's group id.
        gid: u32,
        /// Octal permission bits, such as `0644`.
        mode: String,
        /// The asked range of a plain file, read in the open that `sha256` digests; `None` when the order asks none.
        content: Option<Content>,
        /// The plain file's length in bytes, with `content` only.
        size: Option<u64>,
    },
}

/// Reads the path itself and optionally includes the requested byte range.
///
/// # Errors
///
/// Returns `host.input_invalid` for invalid paths or options and `file.read_failed` for failed reads.
pub fn file_read(system: &impl System, input: &FileRead) -> Result<Read, Failure> {
    let FileRead {
        path: shown,
        content,
    } = input;
    if !absolute(shown) {
        return Err(invalid("path"));
    }
    if content
        .as_ref()
        .is_some_and(|range| !(1..=MOST).contains(&range.length))
    {
        return Err(invalid("content length: 1 to 32768"));
    }
    let range = content.as_ref();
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
    })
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
    let content = range.map(|range| Content {
        offset: range.offset,
        bytes: tee.bytes,
    });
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
