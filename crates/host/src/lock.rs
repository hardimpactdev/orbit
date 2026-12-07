//! A lock that other writers of the same files share: an exclusive `flock` on a lock file the caller names, held until the
//! returned guard drops.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::Duration;

use crate::{Failure, System};

/// How long a writer waits by default for another one holding the lock.
pub const LOCK_WAIT: Duration = Duration::from_secs(60);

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
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(crate::fs::NOFOLLOW)
        .open(system.path(path))
        .map_err(|error| Failure::new("host.lock_invalid", error.to_string()))?;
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
/// Closing our descriptor alone does not release the lock while a process forked by another thread still shares it
/// before exec, so the guard unlocks explicitly.
#[derive(Debug)]
pub struct FileLock(File);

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
        let system = crate::NodeSystem::new();
        let held = lock_exclusive(&system, path, Duration::ZERO).expect("free lock");
        // A process forked by another thread shares this open file description until it execs.
        let _inherited = held.0.try_clone().expect("duplicate descriptor");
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
