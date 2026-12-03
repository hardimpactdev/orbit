//! `account.ensure`: one user account and its primary group, present with the home and shell the Gateway sends and a uid
//! and gid it sends or the system assigns, or absent. It also converges one standalone group. It reads through
//! `account.read`'s NSS lookup, changes only what differs with a fixed `groupadd`, `groupmod`, `useradd`, `usermod`,
//! `userdel` or `groupdel` argv in a clean environment, and reads the account back the same way.
//!
//! It changes only plain local accounts whose `/etc/passwd` and `/etc/group` records match what NSS resolves: any other
//! account refuses. It manages the passwd home field only and never makes, fills, re-owns or removes a home folder, so a
//! uid or gid change, which `usermod` would carry into the home folder, refuses while that folder exists.

use serde::Deserialize;
use std::time::Duration;

use crate::account::{group_entry, passwd_entry, primaries, uid_owner, Entry, Passwd};
use crate::at::At;
use crate::{invalid, parse, strings, Failure, System, NAME};

/// Each change command's time limit, in seconds.
const SECONDS: u32 = 30;

/// The files `useradd` would add subordinate id ranges to; it runs with both counts at 0, and they must not change.
const SUBORDINATE: [&str; 2] = ["/etc/subuid", "/etc/subgid"];

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Input {
    Present(Present),
    Absent(Absent),
    /// A group that is not a user's primary group.
    Group(Group),
    Member(Member),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    at: At,
    user: String,
    uid: u32,
    group: String,
    gid: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Present {
    user: String,
    /// Omitted only with `assign`: the system chooses the uid. A present `null` or other non-number refuses.
    #[serde(default, deserialize_with = "given")]
    uid: Option<u32>,
    group: String,
    /// Omitted only with `assign`: the system chooses the gid. A present `null` or other non-number refuses.
    #[serde(default, deserialize_with = "given")]
    gid: Option<u32>,
    home: String,
    shell: String,
    /// Whether an existing account's uid or gid, or its group's gid, may change.
    #[serde(default)]
    allow_id_change: bool,
    /// The order omits `uid` or `gid` and the system assigns that id.
    #[serde(default)]
    assign: bool,
}

/// One group, present or absent, that no account in this order owns.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    #[serde(rename = "group")]
    name: String,
    presence: Presence,
    /// Omitted on `present`: `groupadd --system` assigns the gid. Refused on `absent`. A present `null` or other non-number refuses.
    #[serde(default, deserialize_with = "given")]
    gid: Option<u32>,
    /// Whether an existing group's gid may change.
    #[serde(default)]
    allow_id_change: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Presence {
    Present,
    Absent,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Absent {
    user: String,
    group: String,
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
/// `host.input_invalid` for an input outside its shape; `account.unresolved` for an account or group that NSS does not resolve
/// while its local file holds it; `account.not_local` for an account or group to change whose local record does not match
/// what NSS resolves; `account.id_change_refused`, `account.id_taken` and `account.home_exists` for a uid or gid change that
/// is not allowed, is held by another account or group, or would re-own a home folder; `account.group_in_use` for a group to
/// renumber or remove that another account uses; `account.group_conflict` and `account.in_use` for an account to remove whose
/// primary group is another one or that runs processes; and `account.ensure_failed` for a lookup, a change or a read-back
/// that fails.
pub fn account_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !crate::at::objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("input"));
    }
    match parse(input)? {
        Input::Present(input) => {
            let omitted = input.uid.is_none() || input.gid.is_none();
            if !NAME.is_match(&input.user) || !NAME.is_match(&input.group) || !field(&input.home) || !field(&input.shell) || input.assign != omitted || input.uid == Some(u32::MAX) || input.gid == Some(u32::MAX) {
                return Err(invalid("account"));
            }
            if input.assign { present_assigned(system, &input) } else { present(system, &input) }
        }
        Input::Absent(input) => {
            if !NAME.is_match(&input.user) || !NAME.is_match(&input.group) {
                return Err(invalid("account"));
            }
            absent(system, &input)
        }
        Input::Group(input) => {
            if !NAME.is_match(&input.name) || input.gid == Some(u32::MAX) || (input.presence == Presence::Absent && input.gid.is_some()) {
                return Err(invalid("account"));
            }
            group_ensure(system, &input)
        }
        Input::Member(input) => ensure_guest_member(system, &input),
    }
}

fn ensure_guest_member(system: &impl System, input: &Member) -> Result<u32, Failure> {
    if !input.at.valid() || !NAME.is_match(&input.user) || !NAME.is_match(&input.group)
        || input.uid == 0 || input.gid == 0 || input.uid == u32::MAX || input.gid == u32::MAX {
        return Err(invalid("guest supplementary membership"));
    }

    let limit = Duration::from_secs(5);
    let failed = || Failure::new("account.ensure_failed", "guest account or group could not be verified");
    let call = |argv: &[&str]| {
        let argv = input.at.exec_local(limit, &strings(argv));
        let answer = system.exec_bounded(5, &argv, 8192).map_err(|_| failed())?;
        if answer.code != Some(0) {
            return Err(failed());
        }
        String::from_utf8(answer.stdout).map_err(|_| failed())
    };
    let member = || -> Result<bool, Failure> {
        let passwd = call(&["/usr/bin/getent", "-s", "files", "--", "passwd", &input.user])?;
        let group = call(&["/usr/bin/getent", "-s", "files", "--", "group", &input.group])?;
        if !account_id_matches(&passwd, &input.user, input.uid)
            || !account_id_matches(&group, &input.group, input.gid)
            || call(&["/usr/bin/id", "-u", "--", &input.user])?.trim().parse::<u32>() != Ok(input.uid)
            || !account_id_matches(&call(&["/usr/bin/getent", "--", "group", &input.group])?, &input.group, input.gid) {
            return Err(Failure::new("account.not_local", "guest account or group identities differ"));
        }
        Ok(call(&["/usr/bin/id", "-G", "--", &input.user])?.split_ascii_whitespace()
            .any(|gid| gid.parse::<u32>() == Ok(input.gid)))
    };
    if member()? {
        return Ok(0);
    }
    call(&["/usr/sbin/usermod", "-a", "-G", &input.group, "--", &input.user])?;
    if !member()? {
        return Err(failed());
    }
    Ok(1)
}

fn account_id_matches(record: &str, name: &str, id: u32) -> bool {
    let mut lines = record.lines();
    let Some(line) = lines.next().filter(|_| lines.next().is_none()) else { return false; };
    let mut fields = line.split(':');
    fields.next() == Some(name) && fields.nth(1).and_then(|value| value.parse::<u32>().ok()) == Some(id)
}

#[cfg(test)]
#[test]
fn guest_account_identity_requires_one_matching_local_record() {
    assert!(account_id_matches("app:x:33:33::/var/www:/bin/sh\n", "app", 33));
    assert!(account_id_matches("app:x:33:worker\n", "app", 33));
    assert!(!account_id_matches("different:x:33:worker\n", "app", 33));
    assert!(!account_id_matches("app:x:34:worker\n", "app", 33));
    assert!(!account_id_matches("app:x:33:worker\napp:x:34:\n", "app", 33));
}

fn present(system: &impl System, input: &Present) -> Result<u32, Failure> {
    let uid = input.uid.expect("a numbered account names its uid");
    let gid = input.gid.expect("a numbered account names its gid");
    let want = Entry { user: input.user.clone(), uid, gid, group: input.group.clone(), home: input.home.clone(), shell: input.shell.clone() };
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", want.user));
    let group = plan(system, input, uid, gid)?;
    let mut changes = 0;
    let gid = want.gid.to_string();
    match group {
        GroupChange::Add => change(system, &["/usr/sbin/groupadd", "--gid", &gid, "--", &want.group]).map_err(failed)?,
        GroupChange::Gid => change(system, &["/usr/sbin/groupmod", "--gid", &gid, "--", &want.group]).map_err(failed)?,
        GroupChange::None => {}
    }
    changes += u32::from(group != GroupChange::None);
    let uid = want.uid.to_string();
    if let Some(entry) = resolved_user(system, &want.user).map_err(|failure| named(&failure, &want.user))? {
        // `usermod --home` without `--move-home` changes only the field.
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
        let before = SUBORDINATE.map(|file| std::fs::read(system.path(file)).ok());
        change(
            system,
            &["/usr/sbin/useradd", "--uid", &uid, "--gid", &gid, "--no-user-group", "--home-dir", &want.home, "--shell", &want.shell, "--no-create-home", "--key", "SUB_UID_COUNT=0", "--key", "SUB_GID_COUNT=0", "--", &want.user],
        )
        .map_err(failed)?;
        if SUBORDINATE.map(|file| std::fs::read(system.path(file)).ok()) != before {
            return Err(failed("useradd changed the subordinate id files".to_owned()));
        }
        changes += 1;
    }
    // The read-back: an account or group that NSS hides, by name or by gid, is unresolved, never a mismatch.
    let unresolved = |what: &str| Failure::new("account.unresolved", format!("{}: the read-back does not resolve the {what}", want.user));
    let entry = resolved_user(system, &want.user).map_err(|failure| named(&failure, &want.user))?.ok_or_else(|| unresolved("account"))?;
    let primary = gid_holder(system, entry.gid).map_err(|failure| named(&failure, &want.user))?.ok_or_else(|| unresolved("primary group"))?;
    let held = resolved_group(system, &want.group).map_err(|failure| named(&failure, &want.user))?.ok_or_else(|| unresolved("group"))?;
    let read = Entry { user: entry.user, uid: entry.uid, gid: entry.gid, group: primary, home: entry.home, shell: entry.shell };
    if read != want || held != want.gid {
        return Err(failed("read-back".to_owned()));
    }
    Ok(changes)
}

/// Reads the group and the account and refuses before any change: what the group needs.
fn plan(system: &impl System, input: &Present, uid: u32, gid: u32) -> Result<GroupChange, Failure> {
    let refuse = |code: &'static str, detail: &str| Failure::new(code, format!("{}: {detail}", input.user));
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", input.user));
    let held = resolved_group(system, &input.group).map_err(|failure| named(&failure, &input.user))?;
    let had = resolved_user(system, &input.user).map_err(|failure| named(&failure, &input.user))?;
    let group = match held {
        None => GroupChange::Add,
        Some(held_gid) if held_gid != gid => GroupChange::Gid,
        Some(_) => GroupChange::None,
    };
    if group == GroupChange::Gid {
        if !input.allow_id_change {
            return Err(refuse("account.id_change_refused", "the group's gid differs"));
        }
        let held = held.unwrap_or_default();
        if local_group(system, &input.group).map_err(failed)? != Some(held) {
            return Err(refuse("account.not_local", "the group's /etc/group record does not match"));
        }
        if others(system, &input.user, held).map_err(failed)? || members(system, &input.user, &input.group).map_err(failed)? {
            return Err(refuse("account.group_in_use", "another account uses the group"));
        }
    }
    if group != GroupChange::None && gid_holder(system, gid).map_err(|failure| named(&failure, &input.user))?.is_some() {
        return Err(refuse("account.id_taken", "another group holds the gid"));
    }
    let uid_free = || match uid_holder(system, uid).map_err(|failure| named(&failure, &input.user))? {
        Some(owner) if owner != input.user => Err(refuse("account.id_taken", "another account holds the uid")),
        _ => Ok(()),
    };
    let Some(entry) = had else {
        uid_free()?;
        return Ok(group);
    };
    // A primary gid that follows its group's renumbering is allowed with that change; either way the account's gid changes.
    let regid = entry.gid != gid && held != Some(entry.gid);
    let renumbered = entry.uid != uid || entry.gid != gid;
    if (entry.uid != uid || regid) && !input.allow_id_change {
        return Err(refuse("account.id_change_refused", "the account's uid or gid differs"));
    }
    // `usermod --uid` and `--gid` re-own the files in the home folder, and a `groupmod` leaves them on the old gid.
    if renumbered && [&entry.home, &input.home].iter().any(|home| system.path(home).symlink_metadata().is_ok()) {
        return Err(refuse("account.home_exists", "a uid or gid change would re-own the home folder"));
    }
    if entry.uid != uid {
        uid_free()?;
    }
    let differs = renumbered || entry.home != input.home || entry.shell != input.shell;
    if differs && local_user(system, &input.user).map_err(failed)? != Some((entry.uid, entry.gid)) {
        return Err(refuse("account.not_local", "the account's /etc/passwd record does not match"));
    }
    Ok(group)
}

/// A present account whose order omits `uid` or `gid`. Every refusal is decided before the first change.
fn present_assigned(system: &impl System, input: &Present) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", input.user));
    let held = resolved_group(system, &input.group).map_err(|failure| named(&failure, &input.user))?;
    let had = resolved_user(system, &input.user).map_err(|failure| named(&failure, &input.user))?;
    let gid_work = match (input.gid, held) {
        (None, Some(gid)) => GidWork::Keep(gid),
        (None, None) => GidWork::Assign,
        (Some(gid), None) => GidWork::Add(gid),
        (Some(gid), Some(held_gid)) if gid == held_gid => GidWork::Keep(gid),
        (Some(gid), Some(_)) => GidWork::Renumber(gid),
    };
    refuse_assigned(system, input, held, had.as_ref(), gid_work)?;
    let mut changes = 0;
    let gid = match gid_work {
        GidWork::Keep(gid) => gid,
        GidWork::Add(gid) => {
            let text = gid.to_string();
            change(system, &["/usr/sbin/groupadd", "--gid", &text, "--", &input.group]).map_err(failed)?;
            changes += 1;
            gid
        }
        GidWork::Renumber(gid) => {
            let text = gid.to_string();
            change(system, &["/usr/sbin/groupmod", "--gid", &text, "--", &input.group]).map_err(failed)?;
            changes += 1;
            gid
        }
        GidWork::Assign => {
            change(system, &["/usr/sbin/groupadd", "--system", "--", &input.group]).map_err(failed)?;
            changes += 1;
            resolved_group(system, &input.group).map_err(|failure| named(&failure, &input.user))?.ok_or_else(|| failed("read-back".to_owned()))?
        }
    };
    // A fresh passwd entry: `groupmod` moves the primary gid, and `usermod` must not repeat it.
    let current = resolved_user(system, &input.user).map_err(|failure| named(&failure, &input.user))?;
    changes += apply_assigned_account(system, input, current.as_ref(), gid)?;
    let unresolved = |what: &str| Failure::new("account.unresolved", format!("{}: the read-back does not resolve the {what}", input.user));
    let entry = resolved_user(system, &input.user).map_err(|failure| named(&failure, &input.user))?.ok_or_else(|| unresolved("account"))?;
    let primary = gid_holder(system, entry.gid).map_err(|failure| named(&failure, &input.user))?.ok_or_else(|| unresolved("primary group"))?;
    let held = resolved_group(system, &input.group).map_err(|failure| named(&failure, &input.user))?.ok_or_else(|| unresolved("group"))?;
    if entry.user != input.user || entry.gid != gid || held != gid || primary != input.group || entry.home != input.home || entry.shell != input.shell || input.uid.is_some_and(|uid| entry.uid != uid) {
        return Err(failed("read-back".to_owned()));
    }
    Ok(changes)
}

/// Refusals for an assigned account, before any change.
fn refuse_assigned(system: &impl System, input: &Present, held: Option<u32>, had: Option<&Passwd>, gid_work: GidWork) -> Result<(), Failure> {
    let refuse = |code: &'static str, detail: &str| Failure::new(code, format!("{}: {detail}", input.user));
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", input.user));
    if let GidWork::Renumber(gid) = gid_work {
        if !input.allow_id_change {
            return Err(refuse("account.id_change_refused", "the group's gid differs"));
        }
        let held_gid = held.unwrap_or_default();
        if local_group(system, &input.group).map_err(failed)? != Some(held_gid) {
            return Err(refuse("account.not_local", "the group's /etc/group record does not match"));
        }
        if others(system, &input.user, held_gid).map_err(failed)? || members(system, &input.user, &input.group).map_err(failed)? {
            return Err(refuse("account.group_in_use", "another account uses the group"));
        }
        if gid_holder(system, gid).map_err(|failure| named(&failure, &input.user))?.is_some() {
            return Err(refuse("account.id_taken", "another group holds the gid"));
        }
    }
    if let GidWork::Add(gid) = gid_work {
        if gid_holder(system, gid).map_err(|failure| named(&failure, &input.user))?.is_some() {
            return Err(refuse("account.id_taken", "another group holds the gid"));
        }
    }
    let known_gid = match gid_work {
        GidWork::Keep(gid) | GidWork::Add(gid) | GidWork::Renumber(gid) => Some(gid),
        GidWork::Assign => None,
    };
    if let Some(uid) = input.uid {
        if uid_holder(system, uid).map_err(|failure| named(&failure, &input.user))?.is_some_and(|owner| owner != input.user) {
            return Err(refuse("account.id_taken", "another account holds the uid"));
        }
    }
    let Some(entry) = had else { return Ok(()) };
    let gid_changes = known_gid.is_none_or(|gid| entry.gid != gid);
    let uid_changes = input.uid.is_some_and(|uid| entry.uid != uid);
    if (uid_changes || gid_changes) && !input.allow_id_change {
        return Err(refuse("account.id_change_refused", "the account's uid or gid differs"));
    }
    if (uid_changes || gid_changes) && [&entry.home, &input.home].iter().any(|home| system.path(home).symlink_metadata().is_ok()) {
        return Err(refuse("account.home_exists", "a uid or gid change would re-own the home folder"));
    }
    let differs = uid_changes || gid_changes || entry.home != input.home || entry.shell != input.shell;
    if differs && local_user(system, &input.user).map_err(failed)? != Some((entry.uid, entry.gid)) {
        return Err(refuse("account.not_local", "the account's /etc/passwd record does not match"));
    }
    Ok(())
}

/// `usermod` or `useradd` for an account whose gid is already the one the order holds. Answers the account's changes.
fn apply_assigned_account(system: &impl System, input: &Present, had: Option<&Passwd>, gid: u32) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{}: {detail}", input.user));
    let gid_text = gid.to_string();
    let Some(entry) = had else {
        let before = SUBORDINATE.map(|file| std::fs::read(system.path(file)).ok());
        let uid_text = input.uid.map(|uid| uid.to_string());
        let mut argv = vec!["/usr/sbin/useradd"];
        if let Some(uid) = uid_text.as_deref() {
            argv.extend(["--uid", uid]);
        } else {
            argv.push("--system");
        }
        argv.extend(["--gid", &gid_text, "--no-user-group", "--home-dir", &input.home, "--shell", &input.shell, "--no-create-home", "--key", "SUB_UID_COUNT=0", "--key", "SUB_GID_COUNT=0", "--", &input.user]);
        change(system, &argv).map_err(failed)?;
        if SUBORDINATE.map(|file| std::fs::read(system.path(file)).ok()) != before {
            return Err(failed("useradd changed the subordinate id files".to_owned()));
        }
        return Ok(1);
    };
    let mut changes = 0;
    let mut argv = vec!["/usr/sbin/usermod".to_owned()];
    if let Some(uid) = input.uid.filter(|uid| *uid != entry.uid) {
        argv.push("--uid".to_owned());
        argv.push(uid.to_string());
        changes += 1;
    }
    if entry.gid != gid {
        argv.extend(["--gid".to_owned(), gid_text]);
        changes += 1;
    }
    if entry.home != input.home {
        argv.extend(["--home".to_owned(), input.home.clone()]);
        changes += 1;
    }
    if entry.shell != input.shell {
        argv.extend(["--shell".to_owned(), input.shell.clone()]);
        changes += 1;
    }
    if changes > 0 {
        argv.extend(["--".to_owned(), input.user.clone()]);
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        change(system, &refs).map_err(failed)?;
    }
    Ok(changes)
}

/// What a standalone group's gid needs. `Assign` is `groupadd --system` with no number.
#[derive(Clone, Copy)]
enum GidWork {
    Keep(u32),
    Add(u32),
    Renumber(u32),
    Assign,
}

/// One group that is not created as a user's primary group. An unused group can be removed. Every other account stays.
fn group_ensure(system: &impl System, input: &Group) -> Result<u32, Failure> {
    let name = input.name.as_str();
    let refuse = |code: &'static str, detail: &str| Failure::new(code, format!("{name}: {detail}"));
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{name}: {detail}"));
    let held = resolved_group(system, name).map_err(|failure| named(&failure, name))?;
    match input.presence {
        Presence::Absent => {
            let Some(gid) = held else { return Ok(0) };
            if local_group(system, name).map_err(failed)? != Some(gid) {
                return Err(refuse("account.not_local", "the group's /etc/group record does not match"));
            }
            // No account of this order is exempt: the group is not someone's primary group here.
            if others(system, "", gid).map_err(failed)? || members(system, "", name).map_err(failed)? {
                return Err(refuse("account.group_in_use", "another account uses the group"));
            }
            change(system, &["/usr/sbin/groupdel", "--", name]).map_err(failed)?;
            if resolved_group(system, name).map_err(|failure| named(&failure, name))?.is_some() {
                return Err(failed("read-back".to_owned()));
            }
            Ok(1)
        }
        Presence::Present => match (input.gid, held) {
            (None, Some(_)) => Ok(0),
            (Some(gid), Some(held_gid)) if gid == held_gid => Ok(0),
            (None, None) => {
                change(system, &["/usr/sbin/groupadd", "--system", "--", name]).map_err(failed)?;
                resolved_group(system, name).map_err(|failure| named(&failure, name))?.ok_or_else(|| failed("read-back".to_owned()))?;
                Ok(1)
            }
            (Some(gid), None) => {
                if gid_holder(system, gid).map_err(|failure| named(&failure, name))?.is_some() {
                    return Err(refuse("account.id_taken", "another group holds the gid"));
                }
                let text = gid.to_string();
                change(system, &["/usr/sbin/groupadd", "--gid", &text, "--", name]).map_err(failed)?;
                if resolved_group(system, name).map_err(|failure| named(&failure, name))? != Some(gid) {
                    return Err(failed("read-back".to_owned()));
                }
                Ok(1)
            }
            (Some(gid), Some(held_gid)) => {
                if !input.allow_id_change {
                    return Err(refuse("account.id_change_refused", "the group's gid differs"));
                }
                if local_group(system, name).map_err(failed)? != Some(held_gid) {
                    return Err(refuse("account.not_local", "the group's /etc/group record does not match"));
                }
                if others(system, "", held_gid).map_err(failed)?
                    || members(system, "", name).map_err(failed)?
                {
                    return Err(refuse(
                        "account.group_in_use",
                        "another account uses the group",
                    ));
                }
                if gid_holder(system, gid).map_err(|failure| named(&failure, name))?.is_some() {
                    return Err(refuse("account.id_taken", "another group holds the gid"));
                }
                let text = gid.to_string();
                change(system, &["/usr/sbin/groupmod", "--gid", &text, "--", name]).map_err(failed)?;
                if resolved_group(system, name).map_err(|failure| named(&failure, name))? != Some(gid) {
                    return Err(failed("read-back".to_owned()));
                }
                Ok(1)
            }
        },
    }
}

fn absent(system: &impl System, input: &Absent) -> Result<u32, Failure> {
    let (name, group) = (input.user.as_str(), input.group.as_str());
    let refuse = |code: &'static str, detail: &str| Failure::new(code, format!("{name}: {detail}"));
    let failed = |detail: String| Failure::new("account.ensure_failed", format!("{name}: {detail}"));
    let had = resolved_user(system, name).map_err(|failure| named(&failure, name))?;
    let held = resolved_group(system, group).map_err(|failure| named(&failure, name))?;
    if let Some(entry) = &had {
        if local_user(system, name).map_err(failed)? != Some((entry.uid, entry.gid)) {
            return Err(refuse("account.not_local", "the account's /etc/passwd record does not match"));
        }
        if held.is_some_and(|gid| gid != entry.gid) || gid_holder(system, entry.gid).map_err(|failure| named(&failure, name))?.is_some_and(|held| held != group) {
            return Err(refuse("account.group_conflict", "the account's primary group is another one"));
        }
        if runs(system, entry.uid).map_err(failed)? {
            return Err(refuse("account.in_use", "the account runs processes"));
        }
    }
    if let Some(gid) = held {
        if local_group(system, group).map_err(failed)? != Some(gid) {
            return Err(refuse("account.not_local", "the group's /etc/group record does not match"));
        }
        if others(system, name, gid).map_err(failed)? || members(system, name, group).map_err(failed)? {
            return Err(refuse("account.group_in_use", "another account uses the group"));
        }
    }
    // `userdel` runs without `--remove`: the home folder and mail spool stay.
    if had.is_some() {
        change(system, &["/usr/sbin/userdel", "--", name]).map_err(failed)?;
    }
    // `userdel` may remove the group itself, by its USERGROUPS_ENAB setting.
    if held.is_some() && resolved_group(system, group).map_err(|failure| named(&failure, name))?.is_some() {
        change(system, &["/usr/sbin/groupdel", "--", group]).map_err(failed)?;
    }
    let user_left = resolved_user(system, name).map_err(|failure| named(&failure, name))?.is_some();
    if user_left || resolved_group(system, group).map_err(|failure| named(&failure, name))?.is_some() {
        return Err(failed("read-back".to_owned()));
    }
    Ok(u32::from(had.is_some()) + u32::from(held.is_some()))
}

/// The account NSS resolves under its own name. NSS answering no account while `/etc/passwd` holds one is a source that
/// fails, never absence, and an account NSS answers under another canonical name is not this local one.
fn resolved_user(system: &impl System, name: &str) -> Result<Option<Passwd>, Failure> {
    let failed = |detail: String| Failure::new("account.ensure_failed", detail);
    match passwd_entry(system, name).map_err(failed)? {
        None if local_user(system, name).map_err(failed)?.is_some() => Err(Failure::new("account.unresolved", "NSS does not resolve the account /etc/passwd holds")),
        Some(entry) if entry.user != name => Err(Failure::new("account.not_local", "the account resolves to another name")),
        entry => Ok(entry),
    }
}

/// The gid of the group NSS resolves under its own name, with the same rules as [`resolved_user`].
fn resolved_group(system: &impl System, name: &str) -> Result<Option<u32>, Failure> {
    let failed = |detail: String| Failure::new("account.ensure_failed", detail);
    match group_entry(system, name).map_err(failed)? {
        None if local_group(system, name).map_err(failed)?.is_some() => Err(Failure::new("account.unresolved", "NSS does not resolve the group /etc/group holds")),
        Some((held, _)) if held != name => Err(Failure::new("account.not_local", "the group resolves to another name")),
        held => Ok(held.map(|(_, gid)| gid)),
    }
}

/// The name of the group that holds `gid`. NSS answering none while `/etc/group` holds the gid is unresolved, never absence.
fn gid_holder(system: &impl System, gid: u32) -> Result<Option<String>, Failure> {
    let failed = |detail: String| Failure::new("account.ensure_failed", detail);
    match group_entry(system, &gid.to_string()).map_err(failed)? {
        None if rows(system, "/etc/group").map_err(failed)?.iter().any(|row| row.len() == 4 && row[2].parse() == Ok(gid)) => {
            Err(Failure::new("account.unresolved", format!("NSS does not resolve gid {gid}, which /etc/group holds")))
        }
        held => Ok(held.map(|(name, _)| name)),
    }
}

/// The name of the account that holds `uid`, with the same rule as [`gid_holder`] for `/etc/passwd`.
fn uid_holder(system: &impl System, uid: u32) -> Result<Option<String>, Failure> {
    let failed = |detail: String| Failure::new("account.ensure_failed", detail);
    match uid_owner(system, uid).map_err(failed)? {
        None if rows(system, "/etc/passwd").map_err(failed)?.iter().any(|row| row.len() == 7 && row[2].parse() == Ok(uid)) => {
            Err(Failure::new("account.unresolved", format!("NSS does not resolve uid {uid}, which /etc/passwd holds")))
        }
        held => Ok(held),
    }
}

/// A failure with the account's name in its detail.
fn named(failure: &Failure, name: &str) -> Failure {
    Failure::new(failure.code, format!("{name}: {}", failure.detail))
}

/// A field that may be left out but, when given, holds a value. An explicit `null` or other non-number refuses, so it is not an omitted id.
fn given<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A home or shell: an absolute path that a passwd field can hold, so no `:`, line break or NUL.
fn field(value: &str) -> bool {
    value.starts_with('/') && !value.contains([':', '\n', '\0'])
}

/// Runs one fixed change command in a clean environment.
fn change(system: &impl System, argv: &[&str]) -> Result<(), String> {
    system.change(SECONDS, &strings(argv)).map(drop)
}

/// The rows of a local database file, split at `:`.
fn rows(system: &impl System, file: &str) -> Result<Vec<Vec<String>>, String> {
    let text = std::fs::read_to_string(system.path(file)).map_err(|error| format!("{file}: {error}"))?;
    Ok(text.lines().map(|line| line.split(':').map(str::to_owned).collect()).collect())
}

/// The uid and gid of `name`'s `/etc/passwd` record.
fn local_user(system: &impl System, name: &str) -> Result<Option<(u32, u32)>, String> {
    Ok(rows(system, "/etc/passwd")?.iter().find(|row| row.len() == 7 && row[0] == name).and_then(|row| Some((row[2].parse().ok()?, row[3].parse().ok()?))))
}

/// The gid of `name`'s `/etc/group` record.
fn local_group(system: &impl System, name: &str) -> Result<Option<u32>, String> {
    Ok(rows(system, "/etc/group")?.iter().find(|row| row.len() == 4 && row[0] == name).and_then(|row| row[2].parse().ok()))
}

/// Whether an account other than `name`, in `/etc/passwd` or among those NSS enumerates, has `gid` as its primary group.
fn others(system: &impl System, name: &str, gid: u32) -> Result<bool, String> {
    let local = rows(system, "/etc/passwd")?.into_iter().filter(|row| row.len() == 7 && row[3].parse() == Ok(gid)).map(|row| row[0].clone());
    Ok(local.chain(primaries(system, gid)?).any(|user| user != name))
}

/// Whether the group's `/etc/group` record lists a member other than `name`.
fn members(system: &impl System, name: &str, group: &str) -> Result<bool, String> {
    Ok(rows(system, "/etc/group")?.iter().any(|row| row.len() == 4 && row[0] == group && row[3].split(',').any(|member| !member.is_empty() && member != name)))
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
