//! Locks shared by writers of the same files: exclusive `flock` guards that unlock explicitly on drop so a child forked
//! by another thread never keeps a lock held across the fork-to-exec window.
//!
//! - [`lock_exclusive`]: an exclusive `flock` on a caller-named path (role lock, websocket registry lock).

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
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
}
