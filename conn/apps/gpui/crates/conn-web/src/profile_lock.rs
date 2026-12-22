//! One Conn per browser profile. Chromium refuses a profile another process holds, and a second
//! Conn on the same profile fails `cef_initialize` (for example with exit code 24) for the rest of
//! its life. A file lock in the profile directory finds the other process first, so the start
//! fails with its process id and can try again once that process quits.

//!
//! Commander, which never holds a profile itself, uses [`held_by`] to check, read-only, that a
//! CEF host it is about to reattach to is the process that holds the profile it expects.

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
use std::fs::OpenOptions;
use std::fs::{File, TryLockError};
use std::io::Read;
#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

/// The lock file inside the profile directory.
pub(crate) const LOCK_FILE: &str = "conn-app.lock";

/// The most bytes [`held_by`] reads from a lock file: a process id is far shorter.
const MAX_HOLDER_BYTES: u64 = 32;

#[cfg(target_os = "macos")]
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProfileError {
    #[error("nobody holds {}", .0.display())]
    Unheld(std::path::PathBuf),
    #[error("{0}")]
    Invalid(String),
}

#[cfg(target_os = "macos")]
impl From<String> for ProfileError {
    fn from(reason: String) -> Self {
        Self::Invalid(reason)
    }
}

/// Whether process `pid` holds the profile lock of `profile_dir`, checked without creating,
/// changing or blocking on anything: one `O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC` open of
/// `conn-app.lock` that must be a regular file (never a symlink or a FIFO) owned by this user;
/// `flock(LOCK_EX | LOCK_NB)` on that descriptor must find it held (`EWOULDBLOCK`); and at most
/// 32 bytes read from the same descriptor must be exactly `pid` in decimal.
///
/// # Errors
///
/// Why the check failed, for diagnosis; every failure means "not held by `pid`".
#[cfg(target_os = "macos")]
pub(crate) fn held_by(profile_dir: &Path, pid: u32) -> Result<(), ProfileError> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path = profile_dir.join(LOCK_FILE);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("cannot inspect {}: {err}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(ProfileError::Invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let euid = crate::ipc::own_euid();
    if meta.uid() != euid {
        return Err(ProfileError::Invalid(format!(
            "{} is owned by uid {}, not {euid}",
            path.display(),
            meta.uid()
        )));
    }
    if !is_locked_elsewhere(&file)
        .map_err(|err| format!("cannot probe {}: {err}", path.display()))?
    {
        return Err(ProfileError::Unheld(path));
    }
    let mut holder = Vec::new();
    (&mut file)
        .take(MAX_HOLDER_BYTES + 1)
        .read_to_end(&mut holder)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let holder = parse_pid(&holder)
        .ok_or_else(|| format!("{} holds no valid process id", path.display()))?;
    if holder != pid {
        return Err(ProfileError::Invalid(format!(
            "{} is held by process {holder}, not {pid}",
            path.display()
        )));
    }
    Ok(())
}

/// Whether another open file description holds a lock on `file`: `flock(LOCK_EX | LOCK_NB)`
/// fails with `EWOULDBLOCK`. A lock taken here is released at once.
fn is_locked_elsewhere(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// A process id written as canonical decimal (no sign, no leading zero, no whitespace), within
/// [`MAX_HOLDER_BYTES`].
fn parse_pid(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty()
        || bytes.len() as u64 > MAX_HOLDER_BYTES
        || !bytes.iter().all(u8::is_ascii_digit)
        || (bytes.len() > 1 && bytes[0] == b'0')
    {
        return None;
    }
    std::str::from_utf8(bytes)
        .ok()?
        .parse()
        .ok()
        .filter(|pid| *pid > 0)
}

/// Takes the profile's lock for this process and writes its process id into the lock file. The
/// lock lasts while the returned file stays open; the system releases it when the process ends.
///
/// # Errors
///
/// A message that names the other process when it holds the lock, or the I/O error.
#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
pub(crate) fn acquire(profile_dir: &Path) -> Result<File, String> {
    let path = profile_dir.join(LOCK_FILE);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| format!("could not open {}: {err}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let mut holder = String::new();
            let _ = file.read_to_string(&mut holder);
            let holder = holder.trim();
            let who = if holder.is_empty() {
                "Another Conn".to_owned()
            } else {
                format!("Another Conn (process {holder})")
            };
            return Err(format!(
                "{who} is using the browser profile at {}. Quit it, then open the tab again.",
                profile_dir.display()
            ));
        }
        Err(TryLockError::Error(err)) => {
            return Err(format!("could not lock {}: {err}", path.display()));
        }
    }
    let written = file
        .set_len(0)
        .and_then(|()| file.seek(SeekFrom::Start(0)))
        .and_then(|_| write!(file, "{}", std::process::id()))
        .and_then(|()| file.flush());
    if let Err(err) = written {
        return Err(format!("could not write {}: {err}", path.display()));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::spawn::drop_lock;
    #[cfg(not(target_os = "macos"))]
    use std::mem::drop as drop_lock;

    #[test]
    fn a_second_holder_is_refused_with_the_first_ones_process_id_until_it_lets_go() {
        let dir = std::env::temp_dir().join(format!(
            "conn-web-profile-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let first = acquire(&dir).unwrap();
        let refused = acquire(&dir).unwrap_err();
        assert!(
            refused.contains(&format!("process {}", std::process::id())),
            "{refused}"
        );
        drop_lock(first);
        assert!(acquire(&dir).is_ok(), "the lock frees with its holder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn held_by_proves_the_holder_without_creating_or_blocking() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("profile");
        let me = std::process::id();
        // Nothing there: refused, and nothing created.
        assert!(held_by(&dir, me).is_err());
        assert!(!dir.exists());
        std::fs::create_dir(&dir).expect("dir");
        assert!(held_by(&dir, me).is_err());
        assert!(!dir.join(LOCK_FILE).exists(), "no `O_CREAT`");
        // Held, with this pid: proven.
        let held = acquire(&dir).expect("acquire");
        held_by(&dir, me).expect("held by this process");
        // Another pid is not the holder.
        let why = held_by(&dir, me + 1).expect_err("wrong pid");
        assert!(why.to_string().contains("not"), "{why}");
        drop_lock(held);
        // The same file, not held: refused.
        let why = held_by(&dir, me).expect_err("free");
        assert!(matches!(why, ProfileError::Unheld(_)), "{why}");
        // Malformed contents, even held.
        for bad in [
            &b""[..],
            b"abc",
            b"-1",
            b"0",
            b" 12",
            b"012",
            b"12\n",
            &[b'9'; 40],
        ] {
            std::fs::write(dir.join(LOCK_FILE), bad).expect("write");
            let file = std::fs::File::open(dir.join(LOCK_FILE)).expect("open");
            file.try_lock().expect("hold");
            assert!(held_by(&dir, me).is_err(), "{bad:?} is refused");
            drop_lock(file);
        }
        // A symlink to a held lock file is never followed.
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).expect("dir");
        let target = acquire(&real).expect("acquire elsewhere");
        std::fs::remove_file(dir.join(LOCK_FILE)).expect("rm");
        std::os::unix::fs::symlink(real.join(LOCK_FILE), dir.join(LOCK_FILE)).expect("ln");
        assert!(held_by(&real, me).is_ok());
        let why = held_by(&dir, me).expect_err("symlink");
        assert!(why.to_string().contains("cannot open"), "{why}");
        drop(target);
        // A FIFO is refused without blocking on its open.
        std::fs::remove_file(dir.join(LOCK_FILE)).expect("rm");
        let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(
            dir.join(LOCK_FILE).as_os_str(),
        ))
        .expect("path");
        // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "mkfifo");
        let started = std::time::Instant::now();
        let why = held_by(&dir, me).expect_err("fifo");
        assert!(why.to_string().contains("regular"), "{why}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "never blocked"
        );
        // A file of another mode but this user's is fine; one this user does not own is not
        // testable without root, so the owner check is covered by reading `uid` here.
        std::fs::remove_file(dir.join(LOCK_FILE)).expect("rm");
        let held = acquire(&dir).expect("acquire");
        std::fs::set_permissions(dir.join(LOCK_FILE), std::fs::Permissions::from_mode(0o644))
            .expect("chmod");
        held_by(&dir, me).expect("held");
        drop(held);
    }
}
