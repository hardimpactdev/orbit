//! Takes one executable out of a ZIP archive, bounded, for a release published as a ZIP (Bun's) whose one binary is
//! all a caller keeps. The `zip` crate parses the archive; this module bounds what it may parse and refuses what a
//! release should never hold: an archive over [`MAX_ARCHIVE_BYTES`] (checked before it is opened), data before or
//! between its records, more than [`MAX_ENTRIES`] entries or a central directory over [`MAX_CENTRAL_BYTES`], entries
//! that overlap, and any entry whose name escapes the folder, is named twice (exactly or once normalized), is a link or
//! is encrypted. Exactly one regular, executable file may match the caller's choice; its bytes are capped at its
//! recorded size and the caller's bound, and must match the recorded CRC-32.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

use ::zip::ZipArchive;
use ::zip::read::{ArchiveOffset, Config, ZipReadOptions};

/// The largest archive opened at all; Bun's release zips are about 50 MiB.
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
/// The most entries an archive may name.
pub const MAX_ENTRIES: usize = 10_000;
/// The largest central directory (with its end records and comment) an archive may carry.
pub const MAX_CENTRAL_BYTES: u64 = 16 * 1024 * 1024;
/// The file-type bits of a Unix mode, and those of a regular file.
const TYPE_MASK: u32 = 0o170_000;
const REGULAR: u32 = 0o100_000;

fn refuse<T>(what: impl Into<String>) -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, what.into()))
}

fn invalid(error: ::zip::result::ZipError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// `name` as plain relative components, or `None` when it is empty, absolute, holds `.`, `..`, a backslash or a NUL.
/// Names that differ only by repeated or trailing slashes give the same path.
fn plain_path(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    let plain = !name.contains(['\\', '\0'])
        && path.components().all(|c| matches!(c, Component::Normal(_)));
    let normalized: PathBuf = path.components().collect();
    (plain && !normalized.as_os_str().is_empty()).then_some(normalized)
}

/// Writes the one regular, executable file in `archive` whose name `select` accepts to the new file `dest` with mode
/// 0755, and returns its name in the archive. `dest` must not exist; it is never written through a link.
///
/// # Errors
///
/// Fails when the archive is too large or cannot be read as a plain ZIP, holds too many entries, overlapping entries or
/// a name that escapes, repeats, is a link or is encrypted, has no matching file or more than one, the match is not a
/// regular executable, unpacks to more than `max_bytes`, or does not match its recorded size and CRC-32. A partly
/// written `dest` is removed.
pub fn extract_one(
    archive: &Path,
    select: impl Fn(&str) -> bool,
    dest: &Path,
    max_bytes: u64,
) -> io::Result<String> {
    let file = fs::File::open(archive)?;
    let len = file.metadata()?.len();
    if len > MAX_ARCHIVE_BYTES {
        return refuse(format!("the archive is over {MAX_ARCHIVE_BYTES} bytes"));
    }
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut zip = ZipArchive::with_config(config, file).map_err(invalid)?;
    if zip.len() > MAX_ENTRIES {
        return refuse(format!("the archive holds more than {MAX_ENTRIES} entries"));
    }
    if len.saturating_sub(zip.central_directory_start()) > MAX_CENTRAL_BYTES {
        return refuse("the archive's central directory is out of bounds");
    }
    if zip.has_duplicate_names() {
        return refuse("the archive names an entry twice");
    }
    if zip.has_overlapping_entries().map_err(invalid)? {
        return refuse("the archive's entries overlap");
    }
    let mut seen = HashSet::new();
    let mut chosen = None;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(invalid)?;
        let name = entry.name().map_err(invalid)?.into_owned();
        let Some(path) = plain_path(&name).filter(|_| entry.enclosed_name().is_some()) else {
            return refuse(format!("entry {name:?} leaves the folder"));
        };
        if !seen.insert(path) {
            return refuse(format!("entry {name:?} appears twice"));
        }
        if entry.is_symlink() {
            return refuse(format!("entry {name:?} is a link"));
        }
        if entry.encrypted() {
            return refuse(format!("entry {name:?} is encrypted"));
        }
        if !entry.is_dir() && select(&name) && chosen.replace((index, name)).is_some() {
            return refuse("the archive holds more than one matching file");
        }
    }
    let Some((index, name)) = chosen else {
        return refuse("the archive holds no matching file");
    };
    let options = ZipReadOptions::new().enforce_header_consistency(true);
    let mut entry = zip.by_index_with_options(index, options).map_err(invalid)?;
    let executable = entry
        .unix_mode()
        .is_some_and(|mode| mode & TYPE_MASK == REGULAR && mode & 0o111 != 0);
    if !executable {
        return refuse(format!("{name} is not a regular executable file"));
    }
    let size = entry.size();
    if size > max_bytes {
        return refuse(format!("{name} unpacks to more than {max_bytes} bytes"));
    }
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dest)?;
    // Reading to the end makes the crate check the CRC-32; one byte past the recorded size is never written.
    let written =
        io::copy(&mut (&mut entry).take(size.saturating_add(1)), &mut out).and_then(|written| {
            if written == size {
                out.sync_all()
            } else {
                refuse(format!("{name} does not match its recorded size"))
            }
        });
    if let Err(error) = written {
        drop(out);
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    Ok(name)
}

#[cfg(test)]
mod tests;
