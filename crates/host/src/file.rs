//! Converges a file, directory, symlink, or absent path on the Node.

use std::fs as stdfs;
use std::io::Read as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use crate::fs;
use crate::{absolute, invalid, Changes, Failure, Owner, System};

/// The desired state of a path on the Node.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileEnsure<'a> {
    /// A regular file with supplied content.
    File {
        /// Absolute destination path.
        path: String,
        /// Bytes to write.
        content: &'a [u8],
        /// Desired owner and permissions.
        owner: Owner,
    },
    /// A directory, made with its parents when missing.
    Directory {
        /// Absolute directory path.
        path: String,
        /// Desired owner and permissions.
        owner: Owner,
    },
    /// A link replaced atomically when its target differs. An empty directory in its place can be removed.
    Link {
        /// Absolute link path.
        path: String,
        /// Target stored in the link.
        target: String,
        /// Local user who owns the link.
        user: String,
        /// Local group that owns the link.
        group: String,
    },
    /// Nothing at the path.
    Absent {
        /// Absolute path to remove.
        path: String,
        /// Whether to remove the directory and its contents together.
        recursive: bool,
    },
}

/// Converges the path and answers how many changes it made: `0` on a repeat.
///
/// # Errors
///
/// Returns `host.input_invalid` for invalid paths or attributes, and `file.ensure_failed`
/// when a change or read-back fails.
pub fn file_ensure(system: &impl System, input: FileEnsure<'_>) -> Result<Changes, Failure> {
    ensure(system, input).map(|count| Changes { count })
}

fn ensure(system: &impl System, input: FileEnsure<'_>) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("file.ensure_failed", detail);
    match input {
        FileEnsure::File {
            path,
            content,
            owner,
        } => {
            if !absolute(&path) || !owner.valid() {
                return Err(invalid("file"));
            }
            let dest = system.path(&path);
            let ids = owner.ids(system, "file.ensure_failed")?;
            // Replace a link at the destination. Only open a file we observed as regular.
            let changed = if stdfs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_file()) {
                fs::ensure(&dest, content, ids)
            } else {
                fs::replace(&dest, content, ids).map(|()| true)
            }
            .map_err(|error| failed(error.to_string()))?;
            match fs::read(&dest).map_err(|error| failed(error.to_string()))? {
                Some((current, held)) if current == content && held == ids => {}
                _ => return Err(failed(format!("{path} read-back"))),
            }
            Ok(u32::from(changed))
        }
        FileEnsure::Directory { path, owner } => {
            if !absolute(&path) || !owner.valid() {
                return Err(invalid("directory"));
            }
            let ids = owner.ids(system, "file.ensure_failed")?;
            let dest = system.path(&path);
            let mut changes = 0;
            match stdfs::symlink_metadata(&dest) {
                Ok(meta) if meta.file_type().is_dir() => {}
                // A link, even to a folder, or a file in the folder's place is not the folder: nothing behind it changes.
                Ok(_) => return Err(failed(format!("{path} is not a folder"))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    stdfs::create_dir_all(&dest).map_err(|error| failed(error.to_string()))?;
                    changes += 1;
                }
                Err(error) => return Err(failed(error.to_string())),
            }
            // Owner and mode change through the folder itself, opened without following a link.
            let folder = stdfs::File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(&dest)
                .map_err(|error| failed(error.to_string()))?;
            let meta = folder
                .metadata()
                .map_err(|error| failed(error.to_string()))?;
            if (meta.uid(), meta.gid()) != (ids.uid, ids.gid) {
                fchown(&folder, Some(ids.uid), Some(ids.gid))
                    .map_err(|error| failed(error.to_string()))?;
                changes += 1;
            }
            if meta.mode() & 0o7777 != ids.mode {
                folder
                    .set_permissions(stdfs::Permissions::from_mode(ids.mode))
                    .map_err(|error| failed(error.to_string()))?;
                changes += 1;
            }
            let held = stdfs::symlink_metadata(&dest).map_err(|error| failed(error.to_string()))?;
            if !held.file_type().is_dir()
                || (held.uid(), held.gid(), held.mode() & 0o7777) != (ids.uid, ids.gid, ids.mode)
            {
                return Err(failed(format!("{path} read-back")));
            }
            Ok(changes)
        }
        FileEnsure::Link {
            path,
            target,
            user,
            group,
        } => {
            if !absolute(&path)
                || target.is_empty()
                || target.contains(['\n', '\0'])
                || !crate::NAME.is_match(&user)
                || !crate::NAME.is_match(&group)
            {
                return Err(invalid("link"));
            }
            let uid = system.user(&user).map_err(failed)?;
            let gid = system.group(&group).map_err(failed)?;
            link(system, &system.path(&path), &target, uid, gid).map_err(failed)
        }
        FileEnsure::Absent { path, recursive } => {
            if !absolute(&path) {
                return Err(invalid("absent"));
            }
            let dest = system.path(&path);
            let meta = match stdfs::symlink_metadata(&dest) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(error) => return Err(failed(error.to_string())),
            };
            let removed = if meta.file_type().is_dir() {
                if recursive {
                    stdfs::remove_dir_all(&dest)
                } else {
                    stdfs::remove_dir(&dest)
                }
            } else {
                stdfs::remove_file(&dest)
            };
            removed.map_err(|error| failed(error.to_string()))?;
            Ok(1)
        }
    }
}

/// Reads a Node file for transfer, rejecting a final symlink or a non-regular file.
///
/// # Errors
///
/// Returns an error for an invalid path or a source that is missing or cannot be read.
pub fn read_file_source(path: &str) -> Result<Vec<u8>, Failure> {
    if !absolute(path) {
        return Err(invalid("file source path"));
    }
    let source = Path::new(path);
    let failed =
        |error: std::io::Error| Failure::new("file.ensure_failed", format!("{path}: {error}"));
    let missing = || Failure::new("file.source_missing", format!("{path} is missing"));
    let linked = || Failure::new("file.source_link", format!("{path} is a link"));
    let not_file = || {
        Failure::new(
            "file.source_not_file",
            format!("{path} is not a plain file"),
        )
    };
    match stdfs::symlink_metadata(source) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(linked()),
        Ok(meta) if !meta.file_type().is_file() => return Err(not_file()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        Err(error) => return Err(failed(error)),
    }
    // The path can change between the look and the open: the open itself refuses a link, and the opened file must be plain.
    let mut stream = stdfs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) => linked(),
            _ if error.kind() == std::io::ErrorKind::NotFound => missing(),
            _ => failed(error),
        })?;
    let held = stream.metadata().map_err(failed)?;
    if !held.file_type().is_file() {
        return Err(not_file());
    }
    let mut content = Vec::new();
    stream.read_to_end(&mut content).map_err(failed)?;
    Ok(content)
}

fn link(
    system: &impl System,
    dest: &Path,
    target: &str,
    uid: u32,
    gid: u32,
) -> Result<u32, String> {
    let mut changes = 0;
    let current = stdfs::symlink_metadata(dest).ok();
    let points = current
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_symlink())
        && stdfs::read_link(dest).is_ok_and(|link| link == Path::new(target));
    if !points {
        if current.as_ref().is_some_and(stdfs::Metadata::is_dir) {
            stdfs::remove_dir(dest).map_err(|error| error.to_string())?;
        }
        let (temporary, ()) = fs::scratch(dest, "link", |path| {
            std::os::unix::fs::symlink(target, path)
        })
        .map_err(|error| error.to_string())?;
        if let Err(error) = stdfs::rename(&temporary, dest) {
            let _ = stdfs::remove_file(&temporary);
            return Err(error.to_string());
        }
        changes += 1;
    }
    let meta = stdfs::symlink_metadata(dest).map_err(|error| error.to_string())?;
    if (meta.uid(), meta.gid()) != (uid, gid) {
        system.lchown(dest, uid, gid)?;
        changes += 1;
    }
    Ok(changes)
}
