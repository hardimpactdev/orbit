use std::time::Duration;

use rustix::fs::{FileType, Mode, OFlags, RenameFlags, fstat, openat, renameat_with};
use serde::Deserialize;

use crate::{Failure, GuestRevision, System, at::At, bounded, guest::split, invalid};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Publish {
    pub(crate) path: String,
    pub(crate) staged: String,
    pub(crate) from_revision: GuestRevision,
    pub(crate) replacing: Option<GuestRevision>,
    pub(crate) uid: u32,
}

pub(crate) fn publish(system: &impl System, at: &At, input: Publish) -> Result<u32, Failure> {
    let Publish {
        path,
        staged,
        from_revision,
        replacing,
        uid,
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
    let query = |argv: &[String]| At::query_local(system, Duration::from_secs(5), argv);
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
    if !owned(&fstat(&folder).map_err(|_| failed())?) {
        return Err(conflict());
    }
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
    let flags = match (&replacing, live) {
        (None, None) => RenameFlags::NOREPLACE,
        (Some(expected), Some(stat))
            if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                && GuestRevision::from_stat(&stat).as_ref() == Some(expected) =>
        {
            RenameFlags::EXCHANGE
        }
        _ => return Err(conflict()),
    };
    renameat_with(&folder, staged_name, &folder, live_name, flags).map_err(|_| failed())?;
    still()?;
    if !observe(live_name)?.as_ref().is_some_and(same_inode) || !displaced(observe(staged_name)?) {
        return Err(conflict());
    }
    Ok(1)
}
