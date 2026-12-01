//! `hostname.ensure`: the host name of the machine the executor runs on, as the kernel holds it (`sethostname`) and as
//! `/etc/hostname` holds it for the next boot. Only the name comes from the order; `/etc/hostname` is part of the host, not
//! of Orbit. It runs no command.
//!
//! With `at`, the host name of one verified local container ([`At::guest`]): its `/etc/hostname` through the descriptor of
//! its init's root, and its kernel name in the UTS namespace of that init, which a thread of its own joins with `setns`. The
//! pid comes from the Incus API's `/1.0/instances/<name>/state`, as `http.probe` with `at` enters the network namespace.

use serde::Deserialize;

use crate::at::At;
use crate::guest::{Found, Plain};
use crate::fs;
use crate::{parse, Failure, Ids, System};

/// The file the boot reads the host name from (hostname(5)): part of the host, not of Orbit.
const FILE: &str = "/etc/hostname";

/// The longest name the kernel holds (`HOST_NAME_MAX`).
const MAX: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    hostname: String,
}

/// Sets the kernel's host name and `/etc/hostname` to the order's name, each only where it differs, reads both back, and
/// answers how many of the two changed. The name must be an RFC 1123 host name in lower case of at most 64 bytes.
/// Any input but exactly `{"hostname": name}` refuses `host.input_invalid`. `/etc/hostname` that is a link or anything but a
/// plain file refuses `hostname.state_ambiguous` before any change. A new `/etc/hostname` is `0:0 0644`, with no name lookup;
/// an existing one keeps its owner and mode. A written file's folder is synced before the answer, so the rename is durable. A write that fails answers
/// `hostname.ensure_failed`, and a read-back that differs `hostname.not_converged`; a retry changes only what still differs.
///
/// # Errors
///
/// A [`Failure`] with the code for the Gateway.
pub fn hostname_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !input.is_object() {
        return Err(Failure::new("host.input_invalid", "input is not an object"));
    }
    let (input, at) = crate::at::take(input)?;
    let Input { hostname } = parse(&input)?;
    if !valid(&hostname) {
        return Err(Failure::new("host.input_invalid", "hostname is not an RFC 1123 host name in lower case"));
    }
    if let Some(at) = at {
        return inside(system, &at, &hostname);
    }
    let path = system.path(FILE);
    let wanted = format!("{hostname}\n");
    let held = read_file(&path)?;
    let kernel = system.hostname().map_err(|detail| Failure::new("hostname.ensure_failed", detail))?;
    let mut changes = 0;
    if held.as_ref().map(|(content, _)| content.as_slice()) != Some(wanted.as_bytes()) {
        let ids = held.map_or_else(
            || {
                let (uid, gid) = system.root_ids();
                Ids { uid, gid, mode: 0o644 }
            },
            |(_, ids)| ids,
        );
        let parent = path.parent().unwrap_or_else(|| std::path::Path::new("/"));
        fs::replace(&path, wanted.as_bytes(), ids)
            .and_then(|()| system.sync_dir(parent))
            .map_err(|error| Failure::new("hostname.ensure_failed", format!("{}: {error}", path.display())))?;
        changes += 1;
    }
    if kernel != hostname {
        system.set_hostname(&hostname).map_err(|detail| Failure::new("hostname.ensure_failed", detail))?;
        changes += 1;
    }
    let file_back = read_file(&path)?.map(|(content, _)| content);
    let kernel_back = system.hostname().map_err(|detail| Failure::new("hostname.ensure_failed", detail))?;
    if file_back.as_deref() != Some(wanted.as_bytes()) || kernel_back != hostname {
        return Err(Failure::new("hostname.not_converged", "the host name read back differs"));
    }
    Ok(changes)
}

/// `/etc/hostname` with its owner and mode, `None` when nothing is there; a link or anything but a plain file refuses.
fn read_file(path: &std::path::Path) -> Result<Option<(Vec<u8>, Ids)>, Failure> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Failure::new("hostname.ensure_failed", format!("{}: {error}", path.display()))),
        Ok(meta) if !meta.file_type().is_file() => return Err(Failure::new("hostname.state_ambiguous", format!("{} is not a plain file", path.display()))),
        Ok(_) => {}
    }
    fs::read(path).map_err(|error| Failure::new("hostname.state_ambiguous", format!("{}: {error}", path.display())))
}

/// An RFC 1123 host name in its one spelling: dot-separated labels of 1 to 63 lower-case letters, digits and inner hyphens,
/// at most 64 bytes in all, with no trailing dot.
pub(crate) fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// The most bytes `/etc/hostname` inside an instance may hold.
const HELD_BOUND: usize = 256;

/// [`hostname_ensure`] inside a verified local container ([`At::guest`]): `/etc/hostname` through the descriptor of `/etc`,
/// opened from the init's root with no link on the way and no mount crossed, and the kernel name in the init's UTS namespace,
/// whose descriptor is pinned at the verification through the init's `/proc` folder and never reopened by its pid; each
/// changed only where it differs, both read back. Before each write the init's pid reads again unchanged, the pinned process
/// is still in the payload cgroup, and the namespace is not the executor's own; the same checks run again after.
///
/// The entry is read with [`crate::guest::read_plain`]: absent, or a regular file of at most 256 bytes; a link, folder,
/// device or FIFO refuses `hostname.state_ambiguous` before any change. A changed file is written to a new entry in `/etc`,
/// made with `O_CREAT | O_EXCL | O_NOFOLLOW`, its owner and mode set on its descriptor (those of the old file, or of `/etc`
/// and `0644` when new) and synced, then renamed over `hostname` in that same folder, which is synced too. Only that entry is
/// replaced: another hard link of the old file, or what a link there pointed to, is never written. The read-back opens the
/// entry again and checks its bytes, owner and mode.
///
/// The same codes as on the Node; a machine that is not such a container is `hostname.ensure_failed` before any change.
fn inside(system: &impl System, at: &At, hostname: &str) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("hostname.ensure_failed", detail);
    let (folder, name) = crate::guest::split(FILE).ok_or_else(|| failed(FILE.to_owned()))?;
    let guest = at.guest(system).map_err(failed)?;
    let etc = guest.folder(folder).map_err(failed)?.ok_or_else(|| failed(format!("{folder} is missing")))?;
    let wanted = format!("{hostname}\n");
    let held = held_in(&etc, name)?;
    // Every read and write of the kernel name goes through the namespace pinned at the verification, never the pid number.
    let kernel = system.uts_hostname(guest.uts(), None).map_err(failed)?;
    let (uid, gid, mode) = if let Some(held) = &held {
        (held.uid, held.gid, held.mode)
    } else {
        let owner = rustix::fs::fstat(&etc).map_err(|error| failed(format!("{folder}: {error}")))?;
        (owner.st_uid, owner.st_gid, 0o644)
    };
    let goal = Plain { bytes: wanted.clone().into_bytes(), uid, gid, mode };
    let mut changes = 0;
    // Before each write: the init is still the verified one, in the payload cgroup, and its namespace is not the executor's.
    let ready = || -> Result<(), Failure> {
        at.still(system, &guest).map_err(failed)?;
        crate::guest::foreign_uts(&guest.uts(), &system.path("/proc/self/ns/uts")).map_err(failed)
    };
    if held.as_ref().map(|held| held.bytes.as_slice()) != Some(wanted.as_bytes()) {
        ready()?;
        let temporary = crate::guest::temporary(name);
        crate::guest::stage(system, &etc, &temporary, wanted.as_bytes(), Ids { uid, gid, mode }, None).map_err(failed)?;
        if let Err(error) = rustix::fs::renameat(&etc, temporary.as_str(), &etc, name) {
            let _ = rustix::fs::unlinkat(&etc, temporary.as_str(), rustix::fs::AtFlags::empty());
            return Err(failed(format!("rename: {error}")));
        }
        crate::guest::sync(&etc).map_err(failed)?;
        changes += 1;
    }
    if kernel != hostname {
        ready()?;
        system.uts_hostname(guest.uts(), Some(hostname)).map_err(failed)?;
        changes += 1;
    }
    let file_back = held_in(&etc, name)?;
    let kernel_back = system.uts_hostname(guest.uts(), None).map_err(failed)?;
    at.still(system, &guest).map_err(failed)?;
    if file_back.as_ref() != Some(&goal) || kernel_back != hostname {
        return Err(Failure::new("hostname.not_converged", "the host name read back differs"));
    }
    Ok(changes)
}

/// The container's `/etc/hostname` in the folder `etc`, `None` when nothing is there; anything but a plain file of at most
/// 256 bytes refuses before any change.
fn held_in(etc: &std::os::fd::OwnedFd, name: &str) -> Result<Option<Plain>, Failure> {
    let ambiguous = |detail: String| Failure::new("hostname.state_ambiguous", detail);
    match crate::guest::read_plain(etc, name, HELD_BOUND).map_err(ambiguous)? {
        Found::Absent => Ok(None),
        Found::Plain(plain) => Ok(Some(plain)),
        Found::Other(kind) => Err(ambiguous(format!("{FILE} is a {kind}, not a plain file"))),
    }
}
