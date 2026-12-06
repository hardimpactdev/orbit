//! A publication lock that other writers of the same files share: an exclusive `flock` on the lock file the Gateway names,
//! held until the guard drops. Lifted from the route and dns families, whose lock paths were fixed in Rust.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::time::Duration;

use crate::{Failure, System};

/// How long a writer waits for another one holding the lock, as Swamp's writers do.
pub(crate) const WAIT: Duration = Duration::from_secs(60);

/// Takes the exclusive lock on `path`, or fails with `host.lock_busy` once it stayed held past `wait`.
pub(crate) fn exclusive(system: &impl System, path: &str, wait: Duration) -> Result<FileLock, Failure> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(crate::fs::NOFOLLOW)
        .open(system.path(path))
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
    acquire(system, file, path, wait)
}

/// Takes a publication lock in a pinned directory and checks its ownership and identity.
pub(crate) fn checked(system: &impl System, path: &str) -> Result<FileLock, Failure> {
    let invalid = || {
        Failure::new(
            "host.lock_invalid",
            "the publication lock failed its identity check",
        )
    };
    let entry = crate::conditional::Entry::open(system, path).map_err(|_| invalid())?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(crate::fs::NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&entry.path)
        .map_err(|_| invalid())?;
    let meta = file.metadata().map_err(|_| invalid())?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o022 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(invalid());
    }
    let lock = acquire(system, file, path, WAIT)?;
    let live = std::fs::symlink_metadata(&entry.path).map_err(|_| invalid())?;
    if !crate::conditional::same_revision(&meta, &live) || live.nlink() != 1 {
        return Err(invalid());
    }
    Ok(lock)
}

fn acquire(system: &impl System, file: File, path: &str, wait: Duration) -> Result<FileLock, Failure> {
    let deadline = system.now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLock(file)),
            Err(std::fs::TryLockError::WouldBlock) if system.now() < deadline => {
                system.sleep(Duration::from_millis(200));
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
/// Closing our descriptor alone does not release the lock while a process forked by another thread
/// still shares it before exec, so the guard unlocks explicitly.
#[derive(Debug)]
pub(crate) struct FileLock(File);

impl FileLock {
    /// Takes the lock without waiting.
    pub(crate) fn try_new(file: File) -> Result<Self, std::fs::TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_the_lock_even_if_a_child_inherited_the_descriptor() {
        let dir = tempfile::tempdir().expect("scratch");
        let path = dir.path().join("writer.lock");
        let path = path.to_str().expect("utf-8 path");
        let system = crate::NodeSystem::new(dir.path());
        let held = exclusive(&system, path, Duration::ZERO).expect("free lock");
        // A process forked by another thread shares this open file description until it execs.
        let _inherited = held.0.try_clone().expect("duplicate descriptor");
        assert_eq!(exclusive(&system, path, Duration::ZERO).expect_err("held").code, "host.lock_busy");
        drop(held);
        assert!(exclusive(&system, path, Duration::ZERO).is_ok());
    }
}
