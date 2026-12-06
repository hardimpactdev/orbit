//! `account.read`: the canonical name, uid, primary group and home of one account, read only through the host's NSS. On a
//! Node it asks NSS in-process (`getpwnam_r`, `getpwuid_r`, `getgrnam_r`, `getgrgid_r`), so every source `nsswitch.conf`
//! names answers in its order (files, systemd, sss, ldap), and no `getent` process runs. It never answers a password or
//! shadow data. Only the enumeration of every account ([`primaries`]) still runs `getent`: `getpwent` walks one process-wide
//! cursor that concurrent orders would share.
//!
//! NSS answers no entry both for a user it does not hold and for a source that fails without saying so, such as an
//! `/etc/passwd` it cannot read. So absent means "not resolvable now", and a flow must refuse on it, never remove or
//! replace anything.
//!
//! With `at`, it reads the account files of one Incus instance on the Node instead, `/etc/passwd` and `/etc/group` through
//! `incus file pull`, and runs nothing inside it ([`crate::at`]). Only these files are its source there.

use serde::{Deserialize, Serialize};

use crate::at::At;
use crate::{invalid, parse, strings, Failure, System, NAME};

const GETENT: &str = "/usr/bin/getent";
/// `getent`'s exit code when NSS answers no entry for the key: the only answer that makes an account absent.
const MISSING: i32 = 2;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    user: String,
    at: Option<At>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInput {
    group: String,
}

/// What the account database holds for one user name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Account {
    /// NSS has no such user.
    Absent,
    /// NSS resolves a standalone group.
    Group {
        /// The canonical name answered by NSS.
        group: String,
        /// The numeric id answered by NSS.
        gid: u32,
    },
    /// The user exists.
    Present {
        /// The name NSS answers, which may differ from the name asked for, such as a case-folded directory name.
        user: String,
        /// The user id.
        uid: u32,
        /// The primary group id.
        gid: u32,
        /// The primary group's name.
        group: String,
        /// The home folder, as NSS answers it, byte for byte.
        home: String,
    },
}

/// Reads one account by name: `getent -- passwd <user>`, then `getent -- group <gid>`. With `at`, the line of that name in
/// the instance's `/etc/passwd`, then the line of its gid in its `/etc/group`. For a standalone host group, reads
/// `getent -- group <group>`. Changes nothing.
///
/// # Errors
///
/// `host.input_invalid` for an input other than `{"user": "<name>"}` with an optional `at` or `{"group": "<name>"}`.
/// `account.read_failed` for a lookup that fails, times out or answers a line it cannot parse or that is not UTF-8,
/// and for a primary group NSS cannot resolve. A missing user or standalone group answers absent.
pub fn account_read(system: &impl System, input: &serde_json::Value) -> Result<Account, Failure> {
    if input.get("group").is_some() {
        let GroupInput { group } = parse(input)?;
        if !NAME.is_match(&group) {
            return Err(invalid("group"));
        }
        return group_entry(system, &group)
            .map(|entry| match entry {
                Some((group, gid)) => Account::Group { group, gid },
                None => Account::Absent,
            })
            .map_err(|detail| Failure::new("account.read_failed", format!("{group}: {detail}")));
    }
    if !crate::at::objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("input"));
    }
    let input: Input = parse(input)?;
    if !NAME.is_match(&input.user) || input.at.as_ref().is_some_and(|at| !at.valid()) {
        return Err(invalid("user"));
    }
    let failed = |detail: String| Failure::new("account.read_failed", format!("{}: {detail}", input.user));
    let entry = match &input.at {
        Some(at) => user_in(system, at, &input.user),
        None => user(system, &input.user),
    };
    Ok(match entry.map_err(failed)? {
        None => Account::Absent,
        Some(entry) => Account::Present { user: entry.user, uid: entry.uid, gid: entry.gid, group: entry.group, home: entry.home },
    })
}

/// One account as NSS resolves it: what `account.read` answers, and the login shell `account.ensure` also converges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) user: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) group: String,
    pub(crate) home: String,
    pub(crate) shell: String,
}

/// `account.read`'s lookup: `getent -- passwd <user>`, then `getent -- group <gid>`; `None` only when the first exits 2.
pub(crate) fn user(system: &impl System, user: &str) -> Result<Option<Entry>, String> {
    let Some(Passwd { user: name, uid, gid, home, shell }) = passwd_entry(system, user)? else {
        return Ok(None);
    };
    let line = getent(system, "group", &gid.to_string())?.ok_or_else(|| format!("no group {gid}"))?;
    let (group, _) = group(&line).filter(|(_, id)| *id == gid).ok_or_else(|| "an unreadable group entry".to_owned())?;
    Ok(Some(Entry { user: name, uid, gid, group, home, shell }))
}

/// The passwd entry for `user` in the instance's `/etc/passwd`; `None` when it holds no line of that name. A missing file,
/// one that is not UTF-8, or a matching line that cannot be parsed fails.
pub(crate) fn passwd_in(system: &impl System, at: &At, user: &str) -> Result<Option<Passwd>, String> {
    let bytes = at.pull(system, "/etc/passwd")?.ok_or_else(|| "/etc/passwd is missing".to_owned())?;
    let users = String::from_utf8(bytes).map_err(|_| "/etc/passwd holds bytes that are not UTF-8".to_owned())?;
    let Some(line) = users.lines().find(|line| line.split(':').next() == Some(user)) else {
        return Ok(None);
    };
    let (name, uid, gid, home, shell) = passwd(line).ok_or_else(|| "an unreadable passwd entry".to_owned())?;
    Ok(Some(Passwd { user: name, uid, gid, home, shell }))
}

/// The account `user` in the instance's own files; `None` when its `/etc/passwd` holds no line of that name. A missing file,
/// one that is not UTF-8, a line of the name or of its gid that cannot be parsed, or no group line of its gid fails.
pub(crate) fn user_in(system: &impl System, at: &At, user: &str) -> Result<Option<Entry>, String> {
    let Some(Passwd { user: name, uid, gid, home, shell }) = passwd_in(system, at, user)? else {
        return Ok(None);
    };
    let bytes = at.pull(system, "/etc/group")?.ok_or_else(|| "/etc/group is missing".to_owned())?;
    let groups = String::from_utf8(bytes).map_err(|_| "/etc/group holds bytes that are not UTF-8".to_owned())?;
    let line = groups.lines().find(|line| line.split(':').nth(2).and_then(|id| id.parse::<u32>().ok()) == Some(gid)).ok_or_else(|| format!("no group {gid}"))?;
    let (group, _) = group(line).ok_or_else(|| "an unreadable group entry".to_owned())?;
    Ok(Some(Entry { user: name, uid, gid, group, home, shell }))
}

/// One passwd entry as NSS resolves it, before its primary group is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passwd {
    pub(crate) user: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: String,
    pub(crate) shell: String,
}

/// `getent -- passwd <key>` alone; `None` when it exits 2.
pub(crate) fn passwd_entry(system: &impl System, key: &str) -> Result<Option<Passwd>, String> {
    let Some(line) = getent(system, "passwd", key)? else {
        return Ok(None);
    };
    let (user, uid, gid, home, shell) = passwd(&line).ok_or_else(|| "an unreadable passwd entry".to_owned())?;
    Ok(Some(Passwd { user, uid, gid, home, shell }))
}

/// The names of every account NSS enumerates whose primary group is `gid`: `getent -- passwd` with no key. A source that
/// does not enumerate, such as sss by default, lists none of its accounts.
pub(crate) fn primaries(system: &impl System, gid: u32) -> Result<Vec<String>, String> {
    let (code, out) = system.status(10, &strings(&[GETENT, "--", "passwd"]))?;
    if code != Some(0) {
        return Err(format!("getent passwd enumeration exited {code:?}"));
    }
    let out = String::from_utf8(out).map_err(|_| "getent passwd answered bytes that are not UTF-8".to_owned())?;
    Ok(out.lines().map(|line| line.split(':').collect::<Vec<_>>()).filter(|fields| fields.len() == 7 && fields[3].parse() == Ok(gid)).map(|fields| fields[0].to_owned()).collect())
}

/// The canonical name and gid of one group by name or gid, `getent -- group <key>`; `None` when it exits 2.
pub(crate) fn group_entry(system: &impl System, key: &str) -> Result<Option<(String, u32)>, String> {
    getent(system, "group", key)?.map(|line| group(&line).ok_or_else(|| "an unreadable group entry".to_owned())).transpose()
}

/// The canonical name of the account that holds `uid`, `getent -- passwd <uid>`; `None` when it exits 2.
pub(crate) fn uid_owner(system: &impl System, uid: u32) -> Result<Option<String>, String> {
    getent(system, "passwd", &uid.to_string())?.map(|line| passwd(&line).map(|entry| entry.0).ok_or_else(|| "an unreadable passwd entry".to_owned())).transpose()
}

/// The argv that looks up one key: `--` comes first, so `getent` reads `database` and `key` as operands also under
/// `POSIXLY_CORRECT`, which ends option parsing at the first operand.
pub(crate) fn getent_argv(database: &str, key: &str) -> Vec<String> {
    strings(&[GETENT, "--", database, key])
}

/// The one line NSS answers for `key` in `database`, or `None` for no entry ([`System::nss`]).
fn getent<S: System + ?Sized>(system: &S, database: &str, key: &str) -> Result<Option<String>, String> {
    system.nss(database, key)
}

/// The one line `getent -- <database> <key>` answers, or `None` when it exits 2. Output that is not UTF-8 fails rather than
/// change a byte.
pub(crate) fn getent_command<S: System + ?Sized>(system: &S, database: &str, key: &str) -> Result<Option<String>, String> {
    let (code, out) = system.status(10, &getent_argv(database, key))?;
    match code {
        Some(0) => String::from_utf8(out).map(Some).map_err(|_| format!("getent {database} answered bytes that are not UTF-8")),
        Some(MISSING) => Ok(None),
        Some(code) => Err(format!("getent {database} exited {code}")),
        None => Err(format!("getent {database} was killed")),
    }
}

/// The canonical name, uid, gid, home and shell of a passwd line: `name:password:uid:gid:gecos:home:shell`. The name is the
/// one NSS answers; a source may resolve the asked name to another, canonical one.
pub(crate) fn passwd(out: &str) -> Option<(String, u32, u32, String, String)> {
    let fields = only_line(out)?.split(':').collect::<Vec<_>>();
    let [name, _, uid, gid, _, home, shell] = fields.as_slice() else { return None };
    (!name.is_empty()).then_some(())?;
    Some(((*name).to_owned(), uid.parse().ok()?, gid.parse().ok()?, (*home).to_owned(), (*shell).to_owned()))
}

/// The name and gid of a group line: `name:password:gid:members`.
fn group(out: &str) -> Option<(String, u32)> {
    let fields = only_line(out)?.split(':').collect::<Vec<_>>();
    let [name, _, id, _] = fields.as_slice() else { return None };
    (!name.is_empty()).then_some(())?;
    Some(((*name).to_owned(), id.parse().ok()?))
}

/// The output's single line, without its line break.
fn only_line(out: &str) -> Option<&str> {
    let line = out.strip_suffix('\n').unwrap_or(out);
    (!line.is_empty() && !line.contains('\n')).then_some(line)
}

/// The line `getent -- <database> <key>` would print, asked of NSS in-process: `name:x:uid:gid:gecos:home:shell` for
/// `passwd`, `name:x:gid:members` for `group`, each with its line break. A key of digits only is a numeric id, as for
/// `getent`. `None` for no entry; a lookup error or a field that is not UTF-8 fails.
pub(crate) fn nss_line(database: &str, key: &str) -> Result<Option<String>, String> {
    use std::ffi::{CStr, CString};

    let numeric = !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_digit());
    let id: Option<u32> = if numeric { Some(key.parse().map_err(|_| format!("{database} id {key} is out of range"))?) } else { None };
    let name = CString::new(key).map_err(|_| format!("{database} key holds a NUL byte"))?;
    let text = |field: *const libc::c_char| -> Result<String, String> {
        if field.is_null() {
            return Ok(String::new());
        }
        // SAFETY: NSS fills the field with a NUL-terminated string inside the buffer this call owns.
        unsafe { CStr::from_ptr(field) }.to_str().map(str::to_owned).map_err(|_| format!("{database} answered bytes that are not UTF-8"))
    };
    let mut buffer = vec![0_u8; 4096];
    loop {
        let code = match database {
            "passwd" => {
                // SAFETY: an all-zero passwd is valid storage for the call to fill.
                let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
                let mut found: *mut libc::passwd = std::ptr::null_mut();
                // SAFETY: every pointer names storage this frame owns for the call's length, and `buffer.len()` is its size.
                let code = unsafe {
                    match id {
                        Some(uid) => libc::getpwuid_r(uid, &raw mut entry, buffer.as_mut_ptr().cast(), buffer.len(), &raw mut found),
                        None => libc::getpwnam_r(name.as_ptr(), &raw mut entry, buffer.as_mut_ptr().cast(), buffer.len(), &raw mut found),
                    }
                };
                if code == 0 {
                    if found.is_null() {
                        return Ok(None);
                    }
                    return Ok(Some(format!("{}:x:{}:{}:{}:{}:{}\n", text(entry.pw_name)?, entry.pw_uid, entry.pw_gid,
                        text(entry.pw_gecos)?, text(entry.pw_dir)?, text(entry.pw_shell)?)));
                }
                code
            }
            "group" => {
                // SAFETY: an all-zero group is valid storage for the call to fill.
                let mut entry: libc::group = unsafe { std::mem::zeroed() };
                let mut found: *mut libc::group = std::ptr::null_mut();
                // SAFETY: as above.
                let code = unsafe {
                    match id {
                        Some(gid) => libc::getgrgid_r(gid, &raw mut entry, buffer.as_mut_ptr().cast(), buffer.len(), &raw mut found),
                        None => libc::getgrnam_r(name.as_ptr(), &raw mut entry, buffer.as_mut_ptr().cast(), buffer.len(), &raw mut found),
                    }
                };
                if code == 0 {
                    if found.is_null() {
                        return Ok(None);
                    }
                    let mut members = Vec::new();
                    let mut cursor = entry.gr_mem;
                    // SAFETY: `gr_mem` is a NULL-terminated array of NUL-terminated strings inside the buffer.
                    while !cursor.is_null() && !unsafe { *cursor }.is_null() {
                        members.push(text(unsafe { *cursor })?);
                        cursor = unsafe { cursor.add(1) };
                    }
                    return Ok(Some(format!("{}:x:{}:{}\n", text(entry.gr_name)?, entry.gr_gid, members.join(","))));
                }
                code
            }
            other => return Err(format!("no NSS database {other}")),
        };
        // ERANGE: the entry does not fit; try again with a larger buffer, up to 1 MiB.
        if code == libc::ERANGE && buffer.len() < (1 << 20) {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        // No entry for a name may also come back as one of these, as glibc documents.
        if matches!(code, libc::ENOENT | libc::ESRCH | libc::EBADF | libc::EPERM) {
            return Ok(None);
        }
        return Err(format!("{database} lookup failed: {}", std::io::Error::from_raw_os_error(code)));
    }
}

#[cfg(test)]
mod nss_tests {
    use super::{group, nss_line, passwd};

    #[test]
    fn answers_lines_as_getent_prints_them_and_none_for_no_entry() {
        let by_name = nss_line("passwd", "root").expect("root").expect("root present");
        let by_id = nss_line("passwd", "0").expect("uid 0").expect("uid 0 present");
        assert_eq!(by_name, by_id);
        let (name, uid, gid, _, _) = passwd(&by_name).expect("a passwd line");
        assert_eq!((name.as_str(), uid, gid), ("root", 0, 0));
        let root_group = nss_line("group", "0").expect("gid 0").expect("gid 0 present");
        assert_eq!(group(&root_group).map(|(_, id)| id), Some(0));
        assert_eq!(nss_line("passwd", "orbit-no-such-user-4f1e"), Ok(None));
        assert_eq!(nss_line("group", "orbit-no-such-group-4f1e"), Ok(None));
        assert!(nss_line("shadow", "root").is_err());
    }
}
