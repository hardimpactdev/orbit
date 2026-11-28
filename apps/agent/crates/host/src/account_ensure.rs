//! `account.ensure`: one user account and its primary group, present with the uid, gid, home and shell the Gateway sends,
//! or absent. It reads through `account.read`'s NSS lookup, changes only what differs with a fixed `groupadd`, `groupmod`,
//! `useradd`, `usermod`, `userdel` or `groupdel` argv in a clean environment, and reads the account back the same way.
//!
//! It changes only plain local accounts, the lines of `/etc/passwd` and `/etc/group`: an account another NSS source holds,
//! such as LDAP or sss, refuses. It creates or deletes a home folder only when the input asks, and changes a uid or gid only
//! when the input allows it, because that change re-owns files.

use serde::Deserialize;

use crate::account::{group_entry, uid_owner, user, Entry};
use crate::{absolute, invalid, parse, strings, Failure, System, NAME};

/// Each change command's time limit, in seconds.
const SECONDS: u32 = 30;

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Input {
    Present(Present),
    Absent(Absent),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Present {
    user: String,
    uid: u32,
    group: String,
    gid: u32,
    home: String,
    shell: String,
    /// Whether `useradd` makes the home folder of a new account. An existing account's home folder is never made or moved.
    #[serde(default)]
    create_home: bool,
    /// Whether an existing account's uid, or its group's gid, may change.
    #[serde(default)]
    allow_id_change: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Absent {
    user: String,
    group: String,
    /// Whether `userdel` deletes the home folder with the account.
    #[serde(default)]
    remove_home: bool,
}

/// What the group needs before the account converges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupChange {
    None,
    Add,
    Gid,
}

/// Converges one account and its primary group, reads them back, and answers how many changes it made.
///
/// # Errors
///
/// `host.input_invalid` for an input outside its shape, `account.not_local` for an account or group to change that is not a
/// line of `/etc/passwd` or `/etc/group`, `account.id_change_refused` for a uid or gid change the input does not allow,
/// `account.id_taken` for a uid or gid another account or group holds, `account.group_conflict` for an account to remove whose
/// primary group is another one, `account.in_use` for an account to remove that runs processes, `account.group_in_use` for a
/// group to remove that another user uses, and `account.ensure_failed` for a lookup, a change or a read-back that fails.
pub fn account_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    match parse(input)? {
        Input::Present(input) => {
            if !NAME.is_match(&input.user) || !NAME.is_match(&input.group) || !field(&input.home) || !field(&input.shell) || input.uid == u32::MAX || input.gid == u32::MAX {
                return Err(invalid("account"));
            }
            present(system, &input)
        }
        Input::Absent(input) => {
            if !NAME.is_match(&input.user) || !NAME.is_match(&input.group) {
                return Err(invalid("account"));
            }
            absent(system, &input)
        }
    }
}

fn present(system: &impl System, input: &Present) -> Result<u32, Failure> {
    let want = Entry { user: input.user.clone(), uid: input.uid, gid: input.gid, group: input.group.clone(), home: input.home.clone(), shell: input.shell.clone() };
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", want.user));
    let group = plan(system, input, &want)?;
    let mut changes = 0;
    let gid = want.gid.to_string();
    match group {
        GroupChange::Add => change(system, &["/usr/sbin/groupadd", "--gid", &gid, "--", &want.group]).map_err(failed)?,
        GroupChange::Gid => change(system, &["/usr/sbin/groupmod", "--gid", &gid, "--", &want.group]).map_err(failed)?,
        GroupChange::None => {}
    }
    changes += u32::from(group != GroupChange::None);
    let uid = want.uid.to_string();
    if let Some(entry) = user(system, &want.user).map_err(failed)? {
        // `usermod --home` without `--move-home` changes only the field: the home folder is never made or moved.
        let mut argv = vec!["/usr/sbin/usermod"];
        for (differs, flag, value) in [
            (entry.uid != want.uid, "--uid", uid.as_str()),
            (entry.gid != want.gid, "--gid", gid.as_str()),
            (entry.home != want.home, "--home", want.home.as_str()),
            (entry.shell != want.shell, "--shell", want.shell.as_str()),
        ] {
            if differs {
                argv.extend([flag, value]);
                changes += 1;
            }
        }
        if argv.len() > 1 {
            argv.extend(["--", &want.user]);
            change(system, &argv).map_err(failed)?;
        }
    } else {
        let home = if input.create_home { "--create-home" } else { "--no-create-home" };
        change(system, &["/usr/sbin/useradd", "--uid", &uid, "--gid", &gid, "--no-user-group", "--home-dir", &want.home, "--shell", &want.shell, home, "--", &want.user])
            .map_err(failed)?;
        changes += 1;
    }
    if user(system, &want.user).map_err(failed)?.as_ref() != Some(&want) || group_entry(system, &want.group).map_err(failed)? != Some((want.group.clone(), want.gid)) {
        return Err(failed("read-back".to_owned()));
    }
    Ok(changes)
}

/// Reads the group and the account and refuses before any change: what the group needs.
fn plan(system: &impl System, input: &Present, want: &Entry) -> Result<GroupChange, Failure> {
    let refuse = |code: &'static str, detail: &str| Failure::new(code, format!("{}: {detail}", want.user));
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", want.user));
    let held = group_entry(system, &want.group).map_err(failed)?;
    let group = match &held {
        None => GroupChange::Add,
        Some((name, _)) if *name != want.group => return Err(refuse("account.not_local", "the group resolves to another name")),
        Some((_, gid)) if *gid != want.gid => GroupChange::Gid,
        Some(_) => GroupChange::None,
    };
    if group == GroupChange::Gid && !input.allow_id_change {
        return Err(refuse("account.id_change_refused", "the group's gid differs"));
    }
    if group != GroupChange::None && group_entry(system, &want.gid.to_string()).map_err(failed)?.is_some() {
        return Err(refuse("account.id_taken", "another group holds the gid"));
    }
    if group == GroupChange::Gid && !local(system, "/etc/group", &want.group).map_err(failed)? {
        return Err(refuse("account.not_local", "the group is not in /etc/group"));
    }
    let uid_free = || match uid_owner(system, want.uid).map_err(failed)? {
        Some(owner) if owner != want.user => Err(refuse("account.id_taken", "another account holds the uid")),
        _ => Ok(()),
    };
    match user(system, &want.user).map_err(failed)? {
        None => uid_free()?,
        Some(entry) if entry.user != want.user => return Err(refuse("account.not_local", "the account resolves to another name")),
        Some(entry) => {
            // A primary gid that follows its group's gid change is that change, not the account's.
            let follows = held.as_ref().is_some_and(|(_, gid)| *gid == entry.gid);
            if (entry.uid != want.uid || (entry.gid != want.gid && !follows)) && !input.allow_id_change {
                return Err(refuse("account.id_change_refused", "the account's uid or gid differs"));
            }
            if entry.uid != want.uid {
                uid_free()?;
            }
            if entry != *want && !local(system, "/etc/passwd", &want.user).map_err(failed)? {
                return Err(refuse("account.not_local", "the account is not in /etc/passwd"));
            }
        }
    }
    Ok(group)
}

fn absent(system: &impl System, input: &Absent) -> Result<u32, Failure> {
    let (name, group) = (input.user.as_str(), input.group.as_str());
    let refuse = |code: &'static str, detail: &str| Failure::new(code, format!("{name}: {detail}"));
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{name}: {detail}"));
    let had = user(system, name).map_err(failed)?;
    let held = group_entry(system, group).map_err(failed)?;
    if let Some(entry) = &had {
        if entry.user != name || !local(system, "/etc/passwd", name).map_err(failed)? {
            return Err(refuse("account.not_local", "the account is not in /etc/passwd"));
        }
        if entry.group != group {
            return Err(refuse("account.group_conflict", "the account's primary group is another one"));
        }
        if runs(system, entry.uid).map_err(failed)? {
            return Err(refuse("account.in_use", "the account runs processes"));
        }
    }
    if let Some((held_name, gid)) = &held {
        if held_name != group || !local(system, "/etc/group", group).map_err(failed)? {
            return Err(refuse("account.not_local", "the group is not in /etc/group"));
        }
        if used(system, name, group, *gid).map_err(failed)? {
            return Err(refuse("account.group_in_use", "another user uses the group"));
        }
    }
    if had.is_some() {
        let argv: &[&str] = if input.remove_home { &["/usr/sbin/userdel", "--remove", "--", name] } else { &["/usr/sbin/userdel", "--", name] };
        change(system, argv).map_err(failed)?;
    }
    // `userdel` may remove the group itself, by its USERGROUPS_ENAB setting.
    if held.is_some() && group_entry(system, group).map_err(failed)?.is_some() {
        change(system, &["/usr/sbin/groupdel", "--", group]).map_err(failed)?;
    }
    if user(system, name).map_err(failed)?.is_some() || group_entry(system, group).map_err(failed)?.is_some() {
        return Err(failed("read-back".to_owned()));
    }
    Ok(u32::from(had.is_some()) + u32::from(held.is_some()))
}

/// A home or shell: an absolute path that fits a passwd field.
fn field(value: &str) -> bool {
    absolute(value) && !value.contains(':')
}

/// Runs one fixed change command in a clean environment.
fn change(system: &impl System, argv: &[&str]) -> Result<(), String> {
    system.change(SECONDS, &strings(argv)).map(drop)
}

/// Whether the local database file holds a line for `name`.
fn local(system: &impl System, file: &str, name: &str) -> Result<bool, String> {
    let text = std::fs::read_to_string(system.path(file)).map_err(|error| format!("{file}: {error}"))?;
    Ok(text.lines().any(|line| line.split(':').next() == Some(name)))
}

/// Whether a process runs with `uid` as its real, effective, saved or file-system user id.
fn runs(system: &impl System, uid: u32) -> Result<bool, String> {
    let entries = std::fs::read_dir(system.path("/proc")).map_err(|error| format!("/proc: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("/proc: {error}"))?;
        if !entry.file_name().to_string_lossy().bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        // A process that ends while the list is read has no status left.
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else { continue };
        let ids = status.lines().find_map(|line| line.strip_prefix("Uid:")).unwrap_or_default();
        if ids.split_whitespace().any(|id| id.parse() == Ok(uid)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a local user other than `name` has the group as its primary group, or the group lists a member other than `name`.
fn used(system: &impl System, name: &str, group: &str, gid: u32) -> Result<bool, String> {
    let passwd = std::fs::read_to_string(system.path("/etc/passwd")).map_err(|error| format!("/etc/passwd: {error}"))?;
    let primary = passwd.lines().map(|line| line.split(':').collect::<Vec<_>>()).any(|fields| fields.len() == 7 && fields[0] != name && fields[3].parse() == Ok(gid));
    let groups = std::fs::read_to_string(system.path("/etc/group")).map_err(|error| format!("/etc/group: {error}"))?;
    let members = groups
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .any(|fields| fields.len() == 4 && fields[0] == group && fields[3].split(',').any(|member| !member.is_empty() && member != name));
    Ok(primary || members)
}
