use std::time::Duration;

use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
use serde::Deserialize;

use crate::{Failure, GuestRevision, System, at::At, bounded, guest::split, invalid, strings};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Publish {
    pub(crate) path: String,
    pub(crate) staged: String,
    pub(crate) from_revision: GuestRevision,
    pub(crate) replacing: Option<GuestRevision>,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Copy {
    pub(crate) source: String,
    pub(crate) path: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

pub(crate) fn copy(system: &impl System, at: &At, input: Copy) -> Result<u32, Failure> {
    let Copy {
        source,
        path,
        uid,
        gid,
    } = input;
    let Some((parent, _)) = split(&path) else {
        return Err(invalid("guest directory copy path"));
    };
    if !bounded(&path)
        || !bounded(&source)
        || !at.valid()
        || [0, u32::MAX].contains(&uid)
        || [0, u32::MAX].contains(&gid)
        || std::path::Path::new(&path).starts_with(&source)
        || std::path::Path::new(&source).starts_with(&path)
    {
        return Err(invalid("guest directory copy"));
    }

    let failed = || {
        Failure::new(
            "file.ensure_failed",
            "cannot copy the named guest directory",
        )
    };
    let conflict = || {
        Failure::new(
            "owned_revision_conflict",
            "a named guest directory entry changed",
        )
    };
    let query =
        |command_args: &[String]| At::query_local(system, Duration::from_secs(5), command_args);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let observe = |path| {
        guest
            .entry_across_mounts(path)
            .map_err(|_| failed())?
            .map(|entry| fstat(entry).map_err(|_| failed()))
            .transpose()
    };
    let is_dir =
        |stat: &rustix::fs::Stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory;
    let owns_dir = |stat: &rustix::fs::Stat| {
        is_dir(stat)
            && guest
                .guest_ids(stat.st_uid, stat.st_gid)
                .is_ok_and(|(owner, _)| owner == uid)
    };
    if !observe(&source)?.as_ref().is_some_and(is_dir)
        || !observe(parent)?.as_ref().is_some_and(owns_dir)
        || observe(&path)?.is_some()
    {
        return Err(conflict());
    }
    let args = strings(&[
        "/usr/bin/setpriv",
        "--reuid",
        &uid.to_string(),
        "--regid",
        &gid.to_string(),
        "--init-groups",
        "--",
        "/usr/bin/cp",
        "--archive",
        "--no-preserve=ownership",
        "--update=none-fail",
        "--no-target-directory",
        "--",
        &source,
        &path,
    ]);
    let limit = Duration::from_secs(45);
    let command_args = at.exec_local(limit, &args);
    let still = || at.still_with(&guest, query).map_err(|_| failed());
    still()?;
    let output = system
        .exec_bounded(47, &command_args, 4 * 1024)
        .map_err(|_| failed())?;
    if output.code != Some(0) {
        return Err(failed());
    }
    still()?;
    if !observe(&path)?.as_ref().is_some_and(owns_dir) {
        return Err(conflict());
    }
    Ok(1)
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub(crate) fn publish(system: &impl System, at: &At, input: Publish) -> Result<u32, Failure> {
    let Publish {
        path,
        staged,
        from_revision,
        replacing,
        uid,
        gid,
    } = input;
    let (Some((parent, live_name)), Some((stage_parent, staged_name))) =
        (split(&path), split(&staged))
    else {
        return Err(invalid("guest directory publish paths"));
    };
    if !bounded(&path)
        || !bounded(&staged)
        || !at.valid()
        || [0, u32::MAX].contains(&uid)
        || [0, u32::MAX].contains(&gid)
        || parent != stage_parent
        || live_name == staged_name
    {
        return Err(invalid("guest directory publish"));
    }

    let failed = || {
        Failure::new(
            "file.ensure_failed",
            "cannot publish the named guest directory",
        )
    };
    let conflict = || {
        Failure::new(
            "owned_revision_conflict",
            "a named guest directory entry changed",
        )
    };
    let query =
        |command_args: &[String]| At::query_local(system, Duration::from_secs(5), command_args);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let folder = guest
        .folder(parent)
        .map_err(|_| failed())?
        .ok_or_else(conflict)?;
    let owned = |stat: &rustix::fs::Stat| {
        guest
            .guest_ids(stat.st_uid, stat.st_gid)
            .is_ok_and(|(owner, _)| owner == uid)
    };
    let observe = |name| match openat(
        &folder,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(entry) => fstat(entry).map(Some).map_err(|_| failed()),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(_) => Err(failed()),
    };
    let still = || at.still_with(&guest, query).map_err(|_| failed());
    still()?;
    let stage = observe(staged_name)?;
    let live = observe(live_name)?;
    let same_inode = |stat: &rustix::fs::Stat| {
        (stat.st_dev, stat.st_ino) == (from_revision.device, from_revision.inode)
            && FileType::from_raw_mode(stat.st_mode) == FileType::Directory
            && owned(stat)
    };
    let displaced = |stage: Option<rustix::fs::Stat>| match (&replacing, stage) {
        (None, None) => true,
        (Some(expected), Some(stat)) => {
            FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                && (stat.st_dev, stat.st_ino) == (expected.device, expected.inode)
        }
        _ => false,
    };
    if live.as_ref().is_some_and(same_inode) && displaced(stage) {
        return Ok(0);
    }
    if !stage.as_ref().is_some_and(|stat| {
        same_inode(stat) && GuestRevision::from_stat(stat).as_ref() == Some(&from_revision)
    }) {
        return Err(conflict());
    }
    let behavior = match (&replacing, live) {
        (None, None) => "--update=none-fail",
        (Some(expected), Some(stat))
            if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                && GuestRevision::from_stat(&stat).as_ref() == Some(expected) =>
        {
            "--exchange"
        }
        _ => return Err(conflict()),
    };
    let args = strings(&[
        "/usr/bin/setpriv",
        "--reuid",
        &uid.to_string(),
        "--regid",
        &gid.to_string(),
        "--init-groups",
        "--",
        "/usr/bin/mv",
        behavior,
        "--no-copy",
        "--no-target-directory",
        "--",
        &staged,
        &path,
    ]);
    let command_args = at.exec_local(Duration::from_secs(5), &args);
    if system
        .exec_bounded(7, &command_args, 4 * 1024)
        .map_err(|_| failed())?
        .code
        != Some(0)
    {
        return Err(failed());
    }
    still()?;
    if !observe(live_name)?.as_ref().is_some_and(same_inode) || !displaced(observe(staged_name)?) {
        return Err(conflict());
    }
    Ok(1)
}
