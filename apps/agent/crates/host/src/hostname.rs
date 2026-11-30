//! `hostname.ensure`: the host name of the machine the executor runs on, as the kernel holds it (`sethostname`) and as
//! `/etc/hostname` holds it for the next boot. Only the name comes from the order; `/etc/hostname` is part of the host, not
//! of Orbit. It runs no command.
//!
//! With `at`, the host name of one running Incus instance on the Node: its `/etc/hostname` through `incus file` alone, and
//! its kernel name in the UTS namespace of the instance's init, which a thread of its own joins with `setns`. The pid comes
//! from the Incus API's `/1.0/instances/<name>/state`, as `http.probe` with `at` enters the network namespace.

use serde::Deserialize;

use crate::at::{At, Held, Kind};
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

/// The time limit of the state query.
const QUERY_SECONDS: u32 = 10;

/// [`hostname_ensure`] inside the instance: `/etc/hostname` read with `incus file pull --archive` and written with `incus
/// file push`, keeping an existing file's owner and mode (a new one is `0:0 0644`), and the kernel name in the init's UTS
/// namespace; each only where it differs, both read back, and the init's pid read again after: a pid that changed fails.
///
/// The same codes as on the Node; an instance that does not run, or whose state does not read, is `hostname.ensure_failed`
/// before any change.
fn inside(system: &impl System, at: &At, hostname: &str) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("hostname.ensure_failed", detail);
    let pid = init_pid(system, at).map_err(failed)?;
    let wanted = format!("{hostname}\n");
    let digest = crate::sha256(wanted.as_bytes());
    let held = held_in(system, at)?;
    let kernel = system.uts_hostname(pid, None).map_err(failed)?;
    let mut changes = 0;
    if held.as_ref().map(|held| held.sha256.as_str()) != Some(digest.as_str()) {
        let (uid, gid, mode) = held.map_or((0, 0, 0o644), |held| (held.uid, held.gid, held.mode & 0o7777));
        at.push(system, FILE, wanted.as_bytes(), uid, gid, mode).map_err(failed)?;
        changes += 1;
    }
    if kernel != hostname {
        system.uts_hostname(pid, Some(hostname)).map_err(failed)?;
        changes += 1;
    }
    let file_back = held_in(system, at)?.map(|held| held.sha256);
    let kernel_back = system.uts_hostname(pid, None).map_err(failed)?;
    if init_pid(system, at).map_err(failed)? != pid {
        return Err(failed("the instance's init changed during the ensure".to_owned()));
    }
    if file_back.as_deref() != Some(digest.as_str()) || kernel_back != hostname {
        return Err(Failure::new("hostname.not_converged", "the host name read back differs"));
    }
    Ok(changes)
}

/// The instance's `/etc/hostname`, `None` when nothing is there; a link or a folder refuses.
fn held_in(system: &impl System, at: &At) -> Result<Option<Held>, Failure> {
    match at.kind(system, FILE).map_err(|detail| Failure::new("hostname.ensure_failed", detail))? {
        None => Ok(None),
        Some(Kind::File) => at.held(system, FILE).map_err(|detail| Failure::new("hostname.ensure_failed", detail)),
        Some(kind) => Err(Failure::new("hostname.state_ambiguous", format!("{FILE} is a {kind:?}, not a plain file"))),
    }
}

/// The pid of the running instance's init, from `incus query` of its state.
pub(crate) fn init_pid(system: &impl System, at: &At) -> Result<u32, String> {
    let answer = system.run(QUERY_SECONDS, &at.state())?;
    at.running(&answer)?;
    let state: serde_json::Value = serde_json::from_str(&answer).map_err(|error| error.to_string())?;
    state.get("pid").and_then(serde_json::Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 1).ok_or_else(|| "the state holds no init pid".to_owned())
}
