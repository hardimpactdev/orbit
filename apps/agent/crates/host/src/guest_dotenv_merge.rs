//! Guarded splice of one private dotenv render into a verified guest file.

use orbit_executor_core::dotenv_merge::{merge, Keys, Merge};
use serde::Deserialize;

use crate::{at, bounded, guest, invalid, parse, BlobRef, Failure, Ids, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    content: BlobRef,
    uid: u32,
    gid: u32,
    from_sha256: Option<String>,
    merge: Option<Merge>,
}

/// Merges a private render into one dotenv file in a running local guest.
///
/// The file and parent are bound through the verified guest init. The signed
/// receipt reports key names only. A non-regular file or a different observed
/// digest refuses before publishing.
///
/// # Errors
///
/// Refuses invalid paths or numeric IDs, unavailable private content, an
/// unverified guest, an unfamiliar owner, or a staged mutation that changes.
pub fn guest_dotenv_merge(system: &impl System, raw: &serde_json::Value) -> Result<Keys, Failure> {
    use zeroize::Zeroizing;
    if !at::objects(raw, &[&["content"], &["content", "blob"], &["merge"]]) {
        return Err(invalid("private content or merge"));
    }
    let (body, at) = at::take(raw)?;
    let at = at.ok_or_else(|| invalid("at is required"))?;
    let input: Input = parse(&body)?;
    if !bounded(&input.path)
        || input.uid == 0
        || input.gid == 0
        || input.uid == u32::MAX
        || input.gid == u32::MAX
        || input
            .from_sha256
            .as_ref()
            .is_some_and(|digest| !crate::DIGEST.is_match(digest))
    {
        return Err(invalid("guest dotenv merge"));
    }
    let refused = || {
        Failure::new(
            "dotenv.merge_failed",
            "the private guest dotenv could not be verified",
        )
    };
    let conflict = || {
        Failure::new(
            "owned_revision_conflict",
            "the observed guest dotenv changed",
        )
    };
    let render = Zeroizing::new(input.content.private_bytes(system)?);
    let render = std::str::from_utf8(&render).map_err(|_| refused())?;
    let guest = at.guest(system).map_err(|_| refused())?;
    let ids = guest
        .host_ids(Ids {
            uid: input.uid,
            gid: input.gid,
            mode: 0o640,
        })
        .map_err(|_| refused())?;
    let location = guest
        .place(system, &input.path, guest::EDIT_BOUND)
        .map_err(|_| refused())?
        .ok_or_else(refused)?;
    let observed = match location.entry {
        guest::Entry::Absent => None,
        guest::Entry::File(file) if file.uid == ids.uid && file.links == 1 => Some(file),
        _ => return Err(refused()),
    };
    let base = observed
        .as_ref()
        .map_or(&[][..], |file| file.bytes.as_slice());
    let base = std::str::from_utf8(base).map_err(|_| refused())?;
    let (wanted, keys) = merge(base, render, input.merge.as_ref());
    let wanted = Zeroizing::new(wanted);
    if wanted.len() > guest::EDIT_BOUND {
        return Err(refused());
    }
    if wanted.as_str() == base
        && observed
            .as_ref()
            .is_some_and(|file| file.gid == ids.gid && file.mode == ids.mode)
    {
        return Ok(keys);
    }
    if input.from_sha256.as_deref().is_some_and(|digest| {
        observed
            .as_ref()
            .is_none_or(|file| crate::sha256(&file.bytes) != digest)
    }) {
        return Err(conflict());
    }
    at.still(system, &guest).map_err(|_| refused())?;
    let acl = match guest::replace_entry(
        system,
        &location.folder,
        &location.leaf,
        wanted.as_bytes(),
        ids,
        observed.as_ref(),
        guest::EDIT_BOUND,
    )
    .map_err(|_| refused())?
    {
        guest::Swap::Conflict => return Err(conflict()),
        guest::Swap::Replaced(acl) => acl,
    };
    match guest::read_entry(system, &location.folder, &location.leaf, guest::EDIT_BOUND)
        .map_err(|_| refused())?
    {
        guest::Entry::File(file)
            if file.bytes == wanted.as_bytes()
                && (file.uid, file.gid, file.mode, file.links)
                    == (ids.uid, ids.gid, ids.mode, 1)
                && file.acl == acl => {}
        _ => return Err(refused()),
    }
    at.still(system, &guest).map_err(|_| refused())?;
    Ok(keys)
}
