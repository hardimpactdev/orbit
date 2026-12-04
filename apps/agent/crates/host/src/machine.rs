//! `machine.boot.read` and `machine.reboot`: the kernel boot id, and one reboot of this machine.
//!
//! The boot id is `/proc/sys/kernel/random/boot_id`. The reboot is bound to the step reference its order carries:
//! the order names the marker file, and the primitive writes that reference and the current boot id there, syncs
//! that file, then runs `/usr/bin/systemctl reboot`. The same reference does not reboot again. The journal does
//! not survive a reboot; the marker file does.

use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::fs;
use crate::{bounded, invalid, parse, strings, Failure, Ids, System};

/// The kernel's boot id (proc(5)). Part of the host, not a path from the order.
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
/// The reboot the host already requests, as a fixed argv.
const REBOOT: &[&str] = &["/usr/bin/systemctl", "reboot"];
/// How long the reboot command may take. `systemctl reboot` returns once the reboot is queued.
const REBOOT_SECONDS: u32 = 30;
/// The marker is the executor's own record: root-owned on a Node, mode `0600` here, with no name lookup.
const MARKER_MODE: u32 = 0o600;
/// `ELOOP`: an `O_NOFOLLOW` open met a link.
const LOOP: i32 = 40;

/// The kernel boot id `machine.boot.read` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BootId {
    /// The UUID from `/proc/sys/kernel/random/boot_id`, without its trailing newline.
    pub boot_id: String,
}

/// How `machine.reboot` ended. Neither variant is the Operation's success: a new boot id is a later
/// `machine.boot.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reboot {
    /// This call queued the reboot. `boot_id` is the boot the request was made in.
    Requested {
        /// The boot id written to the marker.
        boot_id: String,
    },
    /// The marker already held this step reference, so the reboot command did not run.
    AlreadyRequested {
        /// The boot id written when the reboot was requested.
        boot_id: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RebootInput {
    /// The absolute path of the marker file.
    marker: String,
}

struct Marker {
    step: String,
    boot_id: String,
}

/// Reads the kernel boot id. The order may omit input or send an empty object. Changes nothing.
///
/// # Errors
///
/// `host.input_invalid` for fields or another input shape, and `machine.boot_read_failed` when
/// `/proc/sys/kernel/random/boot_id` is missing, a link, or not one UUID line.
pub fn boot_read(system: &impl System, input: &serde_json::Value) -> Result<BootId, Failure> {
    if !input.is_null() && input.as_object().is_none_or(|fields| !fields.is_empty()) {
        return Err(invalid("input"));
    }
    Ok(BootId {
        boot_id: kernel_boot_id(system, "machine.boot_read_failed")?,
    })
}

/// The running kernel release reported by the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelRelease {
    /// The release string from procfs.
    pub release: String,
}

/// Reads the running kernel release as one bounded line.
///
/// # Errors
///
/// Rejects nonempty input and fails when the procfs release is unreadable or malformed.
pub fn kernel_read(system: &impl System, input: &serde_json::Value) -> Result<KernelRelease, Failure> {
    if input.as_object().is_none_or(|fields| !fields.is_empty()) {
        return Err(invalid("input"));
    }

    let failed = || Failure::new("machine.kernel_read_failed", "running kernel release unavailable");
    let file = File::options()
        .read(true)
        .custom_flags(fs::NOFOLLOW)
        .open(system.path("/proc/sys/kernel/osrelease"))
        .map_err(|_| failed())?;
    let mut bytes = Vec::new();
    file.take(257)
        .read_to_end(&mut bytes)
        .map_err(|_| failed())?;
    let release = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|line| line.strip_suffix('\n'))
        .filter(|release| {
            (1..=255).contains(&release.len()) && release.bytes().all(|byte| byte.is_ascii_graphic())
        })
        .ok_or_else(failed)?;

    Ok(KernelRelease {
        release: release.to_owned(),
    })
}

/// Requests one reboot, once for `step`. The input is `{"marker": "<absolute path>"}`. When the marker
/// already holds `step`, the reboot command does not run, and the receipt keeps the boot id already stored.
///
/// `step` is the stable identity the order carries, compared as text. The marker is two lines, that identity
/// and the current boot id, synced before `/usr/bin/systemctl reboot`. A failed write, sync, or read-back
/// removes a marker this call created and runs no command. A command that fails leaves the marker, so a
/// repeat of this identity does not reboot again.
///
/// # Errors
///
/// `host.input_invalid` for an input other than the marker path, a path that is not absolute in one spelling,
/// or a step reference that is not 1 to 128 characters of `[A-Za-z0-9._:-]`. `machine.reboot_failed` when the
/// boot id cannot be read, the marker cannot be written, synced, or read back, or the reboot command fails.
pub fn machine_reboot(
    system: &impl System,
    input: &serde_json::Value,
    step: &str,
) -> Result<Reboot, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let RebootInput { marker } = parse(input)?;
    if !step_ok(step) {
        return Err(invalid("step"));
    }
    if !bounded(&marker) {
        return Err(invalid("marker"));
    }
    let path = system.path(&marker);
    if let Some(held) = read_marker(&path)? {
        if held.step == step {
            return Ok(Reboot::AlreadyRequested {
                boot_id: held.boot_id,
            });
        }
    }
    let boot_id = kernel_boot_id(system, "machine.reboot_failed")?;
    let bytes = format!("{step}\n{boot_id}\n").into_bytes();
    store(system, &path, &bytes)?;
    if let Err(detail) = system.change(REBOOT_SECONDS, &strings(REBOOT)) {
        return Err(Failure::new("machine.reboot_failed", detail));
    }
    Ok(Reboot::Requested { boot_id })
}

fn kernel_boot_id(system: &impl System, code: &'static str) -> Result<String, Failure> {
    let failed = |detail: String| Failure::new(code, detail);
    let bytes = read_nofollow(&system.path(BOOT_ID))
        .map_err(|error| failed(format!("{BOOT_ID}: {error}")))?;
    parse_boot_id(&bytes).ok_or_else(|| failed(format!("{BOOT_ID} is not one boot id")))
}

/// The marker when it is a plain file in this primitive's shape. A missing path or a link is `Ok(None)`: a
/// link is replaced, never followed. Anything else, such as a folder, fails before a reboot.
fn read_marker(path: &Path) -> Result<Option<Marker>, Failure> {
    match read_nofollow(path) {
        Ok(bytes) => Ok(parse_marker(&bytes)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(LOOP) =>
        {
            Ok(None)
        }
        Err(error) => Err(Failure::new(
            "machine.reboot_failed",
            format!("marker: {error}"),
        )),
    }
}

/// Writes the marker under a new name, syncs the file and the folder that holds it, and reads it back.
/// A failure after the rename removes the new file so this step is not recorded, and the caller does not reboot.
fn store(system: &impl System, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let failed = |detail: String| Failure::new("machine.reboot_failed", detail);
    fs::write_new(
        path,
        bytes,
        Ids {
            uid: 0,
            gid: 0,
            mode: MARKER_MODE,
        },
    )
    .map_err(|error| failed(error.to_string()))?;
    if let Err(error) = sync_marker(system, path).and_then(|()| match read_nofollow(path) {
        Ok(held) if held == bytes => Ok(()),
        Ok(_) => Err("marker read-back differs".to_owned()),
        Err(error) => Err(error.to_string()),
    }) {
        let _ = std::fs::remove_file(path);
        return Err(failed(error));
    }
    Ok(())
}

/// Syncs the marker file, then the folder that holds its name, so both are durable before the reboot command.
fn sync_marker(system: &impl System, path: &Path) -> Result<(), String> {
    system.sync_dir(path).map_err(|error| error.to_string())?;
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Err("marker has no folder".to_owned());
    };
    system.sync_dir(parent).map_err(|error| error.to_string())
}

fn read_nofollow(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::options()
        .read(true)
        .custom_flags(fs::NOFOLLOW)
        .open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn parse_boot_id(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let id = text.strip_suffix('\n')?;
    boot_uuid(id).then(|| id.to_owned())
}

fn parse_marker(bytes: &[u8]) -> Option<Marker> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (step, rest) = text.split_once('\n')?;
    let boot_id = rest.strip_suffix('\n')?;
    if boot_id.contains('\n') || !step_ok(step) || !boot_uuid(boot_id) {
        return None;
    }
    Some(Marker {
        step: step.to_owned(),
        boot_id: boot_id.to_owned(),
    })
}

/// The step reference an order carries: 1 to 128 characters of `[A-Za-z0-9._:-]`.
fn step_ok(step: &str) -> bool {
    !step.is_empty()
        && step.len() <= 128
        && step
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

/// The boot id's one spelling: 8-4-4-4-12 lowercase hex.
fn boot_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() || byte.is_ascii_uppercase() {
            return false;
        }
    }
    true
}
