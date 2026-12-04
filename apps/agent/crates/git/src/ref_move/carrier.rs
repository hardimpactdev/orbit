use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::{invalid, query_value, Failure, NodeSystem, INCUS, KILL, TIMEOUT};

use super::{branch, object_id, RenameRequest};

const CODE: &str = "git.checkout_refused";
const HASH: &str = "/usr/bin/sha256sum";
const MODE: &str = "git-guarded-branch-rename";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuardedRename {
    source: String,
    expected_commit: String,
    transaction: String,
    instance_uuid: String,
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub(crate) fn invoke(
    system: &NodeSystem,
    tree: &Path,
    destination: &str,
    intent: &GuardedRename,
) -> Result<crate::checkout::CheckedOut, Failure> {
    let source = &intent.source;
    let oid = &intent.expected_commit;
    let sequence = &intent.transaction;
    for name in [source, destination] {
        branch(name).map_err(|_| invalid("invalid guarded rename branch name"))?;
    }
    if source == destination
        || !object_id(oid)
        || !transaction_id(sequence)
        || !transaction_id(&intent.instance_uuid)
    {
        return Err(invalid("invalid guarded rename identity"));
    }
    let tree_text = tree
        .to_str()
        .ok_or_else(|| invalid("invalid rename worktree"))?;
    let request = serde_json::to_string(&RenameRequest {
        tree: tree_text,
        sequence,
        source,
        destination,
        oid,
    })
    .map_err(|_| invalid("could not encode guarded rename input"))?;
    if request.len() > 4096 {
        return Err(invalid("guarded rename input is too large"));
    }

    let guest = system
        .guest
        .as_ref()
        .ok_or_else(|| invalid("guarded rename needs a guest account"))?;
    let home = system.home()?;
    let env = format!("HOME={}", home.display());
    let source_file =
        std::env::current_exe().map_err(|_| carrier_error("could not locate executor binary"))?;
    let source_file = source_file
        .to_str()
        .ok_or_else(|| carrier_error("invalid executor binary path"))?;
    let checksum = executable_digest(source_file)?;
    let device = format!("git-guarded-{sequence}");
    let target = format!("/run/{device}");
    let instance = format!(
        "/1.0/instances/{}?project={}",
        guest.name,
        query_value(&guest.project)
    );

    let timed = || {
        system
            .until(Instant::now() + Duration::from_secs(40))
            .capped(1024 * 1024)
    };
    let bind = system
        .guest_bind
        .ok_or_else(|| carrier_error("guarded rename helper is unavailable"))?;
    let disk = json!({"type": "disk", "path": target, "readonly": "true", "source": source_file});
    let config = |present| {
        let mut order = json!({
            "project": guest.project, "instance": guest.name, "device": device, "timeout_ms": 40000,
            "state": if present { "present" } else { "absent" },
        });
        if present {
            order["config"] = disk.clone();
        }
        bind(
            &order,
            &json!({"config": disk, "uuid": intent.instance_uuid}),
        )
    };
    let inspect = || -> Result<bool, Failure> {
        let argv = [INCUS, "query", &instance]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let output = timed().exec(&argv, &[], &[])?;
        if output.code != Some(0) {
            return Err(carrier_error("could not inspect guarded rename guest"));
        }
        let data: Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| carrier_error("invalid guarded rename guest configuration"))?;
        if data
            .pointer("/config/volatile.uuid")
            .and_then(Value::as_str)
            != Some(intent.instance_uuid.as_str())
            || data.get("name").and_then(Value::as_str) != Some(guest.name.as_str())
        {
            return Err(carrier_error("guarded rename guest identity changed"));
        }
        let devices = data
            .get("devices")
            .and_then(Value::as_object)
            .ok_or_else(|| carrier_error("could not read guarded rename guest devices"))?;
        let effective = data
            .get("expanded_devices")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                carrier_error("could not read effective guarded rename guest devices")
            })?;
        mount_present(
            devices.get(&device),
            effective.get(&device),
            source_file,
            &target,
        )
    };
    let already_present = inspect()?;
    let invocation = (|| {
        if !already_present {
            config(true)?;
            if !inspect()? {
                return Err(carrier_error(
                    "guarded rename helper device did not read back",
                ));
            }
        }
        let guest_run = |args: &[&str]| {
            timed().in_instance(
                guest,
                Path::new("/"),
                [env.as_str(), TIMEOUT, KILL, "30"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .map(str::to_owned)
                    .collect(),
            )
        };
        let digest = guest_run(&[HASH, "--", &target])?;
        let expected = format!("{checksum}  {target}\n");
        if digest.code != Some(0) || digest.stdout != expected.as_bytes() {
            return Err(carrier_error(
                "guarded rename mounted binary did not verify",
            ));
        }
        if !inspect()? {
            return Err(carrier_error("guarded rename helper device disappeared"));
        }
        let execution = guest_run(&[&target, "execute", MODE, &request])?;
        match (execution.code, execution.stdout.as_slice()) {
            (Some(0), b"1\n") => Ok(1),
            (Some(0), b"0\n") => Ok(0),
            _ => Err(carrier_error(
                "guarded rename helper refused or could not settle",
            )),
        }
    })();
    // Attachment can take effect even if the client loses its reply. Inspect and
    // remove only the device which matches the expected read-only bind.
    if inspect()? {
        let removal = config(false);
        if inspect()? {
            removal?;
            return Err(carrier_error("could not detach guarded rename helper"));
        }
    }
    clear_mountpoint(&timed(), guest, &device, &target)?;
    if inspect()? {
        return Err(carrier_error(
            "guarded rename helper was mounted again during cleanup",
        ));
    }
    invocation.map(|changes| crate::checkout::CheckedOut {
        branch: Some(destination.to_owned()),
        head: Some(oid.to_owned()),
        changes,
    })
}

// Incus leaves an empty, mode-0000 file behind when it unmounts a file disk.
fn clear_mountpoint(
    system: &NodeSystem,
    guest: &crate::Guest,
    name: &str,
    target: &str,
) -> Result<(), Failure> {
    let run = |args: &[&str]| {
        let argv = [
            INCUS,
            "--project",
            &guest.project,
            "exec",
            "--disable-stdin",
            "--cwd",
            "/",
            &guest.name,
            "--",
            TIMEOUT,
            KILL,
            "10",
            super::super::FIND,
        ]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
        system.exec(&argv, &[], &[])
    };
    let locate = || run(&["/run", "-maxdepth", "1", "-name", name, "-print", "-quit"]);
    let found = locate()?;
    if found.code != Some(0) {
        return Err(carrier_error("could not inspect guarded rename mountpoint"));
    }
    if found.stdout.is_empty() {
        return Ok(());
    }
    if found.stdout != format!("{target}\n").as_bytes() {
        return Err(carrier_error("unexpected guarded rename mountpoint"));
    }
    let removed = run(&[
        target,
        "-maxdepth",
        "0",
        "-type",
        "f",
        "-uid",
        "0",
        "-perm",
        "0000",
        "-size",
        "0c",
        "-delete",
    ])?;
    let found = locate()?;
    if removed.code != Some(0) || found.code != Some(0) || !found.stdout.is_empty() {
        return Err(carrier_error(
            "could not remove empty guarded rename mountpoint",
        ));
    }
    Ok(())
}

fn carrier_error(detail: &'static str) -> Failure {
    Failure::new(CODE, detail)
}

fn executable_digest(source: &str) -> Result<String, Failure> {
    let read = || -> io::Result<String> {
        let mut executable = std::fs::File::open(source)?;
        let metadata = executable.metadata()?;
        let running = std::fs::metadata("/proc/self/exe")?;
        if !metadata.is_file()
            || metadata.uid() != 0
            || metadata.mode() & 0o022 != 0
            || metadata.dev() != running.dev()
            || metadata.ino() != running.ino()
        {
            return Err(io::Error::other("could not verify the deployed executor"));
        }
        let mut hash = Sha256::new();
        io::copy(&mut executable, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()))
    };
    read().map_err(|_| carrier_error("could not verify the deployed executor"))
}

fn transaction_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

fn mount_present(
    local: Option<&Value>,
    effective: Option<&Value>,
    source: &str,
    target: &str,
) -> Result<bool, Failure> {
    let expected = |device: &Value| {
        device.as_object().is_some_and(|fields| {
            fields.len() == 4
                && fields.get("type").and_then(Value::as_str) == Some("disk")
                && fields.get("source").and_then(Value::as_str) == Some(source)
                && fields.get("path").and_then(Value::as_str) == Some(target)
                && fields.get("readonly").and_then(Value::as_str) == Some("true")
        })
    };
    match (local, effective) {
        (None, None) => Ok(false),
        (Some(local), Some(effective)) if expected(local) && expected(effective) => Ok(true),
        _ => Err(carrier_error(
            "guarded rename device name is already in use",
        )),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{mount_present, transaction_id};

    #[test]
    fn rejects_foreign_and_inherited_mounts() {
        let local = json!({"type": "disk", "path": "/run/helper", "readonly": "true", "source": "/bin/helper"});
        let different = json!({"type": "disk", "path": "/run/helper", "source": "/bin/helper"});
        assert_eq!(
            mount_present(None, None, "/bin/helper", "/run/helper"),
            Ok(false)
        );
        assert_eq!(
            mount_present(Some(&local), Some(&local), "/bin/helper", "/run/helper"),
            Ok(true)
        );
        assert!(mount_present(None, Some(&local), "/bin/helper", "/run/helper").is_err());
        assert!(
            mount_present(Some(&local), Some(&different), "/bin/helper", "/run/helper").is_err()
        );
        assert!(
            mount_present(Some(&local), Some(&local), "/bin/different", "/run/helper").is_err()
        );
    }

    #[test]
    fn transaction_identity_fits_the_device_name_and_target() {
        assert!(transaction_id("30902457-1640-4b2c-8de7-c2e8ec20fc36"));
        assert!(!transaction_id("../30902457-1640-4b2c-8de7-c2e8ec20fc"));
        assert!(!transaction_id("30902457-1640-4B2C-8de7-c2e8ec20fc36"));
    }
}
