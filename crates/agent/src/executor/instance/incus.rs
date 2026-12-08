//! The node's Incus for the Instance actions, through `orbit-incus` (the REST API over its socket) and `orbit-host` (files
//! inside a container). Errors carry the primitive's code and its detail, which names paths and never content.

use std::time::{Duration, Instant};

use orbit_incus::{Inner, InstanceRead, Session};
use serde_json::{Value, json};

/// An `orbit-incus` failure as an action error.
pub fn incus_error(failure: orbit_incus::Failure) -> String {
    format!("{}: {}", failure.code, failure.detail)
}

/// An `orbit-host` failure as an action error.
pub fn host_error(failure: orbit_host::Failure) -> String {
    format!("{}: {}", failure.code, failure.detail)
}

/// The node's own Incus.
fn node() -> Result<Inner, String> {
    Inner::node(None).map_err(incus_error)
}

fn after(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

/// The container as Incus holds it: status, own configuration and snapshots; `None` when it is not there.
pub fn instance(project: &str, name: &str) -> Result<Option<Present>, String> {
    let read = orbit_incus::instance_read(&json!({
        "project": project, "name": name, "timeout_seconds": 30,
    }))
    .map_err(incus_error)?;
    Ok(match read {
        InstanceRead::Present {
            status,
            config,
            snapshots,
            ..
        } => Some(Present {
            status,
            config,
            snapshots: snapshots.into_iter().map(|s| s.name).collect(),
        }),
        _ => None,
    })
}

/// What [`instance`] answers of a container that is there.
#[derive(Debug)]
pub struct Present {
    pub status: String,
    pub config: std::collections::BTreeMap<String, String>,
    pub snapshots: Vec<String>,
}

/// Whether the container is there.
pub fn exists(project: &str, name: &str) -> Result<bool, String> {
    instance(project, name).map(|found| found.is_some())
}

/// The container as Incus holds it, with its expanded configuration and devices: `status`, `config` (`volatile.*` keys
/// included), `expanded_devices`; `None` when it is not there.
pub fn read(project: &str, name: &str) -> Result<Option<Value>, String> {
    let read = orbit_incus::instance_read(&json!({
        "project": project, "name": name, "timeout_seconds": 30, "devices": true,
    }))
    .map_err(incus_error)?;
    let read = serde_json::to_value(read).map_err(|e| e.to_string())?;
    Ok((read["state"] == "present").then_some(read))
}

/// Runs the `incus` command under `timeout <secs>` and answers its standard output. Only for what `orbit-incus` has no
/// primitive for: `export`, `import` and the resume of a frozen container. Errors name the program and its verb with
/// the tail of its standard error; other arguments stay out of them.
pub fn command(secs: u64, argv: &[&str]) -> Result<String, String> {
    let label = match argv {
        [program, verb, ..] if !verb.starts_with('-') => format!("{program} {verb}"),
        [program, ..] => (*program).to_owned(),
        [] => return Err("no command".into()),
    };
    let out = std::process::Command::new("timeout")
        .arg("--kill-after=10")
        .arg(secs.to_string())
        .args(argv)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{label}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    if out.status.code() == Some(124) {
        return Err(format!("{label} did not finish within {secs}s"));
    }
    Err(format!(
        "{label} exited with {}: {}",
        out.status,
        tail(&String::from_utf8_lossy(&out.stderr), 5)
    ))
}

/// Runs `argv` in the container as root within `secs` and answers its standard output. A command that exits other than 0
/// fails with the tail of its standard error; its arguments, which may carry a step's command, stay out of the error.
pub fn exec(project: &str, name: &str, secs: u64, argv: &[&str]) -> Result<String, String> {
    exec_in(project, name, secs, &Session::default(), argv)
}

/// [`exec`] in `session`'s folder with its environment.
pub fn exec_in(
    project: &str,
    name: &str,
    secs: u64,
    session: &Session<'_>,
    argv: &[&str],
) -> Result<String, String> {
    let label = argv.first().copied().unwrap_or("exec");
    let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    let done = node()?
        .exec_as(project, name, &argv, session, after(secs))
        .map_err(|f| {
            if f.code == "incus.operation_timeout" {
                format!("{label} did not finish within {secs}s")
            } else {
                format!("{label}: {}", incus_error(f))
            }
        })?;
    if done.code == 0 {
        return Ok(String::from_utf8_lossy(&done.stdout).into_owned());
    }
    Err(format!(
        "{label} exited with {}: {}",
        done.code,
        tail(&String::from_utf8_lossy(&done.stderr), 5)
    ))
}

fn with_socket(mut order: Value, socket: Option<&str>) -> Value {
    if let Some(socket) = socket {
        order["socket"] = json!(socket);
    }
    order
}

/// `eth0` of the container as Incus expands it (its own, or else its profile's).
fn nic(socket: Option<&str>, project: &str, name: &str) -> Result<Value, String> {
    let read = orbit_incus::instance_read(&with_socket(
        json!({"project": project, "name": name, "timeout_seconds": 30, "devices": true}),
        socket,
    ))
    .map_err(incus_error)?;
    let read = serde_json::to_value(read).map_err(|e| e.to_string())?;
    if read["state"] != "present" {
        return Err(format!("container {name} not found"));
    }
    Ok(read["expanded_devices"]["eth0"].clone())
}

/// Reserves `ip` on the container's `eth0` (Orbit pins each container's address on its NIC): the bridge then gives the
/// container that address on every boot, also after its lease ran out, so Caddy's upstream stays its own. Merges into
/// the NIC as Incus expands it, so its network and ACLs stay, whether `eth0` is the container's own or its profile's. A
/// running container takes it at once. Answers the other address when `eth0` already reserves one, and changes nothing
/// then.
pub fn pin_address(
    socket: Option<&str>,
    project: &str,
    name: &str,
    ip: &str,
) -> Result<Option<String>, String> {
    let eth0 = nic(socket, project, name)?;
    match eth0["ipv4.address"].as_str() {
        Some(pinned) if pinned == ip => Ok(None),
        Some(other) => Ok(Some(other.to_owned())),
        None => {
            let order = with_socket(
                json!({
                    "project": project, "instance": name, "device": "eth0", "state": "present", "merge": true,
                    "timeout_ms": 60_000, "config": {"type": "nic", "ipv4.address": ip},
                }),
                socket,
            );
            orbit_incus::device_ensure(&order).map_err(incus_error)?;
            Ok(None)
        }
    }
}

/// Drops the address the container's `eth0` reserves, keeping every other key: a container imported from another node
/// reserves an address of that node's bridge. Only the container's own `eth0` reserves one ([`pin_address`] makes it
/// its own), so it is written back as Incus expands it, without the address. A repeat changes nothing.
pub fn unpin_address(socket: Option<&str>, project: &str, name: &str) -> Result<(), String> {
    let eth0 = nic(socket, project, name)?;
    let Some(nic) = eth0
        .as_object()
        .filter(|nic| nic.contains_key("ipv4.address"))
    else {
        return Ok(());
    };
    let mut config = nic.clone();
    config.remove("ipv4.address");
    let order = with_socket(
        json!({
            "project": project, "instance": name, "device": "eth0", "state": "present",
            "timeout_ms": 60_000, "config": config,
        }),
        socket,
    );
    orbit_incus::device_ensure(&order)
        .map(drop)
        .map_err(incus_error)
}

/// The container's IPv4 address on `eth0`, or `None` while it has none.
pub fn address(project: &str, name: &str) -> Result<Option<String>, String> {
    node()?
        .address(project, name, "eth0", after(30))
        .map_err(incus_error)
}

/// The bridge's own IPv4 address, without its prefix length.
pub fn bridge_address(bridge: &str) -> Result<Option<String>, String> {
    Ok(node()?
        .network_address(bridge, after(30))
        .map_err(incus_error)?
        .and_then(|cidr| cidr.split('/').next().map(str::to_owned)))
}

/// Writes `content` to `path` in the container with that numeric owner and mode, making missing parent folders (root,
/// `0755`) first. A file that already holds all three changes nothing.
pub fn push_file(
    project: &str,
    name: &str,
    path: &str,
    uid: u32,
    gid: u32,
    mode: &str,
    content: &[u8],
) -> Result<(), String> {
    push_file_changed(project, name, path, uid, gid, mode, content).map(drop)
}

/// As [`push_file`], answering whether the file or its metadata changed.
pub fn push_file_changed(
    project: &str,
    name: &str,
    path: &str,
    uid: u32,
    gid: u32,
    mode: &str,
    content: &[u8],
) -> Result<bool, String> {
    let at = json!({"instance": {"project": project, "name": name}});
    let mut system = orbit_host::NodeSystem::new();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // The first folder below `/` is always there (`/etc`, `/var`, `/srv`, `/tmp`).
    for depth in 2..parts.len() {
        let folder = format!("/{}", parts[..depth].join("/"));
        orbit_host::file_ensure(
            &system,
            &json!({"state": "directory", "at": at, "path": folder,
                "owner": {"uid": 0, "gid": 0, "mode": "0755"}}),
        )
        .map_err(host_error)?;
    }
    let blob = system.blob(content.to_vec());
    orbit_host::file_ensure(
        &system,
        &json!({"state": "file", "at": at, "path": path, "content": blob,
            "owner": {"uid": uid, "gid": gid, "mode": mode}}),
    )
    .map(|changes| changes > 0)
    .map_err(host_error)
}

/// Copies the node's plain file `source` to `path` in the container with that numeric owner and mode.
pub fn push_node_file(
    project: &str,
    name: &str,
    source: &str,
    path: &str,
    owner: (u32, u32, &str),
) -> Result<(), String> {
    let (uid, gid, mode) = owner;
    orbit_host::file_ensure(
        &orbit_host::NodeSystem::new(),
        &json!({"state": "file", "at": {"instance": {"project": project, "name": name}}, "path": path,
            "content": {"node_file": source}, "owner": {"uid": uid, "gid": gid, "mode": mode}}),
    )
    .map(drop)
    .map_err(host_error)
}

/// Removes `path` in the container; a path that is not there changes nothing.
pub fn remove_file(project: &str, name: &str, path: &str) -> Result<(), String> {
    orbit_host::file_ensure(
        &orbit_host::NodeSystem::new(),
        &json!({"state": "absent", "at": {"instance": {"project": project, "name": name}}, "path": path}),
    )
    .map(drop)
    .map_err(host_error)
}

/// The systemd unit path masked inside every Instance container so services ordered after
/// `network-online.target` do not wait for DHCP DNS that `raw.dnsmasq=port=0` intentionally omits
/// (Orbit's `InstanceImage::WaitOnlineUnit` and `instance.prepare`).
pub const WAIT_ONLINE_UNIT_PATH: &str = "/etc/systemd/system/systemd-networkd-wait-online.service";

fn mask_wait_online_argv(project: &str, name: &str) -> [String; 10] {
    [
        "incus".to_owned(),
        "--project".to_owned(),
        project.to_owned(),
        "file".to_owned(),
        "create".to_owned(),
        "--create-dirs".to_owned(),
        "--type=symlink".to_owned(),
        "--force".to_owned(),
        format!("{name}{WAIT_ONLINE_UNIT_PATH}"),
        "/dev/null".to_owned(),
    ]
}

/// Masks `systemd-networkd-wait-online.service` inside `name` by linking it to `/dev/null`.
/// Works on both stopped and running containers (ported from Orbit's `instance.prepare` and
/// `instance-container-phase.yml`).
pub fn mask_wait_online(project: &str, name: &str) -> Result<(), String> {
    let argv = mask_wait_online_argv(project, name);
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    command(30, &refs).map(drop)
}

/// Whether `systemd-networkd-wait-online.service` inside `name` is already masked to `/dev/null`.
fn is_wait_online_masked(project: &str, name: &str, running: bool) -> Result<bool, String> {
    if running {
        return Ok(exec(
            project,
            name,
            15,
            &["readlink", "--", WAIT_ONLINE_UNIT_PATH],
        )
        .ok()
        .is_some_and(|target| target.trim() == "/dev/null"));
    }
    let read = orbit_host::file_read(
        &orbit_host::NodeSystem::new(),
        &json!({
            "at": {"instance": {"project": project, "name": name}},
            "path": WAIT_ONLINE_UNIT_PATH,
        }),
    )
    .map_err(host_error)?;
    let doc = serde_json::to_value(read).map_err(|e| e.to_string())?;
    if doc["state"] != "present" || doc["type"] != "symlink" {
        return Ok(false);
    }
    let query =
        format!("/1.0/instances/{name}/files?project={project}&path={WAIT_ONLINE_UNIT_PATH}");
    Ok(command(15, &["incus", "query", "--raw", &query])
        .ok()
        .is_some_and(|target| target.trim() == "/dev/null"))
}

/// Ensures `systemd-networkd-wait-online.service` inside `name` is masked to `/dev/null`.
/// Answers whether the mask was written.
pub fn ensure_wait_online_masked(project: &str, name: &str, running: bool) -> Result<bool, String> {
    if is_wait_online_masked(project, name, running)? {
        return Ok(false);
    }
    mask_wait_online(project, name)?;
    Ok(true)
}

/// A plain file of the container: its numeric owner, group and mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    pub mode: String,
}

/// The bytes and owner of a plain file in the container, `None` when nothing is at the path. A folder or a link fails.
pub fn pull_file(
    project: &str,
    name: &str,
    path: &str,
) -> Result<Option<(Vec<u8>, Owner)>, String> {
    // `file.read` answers at most 32 KiB per range, each with the whole file's digest: the ranges join while it holds.
    const RANGE: u64 = 32 * 1024;
    let system = orbit_host::NodeSystem::new();
    let mut bytes = Vec::new();
    let mut digest: Option<String> = None;
    loop {
        let read = orbit_host::file_read(
            &system,
            &json!({"at": {"instance": {"project": project, "name": name}}, "path": path,
                "content": {"offset": bytes.len(), "length": RANGE}}),
        )
        .map_err(host_error)?;
        let read = serde_json::to_value(read).map_err(|e| e.to_string())?;
        if read["state"] == "absent" {
            return Ok(None);
        }
        if read["type"] != "file" {
            return Err(format!("{path} is not a plain file"));
        }
        let sha = read["sha256"].as_str().unwrap_or_default().to_owned();
        if digest.as_ref().is_some_and(|d| *d != sha) {
            return Err(format!("{path} changed while it was read"));
        }
        digest = Some(sha);
        let chunk = read["content"]["base64"]
            .as_str()
            .map(|b| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b))
            .transpose()
            .map_err(|e| format!("{path}: {e}"))?
            .unwrap_or_default();
        let done = chunk.len() < usize::try_from(RANGE).unwrap_or(usize::MAX);
        bytes.extend(chunk);
        if done
            || read["size"]
                .as_u64()
                .is_some_and(|s| bytes.len() as u64 >= s)
        {
            let owner = Owner {
                uid: read["uid"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0),
                gid: read["gid"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0),
                mode: read["mode"].as_str().unwrap_or("0644").to_owned(),
            };
            return Ok(Some((bytes, owner)));
        }
    }
}

/// Converges the container with `orbit_incus::instance_ensure` (`state`, and any of `source`, `unshift`, `force`).
pub fn ensure(project: &str, name: &str, secs: u64, order: Value) -> Result<u32, String> {
    let mut input = json!({"project": project, "name": name, "timeout_seconds": secs});
    if let (Some(input), Some(order)) = (input.as_object_mut(), order.as_object()) {
        input.extend(order.clone());
    }
    orbit_incus::instance_ensure(&input).map_err(incus_error)
}

/// Redacts `text` with [`orbit_redact::redact_credentials`], then keeps its last `lines` non-empty
/// lines joined with ` | `, at most 1,000 characters.
pub fn tail(text: &str, lines: usize) -> String {
    orbit_redact::redact_tail(text, lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\n\nb\nc\n", 2), "b | c");
        assert_eq!(tail(&"x".repeat(2000), 1).chars().count(), 1001);
        let pem = "-----BEGIN PRIVATE KEY-----\nL1\nL2\nL3\nL4\nL5\nL6\n-----END PRIVATE KEY-----\n\x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m failed";
        let got = tail(pem, 5);
        assert!(!got.contains("L6"), "{got}");
        assert!(!got.contains("ghp_"), "{got}");
        assert_eq!(got, "[REDACTED] | [REDACTED] failed");
        assert_eq!(
            tail(
                "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\nafter",
                5
            ),
            "after"
        );
    }

    #[test]
    fn errors_carry_the_code_and_detail() {
        let failure = orbit_incus::instance_read(
            &json!({"project": "p", "name": "../x", "timeout_seconds": 1}),
        )
        .expect_err("a bad name");
        assert!(incus_error(failure).starts_with("incus.input_invalid: "));
    }

    #[test]
    fn mask_wait_online_argv_creates_forced_dev_null_symlink() {
        let argv = mask_wait_online_argv("orbit-omega-instances", "instance-7");
        assert_eq!(
            argv,
            [
                "incus",
                "--project",
                "orbit-omega-instances",
                "file",
                "create",
                "--create-dirs",
                "--type=symlink",
                "--force",
                "instance-7/etc/systemd/system/systemd-networkd-wait-online.service",
                "/dev/null",
            ]
        );
    }
}
