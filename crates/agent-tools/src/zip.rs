//! Unpacks a ZIP release archive, bounded: one executable for a release whose one binary is all a caller keeps (Bun's,
//! [`extract_one`]), or the whole tree under its one top folder for a release that runs from its folder
//! (`chrome-headless-shell`'s, [`extract_tree_under`]). The `zip` crate parses the archive; this module bounds what it
//! may parse and refuses what a release should never hold: an archive over [`MAX_ARCHIVE_BYTES`] (checked before it is
//! opened), data before or between its records, more than [`MAX_ENTRIES`] entries or a central directory over
//! [`MAX_CENTRAL_BYTES`], entries that overlap, and any entry whose name escapes the folder, is named twice (exactly or
//! once normalized), is a link or is encrypted. Each file's bytes are capped at its recorded size and the caller's
//! bound, and must match the recorded CRC-32.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};

use ::zip::ZipArchive;
use ::zip::read::{ArchiveOffset, Config, ZipFile, ZipReadOptions};

/// The largest archive opened at all; Bun's release zips are about 50 MiB, `chrome-headless-shell`'s about 122 MiB.
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
/// The most entries an archive may name.
pub const MAX_ENTRIES: usize = 10_000;
/// The largest central directory (with its end records and comment) an archive may carry.
pub const MAX_CENTRAL_BYTES: u64 = 16 * 1024 * 1024;
/// The file-type bits of a Unix mode, and those of a regular file.
const TYPE_MASK: u32 = 0o170_000;
const REGULAR: u32 = 0o100_000;
const FOLDER: u32 = 0o040_000;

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
    let mut zip = open(archive)?;
    let mut chosen = None;
    for (index, name, is_dir) in entries(&mut zip)? {
        if !is_dir && select(&name) && chosen.replace((index, name)).is_some() {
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
    if let Err(error) = write_new(&mut entry, &name, dest, 0o755) {
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    Ok(name)
}

/// Unpacks every entry of `archive` under its one top folder `top` (`chrome-headless-shell-linux64`) into the empty
/// folder `folder`, without that first part. Each entry must be a regular file or a folder with a Unix mode; a file
/// keeps its mode's `0o755` bits, and a folder gets `0o755`. Nothing is written through a link. A caller that checks
/// the unpacked layout itself removes `folder` on failure.
///
/// # Errors
///
/// Fails on everything [`extract_one`] refuses about the archive and its names, when an entry lies outside `top`, is
/// no regular file or folder, or does not match its recorded size and CRC-32, or when the files unpack to more than
/// `max_bytes` in all.
pub fn extract_tree_under(
    archive: &Path,
    top: &str,
    folder: &Path,
    max_bytes: u64,
) -> io::Result<()> {
    let Some(top) = plain_path(top) else {
        return refuse(format!("{top:?} is no folder name"));
    };
    let mut zip = open(archive)?;
    let mut left = max_bytes;
    for (index, name, _) in entries(&mut zip)? {
        let options = ZipReadOptions::new().enforce_header_consistency(true);
        let mut entry = zip.by_index_with_options(index, options).map_err(invalid)?;
        let Some(relative) =
            plain_path(&name).and_then(|path| path.strip_prefix(&top).ok().map(Path::to_path_buf))
        else {
            return refuse(format!("entry {name:?} is outside {}", top.display()));
        };
        let kind = entry.unix_mode().map(|mode| (mode & TYPE_MASK, mode));
        match kind {
            Some((FOLDER, _)) if entry.is_dir() => {
                if !relative.as_os_str().is_empty() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o755)
                        .create(folder.join(&relative))?;
                }
            }
            Some((REGULAR, mode)) if !entry.is_dir() && !relative.as_os_str().is_empty() => {
                let size = entry.size();
                if size > left {
                    return refuse(format!(
                        "the archive unpacks to more than {max_bytes} bytes"
                    ));
                }
                left -= size;
                let dest = folder.join(&relative);
                if let Some(parent) = dest.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o755)
                        .create(parent)?;
                }
                write_new(&mut entry, &name, &dest, mode & 0o755)?;
            }
            _ => return refuse(format!("entry {name:?} is not a regular file or folder")),
        }
    }
    Ok(())
}

/// Opens `archive` within the archive bounds.
fn open(archive: &Path) -> io::Result<ZipArchive<fs::File>> {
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
    Ok(zip)
}

/// The index, name and folder flag of every entry in `zip`, refusing a name that escapes the folder or repeats once
/// normalized, a link and an encrypted entry.
fn entries(zip: &mut ZipArchive<fs::File>) -> io::Result<Vec<(usize, String, bool)>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(zip.len());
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
        out.push((index, name, entry.is_dir()));
    }
    Ok(out)
}

/// Writes `entry`'s bytes to the new file `dest` with `mode`, never through a link, and syncs it. Reading to the end
/// makes the crate check the CRC-32; one byte past the recorded size is never written.
fn write_new(
    entry: &mut ZipFile<'_, fs::File>,
    name: &str,
    dest: &Path,
    mode: u32,
) -> io::Result<()> {
    let size = entry.size();
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dest)?;
    let written = io::copy(&mut entry.take(size.saturating_add(1)), &mut out)?;
    if written != size {
        return refuse(format!("{name} does not match its recorded size"));
    }
    out.sync_all()
}

#[cfg(test)]
mod tests;
