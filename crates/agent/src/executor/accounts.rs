//! The node's users and groups, read with the reentrant `getpwnam_r` family.
//!
//! The agent reads accounts from several threads at once (the observer's drift check next to the actions it runs).
//! `getpwnam`, `getgrnam`, `getpwuid` and `getgrgid` answer from one buffer per process, so a lookup on one thread
//! can overwrite the record another thread is still reading: `root` then reads as another user's uid. Each lookup
//! here fills a record and a buffer of its own.

use std::ffi::{CStr, CString};
use std::io;

/// A user's ids and home folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct User {
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

/// The user named `name`, or `None` when the node has none.
pub(crate) fn user(name: &str) -> io::Result<Option<User>> {
    let Ok(name) = CString::new(name) else {
        return Ok(None);
    };
    lookup(
        // SAFETY: every pointer is valid for the call, and `size` is the length of `buffer`.
        |record, buffer, size, found| unsafe {
            libc::getpwnam_r(name.as_ptr(), record, buffer, size, found)
        },
        |pw: &libc::passwd| User {
            uid: pw.pw_uid,
            gid: pw.pw_gid,
            // SAFETY: a found record's strings point into the live lookup buffer.
            home: unsafe { text(pw.pw_dir) },
        },
    )
}

/// The uid of user `name`, or why there is none.
pub(crate) fn uid(name: &str) -> Result<u32, String> {
    match user(name) {
        Ok(Some(user)) => Ok(user.uid),
        Ok(None) => Err(format!("no user {name}")),
        Err(e) => Err(format!("read user {name}: {e}")),
    }
}

/// The gid of group `name`, or why there is none.
pub(crate) fn gid(name: &str) -> Result<u32, String> {
    match group_id(name) {
        Ok(Some(gid)) => Ok(gid),
        Ok(None) => Err(format!("no group {name}")),
        Err(e) => Err(format!("read group {name}: {e}")),
    }
}

/// The name of the user with `uid`, or `None` when the node has none.
#[cfg(test)]
pub(crate) fn user_name(uid: u32) -> io::Result<Option<String>> {
    lookup(
        // SAFETY: as in `user`.
        |record, buffer, size, found| unsafe { libc::getpwuid_r(uid, record, buffer, size, found) },
        // SAFETY: as in `user`.
        |pw: &libc::passwd| unsafe { text(pw.pw_name) },
    )
}

/// The id of the group named `name`, or `None` when the node has none.
pub(crate) fn group_id(name: &str) -> io::Result<Option<u32>> {
    let Ok(name) = CString::new(name) else {
        return Ok(None);
    };
    lookup(
        // SAFETY: as in `user`.
        |record, buffer, size, found| unsafe {
            libc::getgrnam_r(name.as_ptr(), record, buffer, size, found)
        },
        |gr: &libc::group| gr.gr_gid,
    )
}

/// The name of the group with `gid`, or `None` when the node has none. The tests read their own group by it.
#[cfg(test)]
pub(crate) fn group_name(gid: u32) -> io::Result<Option<String>> {
    lookup(
        // SAFETY: as in `user`.
        |record, buffer, size, found| unsafe { libc::getgrgid_r(gid, record, buffer, size, found) },
        // SAFETY: as in `user`.
        |gr: &libc::group| unsafe { text(gr.gr_name) },
    )
}

/// The largest buffer a lookup grows to before it gives up.
const MAX_BUFFER: usize = 1 << 20;

/// Runs one `*_r` lookup with its own record and buffer, doubling the buffer while the call answers `ERANGE`, and
/// reads the found record while the buffer its strings point into is alive.
fn lookup<T, R>(
    call: impl Fn(*mut T, *mut libc::c_char, libc::size_t, *mut *mut T) -> libc::c_int,
    read: impl FnOnce(&T) -> R,
) -> io::Result<Option<R>> {
    // SAFETY: `passwd` and `group` are plain C records; all zeroes is a valid value, which the call overwrites.
    let mut record: T = unsafe { std::mem::zeroed() };
    let mut size = 1024;
    loop {
        let mut buffer = vec![0 as libc::c_char; size];
        let mut found: *mut T = std::ptr::null_mut();
        match call(&mut record, buffer.as_mut_ptr(), size, &mut found) {
            0 if found.is_null() => return Ok(None),
            0 => return Ok(Some(read(&record))),
            libc::ERANGE if size < MAX_BUFFER => size *= 2,
            code => return Err(io::Error::from_raw_os_error(code)),
        }
    }
}

/// A C string of a found record as text.
///
/// # Safety
///
/// `text` points to a NUL-terminated string that outlives the call.
unsafe fn text(text: *const libc::c_char) -> String {
    // SAFETY: the caller's contract.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The account the tests run as.
    fn me() -> (u32, u32, String, String) {
        // SAFETY: getuid and getgid cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let user = user_name(uid).unwrap().expect("my user");
        let group = group_name(gid).unwrap().expect("my group");
        (uid, gid, user, group)
    }

    #[test]
    fn lookups_answer_each_account_and_none_for_a_missing_one() {
        let (uid, gid, name, group) = me();
        let found = user(&name).unwrap().expect("my user");
        assert_eq!((found.uid, found.gid), (uid, gid));
        assert_eq!(group_id(&group).unwrap(), Some(gid));
        assert_eq!(user("root").unwrap().map(|u| u.uid), Some(0));
        assert_eq!(user("root").unwrap().map(|u| u.home), Some("/root".into()));
        assert_eq!(group_name(0).unwrap(), Some("root".into()));
        assert_eq!(user("orbit-no-such-user").unwrap(), None);
        assert_eq!(group_id("orbit-no-such-group").unwrap(), None);
        assert_eq!(user("a\0b").unwrap(), None);
    }

    #[test]
    fn lookups_on_other_threads_never_change_an_answer() {
        // With `getpwnam` this read `root` as the test user's uid within a few thousand rounds.
        let (uid, gid, name, group) = me();
        let stop = Arc::new(AtomicBool::new(false));
        let others: Vec<_> = (0..4)
            .map(|_| {
                let (stop, name, group) = (Arc::clone(&stop), name.clone(), group.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        assert_eq!(user(&name).unwrap().map(|u| u.uid), Some(uid));
                        assert_eq!(group_id(&group).unwrap(), Some(gid));
                        assert_eq!(user_name(uid).unwrap().as_deref(), Some(name.as_str()));
                    }
                })
            })
            .collect();
        for _ in 0..50_000 {
            assert_eq!(user("root").unwrap().map(|u| u.uid), Some(0));
            assert_eq!(group_id("root").unwrap(), Some(0));
            assert_eq!(group_name(0).unwrap().as_deref(), Some("root"));
        }
        stop.store(true, Ordering::Relaxed);
        for other in others {
            other.join().expect("the other lookups");
        }
    }
}
