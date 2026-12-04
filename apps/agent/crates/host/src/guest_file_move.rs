//! Publish one bounded regular file at a sibling name under a verified local guest account.

use std::time::Duration;

use crate::at::At;
use crate::guest::{read_plain, split, Found, Plain, EDIT_BOUND};
use crate::{bounded, invalid, sha256, strings, Failure, System, DIGEST};

const LIMIT: Duration = Duration::from_secs(10);

pub(crate) fn publish(
    system: &impl System,
    at: &At,
    path: &str,
    staged: &str,
    digest: &str,
    uid: u32,
    gid: u32,
) -> Result<u32, Failure> {
    let (Some((parent, live_name)), Some((stage_parent, staged_name))) =
        (split(path), split(staged))
    else {
        return Err(invalid("guest file move paths"));
    };
    if !at.valid()
        || !bounded(path)
        || !bounded(staged)
        || parent != stage_parent
        || live_name == staged_name
        || !DIGEST.is_match(digest)
        || [0, u32::MAX].contains(&uid)
        || [0, u32::MAX].contains(&gid)
    {
        return Err(invalid("guest file move"));
    }

    let failed = || {
        Failure::new(
            "file.guest_move_failed",
            "the staged file could not be published",
        )
    };
    let query = |argv: &[String]| At::query_local(system, LIMIT, argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let still = || at.still_with(&guest, query).map_err(|_| failed());
    let folder = guest
        .folder(parent)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    let read = |leaf| read_plain(&folder, leaf, EDIT_BOUND).map_err(|_| failed());
    let matches = |file: &Plain| {
        sha256(&file.bytes) == digest
            && guest
                .guest_ids(file.uid, file.gid)
                .is_ok_and(|(owner, _)| owner == uid)
    };
    let stage = read(staged_name)?;
    let live = read(live_name)?;
    if matches!(stage, Found::Absent) && matches!(&live, Found::Plain(file) if matches(file)) {
        still()?;
        return Ok(0);
    }
    if !matches!(&stage, Found::Plain(file) if matches(file))
        || !matches!(live, Found::Absent | Found::Plain(_))
    {
        return Err(failed());
    }
    still()?;
    let argv = at.exec_account(
        LIMIT,
        uid,
        gid,
        &strings(&["/usr/bin/mv", "--no-copy", "-T", "--", staged, path]),
    );
    system.run_clean(LIMIT, &argv).map_err(|_| failed())?;
    still()?;
    if !matches!(read(staged_name)?, Found::Absent)
        || !matches!(read(live_name)?, Found::Plain(file) if matches(&file))
    {
        return Err(failed());
    }
    Ok(1)
}
