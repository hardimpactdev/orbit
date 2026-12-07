//! Locks shared by writers of the same files: exclusive `flock` guards that unlock explicitly on drop so a child forked
//! by another thread never keeps a lock held across the fork-to-exec window.
//!
//! - [`lock_exclusive`]: an exclusive `flock` on a caller-named path (role lock, websocket registry lock).
//! - [`lock_private`]: ported from `apps/agent/src/commands/caddy.rs` (`lock_at`, Orbit `feat/gateway-rust-migration`),
//!   an owner-private `0600` lock file inside an owner-private `0700` directory (Caddy publication lock).

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Failure, System};

/// How long a writer waits by default for another one holding the lock.
pub const LOCK_WAIT: Duration = Duration::from_secs(60);

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Takes the exclusive lock on `path`, or fails with `host.lock_busy` once it stayed held past `wait`.
///
/// # Errors
///
/// `host.lock_invalid` when the lock file cannot be opened (a link at the path included), `host.lock_busy` past `wait`, and
/// `host.lock_failed` when the lock call itself fails.
pub fn lock_exclusive(
    system: &impl System,
    path: &str,
    wait: Duration,
) -> Result<FileLock, Failure> {
    let local = system.path(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(crate::fs::NOFOLLOW)
        .open(&local)
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    acquire(system, file, local, path, wait)
}

/// Takes an exclusive lock on an owner-private `0600` file inside an owner-private `0700` directory (for example
/// `/run/lock/<prefix>/caddy.lock` owned by `0:0`). Creates the parent directory with mode `0700` when absent, refuses
/// symlinks, non-private directories, wrong owners, and files replaced during acquisition.
///
/// # Errors
///
/// `host.lock_invalid` when the lock directory or file fails its ownership, mode, symlink, or identity checks;
/// `host.lock_busy` when another holder keeps the lock past `wait`; `host.lock_failed` when `flock` itself fails.
pub fn lock_private(
    system: &impl System,
    path: &str,
    uid: u32,
    gid: u32,
    wait: Duration,
) -> Result<FileLock, Failure> {
    let local = system.path(path);
    let directory = local
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| Failure::new("host.lock_invalid", "lock path has no parent directory"))?;
    match DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(Failure::new("host.lock_invalid", error.to_string())),
    }
    let dir_meta = fs::symlink_metadata(directory)
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    if !dir_meta.is_dir()
        || dir_meta.uid() != uid
        || dir_meta.gid() != gid
        || dir_meta.mode() & 0o7777 != 0o700
    {
        return Err(Failure::new(
            "host.lock_invalid",
            "the lock directory is not private to its owner",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(crate::fs::NOFOLLOW)
        .open(&local)
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    if !meta.is_file() || meta.uid() != uid || meta.gid() != gid || meta.nlink() != 1 {
        return Err(Failure::new(
            "host.lock_invalid",
            "the lock is not an owner-private regular file",
        ));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    let lock = acquire(system, file, local.clone(), path, wait)?;
    let live = fs::symlink_metadata(&local)
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    if live.dev() != meta.dev() || live.ino() != meta.ino() || live.nlink() != 1 {
        return Err(Failure::new(
            "host.lock_invalid",
            "the lock file changed during acquisition",
        ));
    }
    Ok(lock)
}

fn acquire(
    system: &impl System,
    file: File,
    local: PathBuf,
    path: &str,
    wait: Duration,
) -> Result<FileLock, Failure> {
    let deadline = system.now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLock { file, path: local }),
            Err(std::fs::TryLockError::WouldBlock) if system.now() < deadline => {
                system.sleep(POLL_INTERVAL);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(Failure::new(
                    "host.lock_busy",
                    format!("{path} stayed held past the lock deadline"),
                ))
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(Failure::new("host.lock_failed", error.to_string()))
            }
        }
    }
}

/// An exclusive `flock` on one file, released when the guard drops.
///
/// Closing our descriptor alone does not release the lock while a process forked by another thread still shares it
/// before exec, so the guard unlocks explicitly.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// The resolved lock file path this guard holds.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_ids(path: &Path) -> (u32, u32) {
        let meta = fs::metadata(path).expect("metadata");
        (meta.uid(), meta.gid())
    }

    #[test]
    fn releases_the_lock_even_if_a_child_inherited_the_descriptor() {
        let dir = tempfile::tempdir().expect("scratch");
        let path = dir.path().join("writer.lock");
        let path = path.to_str().expect("utf-8 path");
        let system = crate::NodeSystem::new();
        let held = lock_exclusive(&system, path, Duration::ZERO).expect("free lock");
        // A process forked by another thread shares this open file description until it execs.
        let _inherited = held.file.try_clone().expect("duplicate descriptor");
        assert_eq!(
            lock_exclusive(&system, path, Duration::ZERO)
                .expect_err("held")
                .code,
            "host.lock_busy"
        );
        drop(held);
        assert!(lock_exclusive(&system, path, Duration::ZERO).is_ok());
    }

    #[test]
    fn private_lock_is_0600_in_0700_dir_and_refuses_symlinks_and_public_dirs() {
        let dir = tempfile::tempdir().expect("scratch");
        let (uid, gid) = own_ids(dir.path());
        let lock_path = dir.path().join("locks/caddy.lock");
        let lock_str = lock_path.to_str().expect("utf-8 path");
        let system = crate::NodeSystem::new();

        let held = lock_private(&system, lock_str, uid, gid, Duration::ZERO).expect("private lock");
        assert_eq!(held.path(), lock_path.as_path());
        assert_eq!(
            fs::metadata(&lock_path).expect("file").mode() & 0o7777,
            0o600
        );
        assert_eq!(
            fs::metadata(lock_path.parent().expect("dir"))
                .expect("dir")
                .mode()
                & 0o7777,
            0o700
        );
        assert_eq!(
            lock_private(&system, lock_str, uid, gid, Duration::ZERO)
                .expect_err("busy")
                .code,
            "host.lock_busy"
        );
        drop(held);

        // Symlink at the lock path is refused without touching its target.
        fs::remove_file(&lock_path).expect("remove");
        let outside = dir.path().join("outside");
        fs::write(&outside, "keep").expect("write");
        std::os::unix::fs::symlink(&outside, &lock_path).expect("symlink");
        assert_eq!(
            lock_private(&system, lock_str, uid, gid, Duration::ZERO)
                .expect_err("symlink refused")
                .code,
            "host.lock_invalid"
        );
        assert_eq!(fs::read_to_string(&outside).expect("read"), "keep");
        fs::remove_file(&lock_path).expect("remove symlink");

        // World/group-readable lock directory is refused and creates no lock file.
        fs::set_permissions(
            lock_path.parent().expect("dir"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("chmod 755");
        assert_eq!(
            lock_private(&system, lock_str, uid, gid, Duration::ZERO)
                .expect_err("public dir refused")
                .code,
            "host.lock_invalid"
        );
        assert!(!lock_path.exists());
    }
}
