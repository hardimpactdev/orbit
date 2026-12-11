//! Atomic publication of whole files on Unix (Linux and macOS).
//!
//! [`publish_file`] replaces a file so that a reader, or the next boot after a crash, sees either the old bytes or the
//! new ones, never a part, and never a secret that was briefly readable by others:
//!
//! 1. The bytes go to a scratch file beside the destination with a name only this call holds. It is created with
//!    `O_CREAT | O_EXCL | O_NOFOLLOW` and mode `0600`, so a planted file or symlink at that name is never written
//!    through, and the content is private from the first byte.
//! 2. Owner and final mode are set on the open file descriptor (`fchown`, then `fchmod`), never by path.
//! 3. The file is synced, renamed over the destination, and the folder is synced so the new name survives a crash.
//!
//! `rename(2)` replaces a symlink at the destination with the new file; it never follows it. The old file stays whole
//! until the rename, so a failure at any step leaves it as it was, and the scratch file is removed (only while its name
//! still holds the file this call created).

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, fchown,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Writes `content` to `dest` atomically with permission bits `mode`, creating a missing parent folder with mode
/// `0700`. See the crate docs for the guarantees.
///
/// # Errors
///
/// The I/O error of the folder's creation, the scratch file's creation, write, sync or rename, or the folder's sync.
/// On an error before the rename the destination is as it was and no scratch file is left.
pub fn publish_file(dest: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    Publish::new(mode).create_parent(0o700).write(dest, content)
}

/// Like [`publish_file`], but leaves `dest` alone when it already is a regular file with `content`. Its mode is still
/// corrected in place on the opened file. Answers whether the content was replaced.
///
/// # Errors
///
/// As [`publish_file`], plus the error of correcting the mode of an unchanged file.
pub fn publish_file_if_changed(dest: &Path, content: &[u8], mode: u32) -> io::Result<bool> {
    Publish::new(mode)
        .create_parent(0o700)
        .write_if_changed(dest, content)
}

/// How a file is published: its mode, optional owner, whether a missing parent folder is created, and whether an
/// existing destination may be replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Publish {
    mode: u32,
    owner: Option<(u32, u32)>,
    parent_mode: Option<u32>,
    replace: bool,
}

impl Publish {
    /// Publishes with permission bits `mode` and the writer's own owner, into a folder that must already exist,
    /// replacing any destination.
    pub const fn new(mode: u32) -> Self {
        Self {
            mode,
            owner: None,
            parent_mode: None,
            replace: true,
        }
    }

    /// Sets the published file's user and group ids (`fchown` on the scratch file before its mode is set).
    pub const fn owner(mut self, uid: u32, gid: u32) -> Self {
        self.owner = Some((uid, gid));
        self
    }

    /// Creates the missing folders of the destination's path with `mode`. Folders that exist keep their mode.
    pub const fn create_parent(mut self, mode: u32) -> Self {
        self.parent_mode = Some(mode);
        self
    }

    /// Refuses to replace anything at the destination, including a symlink: the file appears there whole, or the call
    /// fails with [`io::ErrorKind::AlreadyExists`]. For a file that must be made once and never overwritten, such as a
    /// generated key.
    pub const fn no_replace(mut self) -> Self {
        self.replace = false;
        self
    }

    /// Publishes `content` to `dest`.
    ///
    /// # Errors
    ///
    /// As [`publish_file`]; with [`Publish::no_replace`], [`io::ErrorKind::AlreadyExists`] when `dest` exists.
    pub fn write(&self, dest: &Path, content: &[u8]) -> io::Result<()> {
        let folder = folder(dest)?;
        if let Some(mode) = self.parent_mode {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(mode)
                .create(folder)?;
        }
        let scratch = Scratch::create(dest, content, self)?;
        if self.replace {
            fs::rename(&scratch.path, dest)?;
        } else {
            // link(2) never replaces or follows what is at `dest`.
            fs::hard_link(&scratch.path, dest)?;
        }
        drop(scratch);
        File::open(folder)?.sync_all()
    }

    /// Publishes `content` to `dest` unless it already is a regular file with that content, whose owner and mode are
    /// then corrected on the opened file. Answers whether the content was replaced.
    ///
    /// # Errors
    ///
    /// As [`Publish::write`], plus the error of correcting an unchanged file's owner or mode.
    pub fn write_if_changed(&self, dest: &Path, content: &[u8]) -> io::Result<bool> {
        if let Some(file) = open_same(dest, content)? {
            let meta = file.metadata()?;
            if let Some((uid, gid)) = self.owner
                && (meta.uid(), meta.gid()) != (uid, gid)
            {
                fchown(&file, Some(uid), Some(gid))?;
            }
            if meta.mode() & 0o7777 != self.mode {
                file.set_permissions(fs::Permissions::from_mode(self.mode))?;
            }
            return Ok(false);
        }
        self.write(dest, content)?;
        Ok(true)
    }
}

/// The folder that holds `dest`: `.` for a bare file name.
fn folder(dest: &Path) -> io::Result<&Path> {
    if dest.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the destination has no file name",
        ));
    }
    Ok(match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    })
}

/// The regular file at `dest`, opened without following a symlink, when it holds exactly `content`. A missing file, a
/// symlink or anything else that is not a regular file answers `None`.
fn open_same(dest: &Path, content: &[u8]) -> io::Result<Option<File>> {
    let file = match File::options()
        .read(true)
        // O_NONBLOCK: a FIFO planted at `dest` must not block the open.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dest)
    {
        Ok(file) => file,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    let Ok(len) = u64::try_from(content.len()) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() != len {
        return Ok(None);
    }
    let mut current = Vec::with_capacity(content.len());
    (&file)
        .take(len.saturating_add(1))
        .read_to_end(&mut current)?;
    Ok((current == content).then_some(file))
}

/// A scratch file this call created beside the destination. Dropped, it removes itself, but only while its name still
/// holds the file it created.
struct Scratch {
    path: PathBuf,
    file: File,
}

impl Scratch {
    fn create(dest: &Path, content: &[u8], publish: &Publish) -> io::Result<Self> {
        let (path, file) = exclusive(dest)?;
        let mut scratch = Self { path, file };
        if let Some((uid, gid)) = publish.owner {
            fchown(&scratch.file, Some(uid), Some(gid))?;
        }
        // After fchown, which may clear set-id bits.
        scratch
            .file
            .set_permissions(fs::Permissions::from_mode(publish.mode))?;
        scratch.file.write_all(content)?;
        scratch.file.sync_all()?;
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let (Ok(held), Ok(named)) = (self.file.metadata(), fs::symlink_metadata(&self.path))
            && (held.dev(), held.ino()) == (named.dev(), named.ino())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Creates a new private file beside `dest` under a name no other file holds: `.<name>.<pid>-<nanos><count>.tmp`.
fn exclusive(dest: &Path) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let folder = folder(dest)?;
    let name = dest
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    exclusive_among(|| {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        folder.join(format!(
            ".{name}.{}-{nanos:08x}{count:04x}.tmp",
            std::process::id()
        ))
    })
}

/// Creates the first of `names` that nothing holds, mode `0600`. A name held by any file, symlink included, is skipped
/// and never opened.
fn exclusive_among(mut names: impl FnMut() -> PathBuf) -> io::Result<(PathBuf, File)> {
    for _ in 0..64 {
        let path = names();
        match File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("no free scratch name"))
}

#[cfg(test)]
mod tests;
