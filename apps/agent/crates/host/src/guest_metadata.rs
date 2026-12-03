use std::os::fd::AsFd as _;
use std::time::Duration;

use rustix::fs::{AtFlags, FileType, Uid, chownat, fstat};

use crate::{Failure, GuestRevision, Ids, System, at::At, bounded, invalid, mode};

pub(crate) fn ensure(
    system: &impl System,
    at: &At,
    path: &str,
    from_revision: &GuestRevision,
    uid: Option<u32>,
    requested_mode: Option<&str>,
) -> Result<u32, Failure> {
    let bits = requested_mode.and_then(mode);
    if !bounded(path)
        || !at.valid()
        || uid == Some(u32::MAX)
        || from_revision.ctime_nanoseconds >= 1_000_000_000
        || (uid.is_none() && bits.is_none())
        || (requested_mode.is_some() && bits.is_none())
    {
        return Err(invalid("guest metadata"));
    }

    let failed = || {
        Failure::new(
            "file.ensure_failed",
            "cannot converge the named guest entry's metadata",
        )
    };
    let conflict = || Failure::new("owned_revision_conflict", "the named guest entry changed");
    let query = |argv: &[String]| At::query_local(system, Duration::from_secs(10), argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let locate = || guest.entry_across_mounts(path).map_err(|_| failed());
    let entry = locate()?.ok_or_else(conflict)?;
    let still = || at.still_with(&guest, query).map_err(|_| failed());
    let stat = fstat(&entry).map_err(|_| failed())?;
    if GuestRevision::from_stat(&stat).as_ref() != Some(from_revision) {
        return Err(conflict());
    }

    let kind = FileType::from_raw_mode(stat.st_mode);
    if bits.is_some() && !matches!(kind, FileType::RegularFile | FileType::Directory) {
        return Err(invalid(
            "guest metadata mode requires a directory or regular file",
        ));
    }
    let owner = if let Some(uid) = uid {
        let (_, gid) = guest
            .guest_ids(stat.st_uid, stat.st_gid)
            .map_err(|_| failed())?;
        Some(
            guest
                .host_ids(Ids { uid, gid, mode: 0 })
                .map_err(|_| failed())?
                .uid,
        )
        .filter(|uid| *uid != stat.st_uid)
    } else {
        None
    };
    if owner.is_some() && kind != FileType::Directory && stat.st_nlink != 1 {
        return Err(conflict());
    }

    still()?;
    let current = locate()?.ok_or_else(conflict)?;
    if GuestRevision::from_stat(&fstat(&current).map_err(|_| failed())?).as_ref()
        != Some(from_revision)
    {
        return Err(conflict());
    }
    if let Some(owner) = owner {
        chownat(
            &entry,
            "",
            Some(Uid::from_raw(owner)),
            None,
            AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|_| failed())?;
    }
    let change_mode = bits.filter(|bits| owner.is_some() || stat.st_mode & 0o7777 != *bits);
    if let Some(bits) = change_mode {
        crate::acl::chmod(entry.as_fd(), bits).map_err(|_| failed())?;
    }

    still()?;
    let after = fstat(locate()?.ok_or_else(conflict)?).map_err(|_| failed())?;
    if (after.st_dev, after.st_ino) != (from_revision.device, from_revision.inode)
        || owner.is_some_and(|uid| after.st_uid != uid)
        || bits.is_some_and(|bits| after.st_mode & 0o7777 != bits)
    {
        return Err(conflict());
    }
    Ok(u32::from(owner.is_some() || change_mode.is_some()))
}
