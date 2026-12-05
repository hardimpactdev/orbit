//! The uid of a user and the gid of a group through the host's NSS (glibc `getpwnam_r` and `getgrnam_r`), in process: every
//! source `nsswitch.conf` names answers in its order, as `getent passwd` and `getent group` did, without a process. A key
//! made only of digits is a numeric id, as `getent` reads it.

use std::ffi::CString;

/// The largest buffer one lookup grows to: an entry beyond 1 MiB is refused, not followed.
const MAX_BUFFER: usize = 1 << 20;

/// The uid NSS answers for `name`, or `None` when it holds no such user (or the lookup failed).
pub(crate) fn user(name: &str) -> Option<u32> {
    if numeric(name) {
        let uid: libc::uid_t = name.parse().ok()?;
        return lookup(|entry: &mut libc::passwd, buffer, result| {
            // SAFETY: every pointer is valid for the call; glibc writes the entry's strings into `buffer`.
            unsafe { libc::getpwuid_r(uid, entry, buffer.as_mut_ptr(), buffer.len(), result) }
        })
        .map(|entry: libc::passwd| entry.pw_uid);
    }
    let key = CString::new(name).ok()?;
    lookup(|entry: &mut libc::passwd, buffer, result| {
        // SAFETY: as above, with a NUL-terminated key that outlives the call.
        unsafe {
            libc::getpwnam_r(
                key.as_ptr(),
                entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                result,
            )
        }
    })
    .map(|entry: libc::passwd| entry.pw_uid)
}

/// The gid NSS answers for `name`, or `None` when it holds no such group (or the lookup failed).
pub(crate) fn group(name: &str) -> Option<u32> {
    if numeric(name) {
        let gid: libc::gid_t = name.parse().ok()?;
        return lookup(|entry: &mut libc::group, buffer, result| {
            // SAFETY: every pointer is valid for the call; glibc writes the entry's strings into `buffer`.
            unsafe { libc::getgrgid_r(gid, entry, buffer.as_mut_ptr(), buffer.len(), result) }
        })
        .map(|entry: libc::group| entry.gr_gid);
    }
    let key = CString::new(name).ok()?;
    lookup(|entry: &mut libc::group, buffer, result| {
        // SAFETY: as above, with a NUL-terminated key that outlives the call.
        unsafe {
            libc::getgrnam_r(
                key.as_ptr(),
                entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                result,
            )
        }
    })
    .map(|entry: libc::group| entry.gr_gid)
}

/// One account as `runuser -u` takes it: its ids, home and shell, and every group NSS lists for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Login {
    pub(crate) name: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: String,
    pub(crate) shell: String,
    pub(crate) groups: Vec<u32>,
}

/// The account NSS answers for `name` by name only, with its supplementary groups (`getgrouplist`, as `initgroups`
/// would set them), or `None` when NSS holds no such user, a field is not UTF-8 or a lookup failed.
pub(crate) fn login(name: &str) -> Option<Login> {
    let key = CString::new(name).ok()?;
    let mut fields = None;
    lookup(|entry: &mut libc::passwd, buffer, result| {
        // SAFETY: every pointer is valid for the call; glibc writes the entry's strings into `buffer`.
        let code = unsafe {
            libc::getpwnam_r(
                key.as_ptr(),
                entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                result,
            )
        };
        if code == 0 && !result.is_null() {
            // SAFETY: on success the entry's strings point into `buffer`, which lives until this closure returns.
            let text = |pointer: *const libc::c_char| unsafe {
                (!pointer.is_null())
                    .then(|| {
                        std::ffi::CStr::from_ptr(pointer)
                            .to_str()
                            .ok()
                            .map(str::to_owned)
                    })
                    .flatten()
            };
            fields = Some((
                text(entry.pw_name),
                text(entry.pw_dir),
                text(entry.pw_shell),
            ));
        }
        code
    })
    .map(|entry: libc::passwd| (entry.pw_uid, entry.pw_gid))
    .and_then(|(uid, gid)| {
        let (Some(name), Some(home), Some(shell)) = fields? else {
            return None;
        };
        Some(Login {
            groups: groups(&key, gid)?,
            name,
            uid,
            gid,
            home,
            shell,
        })
    })
}

fn groups(key: &CString, gid: u32) -> Option<Vec<u32>> {
    let mut count: libc::c_int = 32;
    loop {
        let mut list = vec![libc::gid_t::default(); usize::try_from(count).ok()?];
        let mut found = count;
        // SAFETY: `list` holds `found` entries; glibc writes at most that many and reports the real count.
        let code =
            unsafe { libc::getgrouplist(key.as_ptr(), gid, list.as_mut_ptr(), &raw mut found) };
        if code >= 0 {
            list.truncate(usize::try_from(found).ok()?);
            return Some(list);
        }
        if found <= count || found > 65_536 {
            return None;
        }
        count = found;
    }
}

fn numeric(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit())
}

/// Runs one reentrant lookup, growing its buffer on `ERANGE`. Only the entry's id is read, never its strings, so the
/// buffer may go when this returns.
fn lookup<T>(
    mut call: impl FnMut(&mut T, &mut Vec<libc::c_char>, *mut *mut T) -> libc::c_int,
) -> Option<T> {
    let mut size = 1024;
    loop {
        let mut buffer = vec![libc::c_char::default(); size];
        // SAFETY: `passwd` and `group` are plain C structs for which all-zero is a valid value.
        let mut entry: T = unsafe { std::mem::zeroed() };
        let mut result: *mut T = std::ptr::null_mut();
        match call(&mut entry, &mut buffer, &raw mut result) {
            0 if !result.is_null() => return Some(entry),
            0 => return None,
            libc::ERANGE if size < MAX_BUFFER => size *= 2,
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_like_getent_by_name_and_by_numeric_id() {
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        let getent = |database: &str, key: &str| {
            let output = std::process::Command::new("/usr/bin/getent")
                .args([database, key])
                .output()
                .unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .split(':')
                .nth(2)
                .and_then(|id| id.parse::<u32>().ok())
        };
        for name in ["root", "nobody", "daemon"] {
            assert_eq!(user(name), getent("passwd", name), "user {name}");
        }
        for name in ["root", "nogroup", "daemon"] {
            assert_eq!(group(name), getent("group", name), "group {name}");
        }
        assert_eq!(user(&uid.to_string()), Some(uid));
        assert_eq!(group(&gid.to_string()), Some(gid));
        for missing in ["orbit-no-such-account", "4294967295"] {
            assert_eq!(user(missing), getent("passwd", missing), "user {missing:?}");
        }
        assert_eq!(user(""), None);
        assert_eq!(user("with\0nul"), None);
        assert_eq!(group("orbit-no-such-group"), None);
    }

    #[test]
    fn login_matches_the_account_database() {
        let root = login("root").unwrap();
        assert_eq!(
            (root.uid, root.gid, root.home.as_str(), root.name.as_str()),
            (0, 0, "/root", "root")
        );
        assert!(root.groups.contains(&0));
        let me = std::env::var("USER").ok().and_then(|name| login(&name));
        if let Some(me) = me {
            assert_eq!(me.uid, rustix::process::getuid().as_raw());
            let id = std::process::Command::new("/usr/bin/id")
                .args(["-G", &me.name])
                .output()
                .unwrap();
            let mut expected: Vec<u32> = String::from_utf8(id.stdout)
                .unwrap()
                .split_whitespace()
                .map(|g| g.parse().unwrap())
                .collect();
            let mut groups = me.groups;
            expected.sort_unstable();
            groups.sort_unstable();
            groups.dedup();
            assert_eq!(groups, expected);
        }
        assert_eq!(login("orbit-no-such-account"), None);
        assert_eq!(login("0"), None);
    }
}
