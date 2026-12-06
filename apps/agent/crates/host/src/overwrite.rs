//! `file.overwrite_in_place`: rewrite one existing regular file through its own inode, so a single-file bind mount of it
//! in a running container sees the new bytes. A rename would leave the mount on the old inode.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;

use serde::Deserialize;
use serde_json::Value;

use crate::{absolute, invalid, parse, sha256, BlobRef, Failure, System, DIGEST};

/// The largest file the primitive rewrites: a configuration file, not data.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    /// The digest the live file must hold before the write: the content the caller read and means to replace.
    from_sha256: String,
    content: BlobRef,
}

/// Rewrites the file at `path` with the blob's bytes, in place: the same inode, owner and mode. Answers 0 when it already
/// holds them, 1 after a rewrite.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape; the blob failures of the content;
/// `file.overwrite_missing` when the path is not an existing regular file (a link is refused, never followed);
/// `file.overwrite_changed` when the live file holds neither `from_sha256` nor the new bytes; `file.overwrite_failed`
/// for a failed read, write or sync.
pub fn file_overwrite_in_place(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    if !absolute(&input.path) || !DIGEST.is_match(&input.from_sha256) {
        return Err(invalid("path or from_sha256"));
    }
    let desired = input.content.bytes(system)?;
    if !u64::try_from(desired.len()).is_ok_and(|length| length <= MAX_BYTES) {
        return Err(invalid("content too large"));
    }
    let path = system.path(&input.path);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|_| missing(&input.path))?;
    let meta = file.metadata().map_err(|_| missing(&input.path))?;
    if !meta.is_file() {
        return Err(missing(&input.path));
    }
    if meta.len() > MAX_BYTES {
        return Err(failed(&input.path, "the live file is too large"));
    }
    let live = read_all(&mut file).map_err(|error| failed(&input.path, &error.to_string()))?;
    let wanted = sha256(&desired);
    let current = sha256(&live);
    if current == wanted {
        return Ok(0);
    }
    if current != input.from_sha256 {
        return Err(Failure::new(
            "file.overwrite_changed",
            format!("{}: holds {current}, neither the expected {} nor the new bytes", input.path, input.from_sha256),
        ));
    }
    write_all(&mut file, &desired).map_err(|error| failed(&input.path, &error.to_string()))?;
    Ok(1)
}

fn read_all(file: &mut File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_all(file: &mut File, bytes: &[u8]) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn missing(path: &str) -> Failure {
    Failure::new("file.overwrite_missing", format!("{path} is not an existing regular file"))
}

fn failed(path: &str, detail: &str) -> Failure {
    Failure::new("file.overwrite_failed", format!("{path}: {detail}"))
}
