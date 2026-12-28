//! Instance actions use the node's Incus socket for container state and file operations.
//! Errors carry the primitive's code and detail, which names paths and never content.

use std::time::{Duration, Instant};

use std::collections::BTreeMap;

use orbit_incus::{
    DeviceRequest, FileKind, FileOwner, FilePath, Inner, InstanceQuery, InstanceRead,
    InstanceRequest, InstanceState, Local, LocalCommand, Session, Socket,
};
use sha2::{Digest as _, Sha256};

/// An `orbit-incus` failure as an action error.
pub fn incus_error(failure: orbit_incus::Failure) -> String {
    failure.to_string()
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
    let read =
        orbit_incus::instance_read(&InstanceQuery::new(project, name, 30).map_err(incus_error)?)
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
            snapshots: ordered_snapshots(snapshots.into_iter().map(|s| (s.name, s.created_at)))?,
        }),
        _ => None,
    })
}

/// Keep Incus order for equal timestamps. Pair reconciliation preserves this order.
pub(super) fn ordered_snapshots(
    snapshots: impl Iterator<Item = (String, String)>,
) -> Result<Vec<String>, String> {
    let mut dated = snapshots
        .map(|(name, created)| {
            chrono::DateTime::parse_from_rfc3339(&created)
                .map(|time| (time, name))
                .map_err(|_| "invalid Incus snapshot creation time".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    dated.sort_by_key(|(time, _)| *time);
    Ok(dated.into_iter().map(|(_, name)| name).collect())
}

/// What [`instance`] answers of a container that is there.
#[derive(Debug)]
pub struct Present {
    pub status: String,
    pub config: std::collections::BTreeMap<String, String>,
    pub snapshots: Vec<String>,
}

/// Whether the container is there. Reads the container alone, never its snapshots.
pub fn exists(project: &str, name: &str) -> Result<bool, String> {
    exists_at(None, project, name)
}

fn exists_at(socket: Option<&str>, project: &str, name: &str) -> Result<bool, String> {
    InstanceQuery {
        socket: Socket::from(socket),
        ..InstanceQuery::new(project, name, 30).map_err(incus_error)?
    }
    .exists()
    .map_err(incus_error)
}

/// Root disk usage in bytes reported by Incus instance state (`disk.root.usage`), or `None` when absent or unsupported.
pub fn root_disk_usage(project: &str, name: &str) -> Result<Option<u64>, String> {
    orbit_incus::root_disk_usage(None, project, name, 30).map_err(incus_error)
}

/// The status and configuration used to locate an Instance's mounted files.
#[derive(Debug)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[cfg_attr(test, serde(default))]
#[cfg_attr(test, derive(Default))]
pub struct ExpandedInstance {
    pub status: String,
    pub config: BTreeMap<String, String>,
    pub expanded_devices: BTreeMap<String, BTreeMap<String, String>>,
}

/// Which run of the container is current: `Some` with its recorded start time while it is `Running`, `None` when it
/// is stopped, frozen or absent. A start changes the time, so a value recorded for one run never matches the next.
pub fn running_since(project: &str, name: &str) -> Result<Option<String>, String> {
    let read = orbit_incus::instance_read(&InstanceQuery {
        last_used_at: true,
        ..InstanceQuery::new(project, name, 30).map_err(incus_error)?
    })
    .map_err(incus_error)?;
    Ok(match read {
        InstanceRead::Present {
            status,
            last_used_at,
            ..
        } if status == "Running" => Some(last_used_at.unwrap_or_default()),
        _ => None,
    })
}

/// The container and its effective devices, including devices inherited from its profiles.
pub fn read(project: &str, name: &str) -> Result<Option<ExpandedInstance>, String> {
    read_with_limit(project, name, 30)
}

pub(super) fn read_with_limit(
    project: &str,
    name: &str,
    secs: u64,
) -> Result<Option<ExpandedInstance>, String> {
    let read = orbit_incus::instance_read(&InstanceQuery {
        devices: true,
        ..InstanceQuery::new(project, name, secs).map_err(incus_error)?
    })
    .map_err(incus_error)?;
    let InstanceRead::Present {
        status,
        config,
        devices: Some(devices),
        ..
    } = read
    else {
        return Ok(None);
    };
    Ok(Some(ExpandedInstance {
        status,
        config,
        expanded_devices: devices.expanded_devices,
    }))
}

/// Runs `argv` in the container as root within `secs` and answers its standard output. A command that exits other than 0
/// fails with the tail of its standard error; its arguments, which may carry a step's command, stay out of the error.
pub fn exec(project: &str, name: &str, secs: u64, argv: &[&str]) -> Result<String, String> {
    exec_in(project, name, secs, &Session::default(), argv)
}

/// Runs a command touching secrets without putting guest output in files or errors.
pub(super) fn exec_private(
    client: &Local,
    project: &str,
    name: &str,
    cwd: &str,
    secs: u64,
    argv: &[&str],
) -> Result<Vec<u8>, String> {
    let label = argv.first().copied().unwrap_or("exec");
    let argv: Vec<String> = argv.iter().map(|arg| (*arg).into()).collect();
    let done = client
        .exec(
            project,
            name,
            &LocalCommand {
                argv: &argv,
                uid: 0,
                gid: 0,
                cwd,
                stdin: None,
                max_output: 64 * 1024,
            },
            after(secs),
        )
        .map_err(|error| format!("{label}: {}", error.code))?;
    if done.code == 0 {
        Ok(done.stdout)
    } else {
        Err(format!("{label} exited with {}", done.code))
    }
}

/// Runs `argv` as root in `/` and answers its exit code and both output streams, whatever the code. Only an Incus
/// failure or the `secs` deadline is an error.
pub fn exec_status(
    project: &str,
    name: &str,
    secs: u64,
    argv: &[&str],
) -> Result<orbit_incus::Executed, String> {
    run(project, name, secs, &Session::default(), argv)
}

fn run(
    project: &str,
    name: &str,
    secs: u64,
    session: &Session<'_>,
    argv: &[&str],
) -> Result<orbit_incus::Executed, String> {
    let label = argv.first().copied().unwrap_or("exec");
    let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    node()?
        .exec_as(project, name, &argv, session, after(secs))
        .map_err(|f| run_error(label, secs, f))
}

/// What [`run`] says of command `label` when Incus did not run it to its end within `secs`.
pub(super) fn run_error(label: &str, secs: u64, failure: orbit_incus::Failure) -> String {
    if failure.code == "incus.operation_timeout" {
        format!("{label} did not finish within {secs}s")
    } else {
        format!("{label}: {}", incus_error(failure))
    }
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
    let done = run(project, name, secs, session, argv)?;
    if done.code == 0 {
        return Ok(String::from_utf8_lossy(&done.stdout).into_owned());
    }
    Err(format!(
        "{label} exited with {}: {}",
        done.code,
        tail(&String::from_utf8_lossy(&done.stderr), 5)
    ))
}

/// `eth0` of the container as Incus expands it (its own, or else its profile's).
fn nic(
    socket: Option<&str>,
    project: &str,
    name: &str,
) -> Result<BTreeMap<String, String>, String> {
    let read = orbit_incus::instance_read(&InstanceQuery {
        devices: true,
        socket: Socket::from(socket),
        ..InstanceQuery::new(project, name, 30).map_err(incus_error)?
    })
    .map_err(incus_error)?;
    match read {
        InstanceRead::Present { devices, .. } => Ok(devices
            .and_then(|mut devices| devices.expanded_devices.remove("eth0"))
            .unwrap_or_default()),
        _ => Err(format!("container {name} not found")),
    }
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
    match eth0.get("ipv4.address").map(String::as_str) {
        Some(pinned) if pinned == ip => Ok(None),
        Some(other) => Ok(Some(other.to_owned())),
        None => {
            let order = DeviceRequest {
                project: project.into(),
                instance: name.into(),
                device: "eth0".into(),
                socket: socket.map(str::to_owned),
                merge: true,
                timeout_ms: 60_000,
                config: Some(BTreeMap::from([
                    ("type".into(), "nic".into()),
                    ("ipv4.address".into(), ip.into()),
                ])),
                ..DeviceRequest::default()
            };
            orbit_incus::device_ensure(&order).map_err(incus_error)?;
            Ok(None)
        }
    }
}

/// Drops the address the container's `eth0` reserves, keeping every other key: a container imported from another node
/// reserves an address of that node's bridge. Only the container's own `eth0` reserves one ([`pin_address`] makes it
/// its own), so it is written back as Incus expands it, without the address. A repeat changes nothing.
pub fn unpin_address(socket: Option<&str>, project: &str, name: &str) -> Result<(), String> {
    let mut config = nic(socket, project, name)?;
    if config.remove("ipv4.address").is_none() {
        return Ok(());
    }
    let order = DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: "eth0".into(),
        socket: socket.map(str::to_owned),
        timeout_ms: 60_000,
        config: Some(config),
        ..DeviceRequest::default()
    };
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

/// Publishes a release's `.env` inside the container with [`Local::publish_file`], with no host copy.
pub(super) fn publish_release_env(
    client: &Local,
    project: &str,
    name: &str,
    file: &str,
    content: &[u8],
) -> Result<(), String> {
    let failed = |reason| format!("env.write_failed: cannot publish the release .env ({reason})");
    let target = FilePath::new(project, name, file).map_err(|error| failed(error.code))?;
    let owner = FileOwner {
        uid: super::AGENT_UID,
        gid: super::APP_GID,
        mode: 0o640,
    };
    client
        .publish_file(target, owner, content, after(30))
        .map_err(|error| failed(error.code))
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
    push_file_changed_with(
        &Local::default(),
        project,
        name,
        path,
        uid,
        gid,
        mode,
        content,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_file_changed_with(
    client: &Local,
    project: &str,
    name: &str,
    path: &str,
    uid: u32,
    gid: u32,
    mode: &str,
    content: &[u8],
) -> Result<bool, String> {
    let owner = file_owner(uid, gid, mode)?;
    ensure_guest_file(client, project, name, path, owner, content, after(300))
}

/// Publishes `content` as the guest file `path` of `project/name` with `owner` through `client`, making missing parent folders (root,
/// `0755`) first, and reads it back. A file that already holds all three changes nothing. Answers whether it changed.
pub(crate) fn ensure_guest_file(
    client: &Local,
    project: &str,
    name: &str,
    path: &str,
    owner: FileOwner,
    content: &[u8],
    deadline: Instant,
) -> Result<bool, String> {
    let file = FilePath::new(project, name, path).map_err(incus_error)?;
    ensure_parents(client, project, name, path, deadline)?;
    ensure_file(client, file, owner, content, deadline)
}

/// Copies the node's plain file `source` to an existing directory in the container.
pub fn push_node_file(
    project: &str,
    name: &str,
    source: &str,
    path: &str,
    owner: (u32, u32, &str),
) -> Result<(), String> {
    let path = FilePath::new(project, name, path).map_err(incus_error)?;
    let (uid, gid, mode) = owner;
    let owner = file_owner(uid, gid, mode)?;
    let content = orbit_host::read_file_source(source).map_err(host_error)?;
    ensure_file(&Local::default(), path, owner, &content, after(300)).map(drop)
}

pub(super) fn file_owner(uid: u32, gid: u32, mode: &str) -> Result<FileOwner, String> {
    let mode = u32::from_str_radix(mode, 8)
        .ok()
        .filter(|bits| mode.len() <= 4 && *bits <= 0o7777)
        .ok_or("host.input_invalid: file mode")?;
    Ok(FileOwner { uid, gid, mode })
}

const ROOT_DIR: FileOwner = FileOwner {
    uid: 0,
    gid: 0,
    mode: 0o755,
};

fn ensure_parents(
    client: &Local,
    project: &str,
    name: &str,
    path: &str,
    deadline: Instant,
) -> Result<(), String> {
    for (end, _) in path.match_indices('/').skip(1) {
        let folder = &path[..end];
        let path = FilePath::new(project, name, folder).map_err(incus_error)?;
        match client.stat_file(path, deadline).map_err(incus_error)? {
            Some(info) if info.kind == FileKind::Directory => continue,
            Some(_) => return Err(format!("file.ensure_failed: {folder} is not a directory")),
            None => client
                .make_dir(path, ROOT_DIR, deadline)
                .map_err(incus_error)?,
        }
        let info = client.stat_file(path, deadline).map_err(incus_error)?;
        if !info.is_some_and(|info| info.kind == FileKind::Directory && info.owner == ROOT_DIR) {
            return Err(format!("file.ensure_failed: {folder} read-back"));
        }
    }
    Ok(())
}

pub(super) fn ensure_file(
    client: &Local,
    path: FilePath<'_>,
    owner: FileOwner,
    content: &[u8],
    deadline: Instant,
) -> Result<bool, String> {
    let wanted = Sha256::digest(content);
    let matches = || {
        let mut digest = Sha256::new();
        let held = client
            .get_file(path, &mut digest, deadline)
            .map_err(incus_error)?;
        Ok::<_, String>(held == Some(owner) && digest.finalize() == wanted)
    };

    match client.stat_file(path, deadline).map_err(incus_error)? {
        Some(info) if info.kind != FileKind::File => {
            return Err("file.ensure_failed: destination is not a regular file".into());
        }
        Some(info) if info.owner == owner => {
            if matches()? {
                return Ok(false);
            }
        }
        Some(_) => {}
        None => {
            if let Some(parent) = path.parent() {
                let info = client.stat_file(parent, deadline).map_err(incus_error)?;
                if !info.is_some_and(|info| info.kind == FileKind::Directory) {
                    return Err("file.ensure_failed: parent is not a directory".into());
                }
            }
        }
    }
    // The file may hold a secret: a running guest only ever sees the old file or the whole new one with its metadata.
    client
        .publish_file(path, owner, content, deadline)
        .map_err(incus_error)?;
    if !matches()? {
        return Err("file.ensure_failed: file read-back".into());
    }
    Ok(true)
}

/// Removes a file or link in the container. A missing path changes nothing.
pub fn remove_file(project: &str, name: &str, path: &str) -> Result<(), String> {
    let client = Local::default();
    let path = FilePath::new(project, name, path).map_err(incus_error)?;
    let deadline = after(300);
    match client.stat_file(path, deadline).map_err(incus_error)? {
        None => Ok(()),
        Some(info) if info.kind == FileKind::Directory => {
            Err("file.input_invalid: removal path is a directory".into())
        }
        Some(_) => client
            .delete_file(path, deadline)
            .map(drop)
            .map_err(incus_error),
    }
}

/// The systemd unit path masked inside every Instance container so services ordered after
/// `network-online.target` do not wait for DHCP DNS that `raw.dnsmasq=port=0` intentionally omits.
pub const WAIT_ONLINE_UNIT_PATH: &str = "/etc/systemd/system/systemd-networkd-wait-online.service";

/// Masks `systemd-networkd-wait-online.service` in a stopped or running container.
pub fn mask_wait_online(project: &str, name: &str) -> Result<(), String> {
    ensure_wait_online_masked(project, name).map(drop)
}

/// Ensures the wait-online mask points to `/dev/null` and reports whether it changed.
pub fn ensure_wait_online_masked(project: &str, name: &str) -> Result<bool, String> {
    ensure_mask(&Local::default(), project, name, after(30))
}

/// As [`ensure_wait_online_masked`], through `client` within `deadline`.
pub(crate) fn ensure_mask(
    client: &Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let path = FilePath::new(project, name, WAIT_ONLINE_UNIT_PATH).map_err(incus_error)?;
    match client.stat_file(path, deadline).map_err(incus_error)? {
        Some(info) if info.kind == FileKind::Directory => {
            return Err("file.ensure_failed: wait-online mask path is a directory".into());
        }
        Some(info) => {
            if info.kind == FileKind::Symlink && is_wait_online_masked(client, path, deadline)? {
                return Ok(false);
            }
            client.delete_file(path, deadline).map_err(incus_error)?;
        }
        None => ensure_parents(client, project, name, WAIT_ONLINE_UNIT_PATH, deadline)?,
    }
    client
        .make_symlink(path, "/dev/null", deadline)
        .map_err(incus_error)?;
    if !is_wait_online_masked(client, path, deadline)? {
        return Err("file.ensure_failed: wait-online mask read-back".into());
    }
    Ok(true)
}

fn is_wait_online_masked(
    client: &Local,
    path: FilePath<'_>,
    deadline: Instant,
) -> Result<bool, String> {
    Ok(client
        .read_symlink(path, deadline)
        .map_err(incus_error)?
        .as_deref()
        == Some("/dev/null"))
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
    let mut bytes = Vec::new();
    let path = orbit_incus::FilePath::new(project, name, path).map_err(incus_error)?;
    let owner = orbit_incus::Local::default()
        .get_file(path, &mut bytes, after(30))
        .map_err(incus_error)?;
    Ok(owner.map(|owner| {
        (
            bytes,
            Owner {
                uid: owner.uid,
                gid: owner.gid,
                mode: format!("{:04o}", owner.mode),
            },
        )
    }))
}

/// Converges the container with `orbit_incus::instance_ensure` (`state`, and any of `source`, `unshift`, `force`).
pub fn ensure(project: &str, name: &str, secs: u64, state: InstanceState) -> Result<u32, String> {
    orbit_incus::instance_ensure(
        &InstanceRequest::new(project, name, secs, state).map_err(incus_error)?,
    )
    .map_err(incus_error)
}

/// Sets or clears `boot.autostart` on an existing container. `Some(false)` keeps the container stopped across host
/// reboots; `None` removes the key so Incus uses its normal last-power-state behavior. Answers whether anything changed.
pub fn set_boot_autostart(
    project: &str,
    name: &str,
    autostart: Option<bool>,
) -> Result<bool, String> {
    if let Some(enabled) = autostart {
        let changed = orbit_incus::config_ensure(&orbit_incus::ConfigRequest {
            project: project.into(),
            instance: name.into(),
            config: BTreeMap::from([(
                "boot.autostart".into(),
                if enabled { "true" } else { "false" }.into(),
            )]),
            timeout_ms: 30_000,
            socket: None,
        })
        .map_err(incus_error)?;
        return Ok(changed > 0);
    }
    let local = Local::default();
    let path = format!("/1.0/instances/{name}?project={project}");
    let Some((mut doc, tag)) = local
        .query_tagged::<serde_json::Value>(&path, after(30))
        .map_err(incus_error)?
    else {
        return Err(format!("container {name} not found"));
    };
    let removed = doc
        .get_mut("config")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|config| config.remove("boot.autostart"))
        .is_some();
    if !removed {
        return Ok(false);
    }
    local
        .change("PUT", &path, Some(&doc), tag.as_deref(), after(60))
        .map_err(incus_error)?;
    Ok(true)
}

/// Summary of one local container returned by [`list_containers`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedContainer {
    pub name: String,
    pub status: String,
    pub boot_autostart: Option<String>,
}

/// Lists containers in Incus `project` with their status and `boot.autostart` setting. Returns empty when `project`
/// does not exist yet on this node.
pub fn list_containers(project: &str) -> Result<Vec<ListedContainer>, String> {
    let local = Local::default();
    let path = format!("/1.0/instances?project={project}&recursion=1");
    let list = match local.query::<serde_json::Value>(&path, after(30)) {
        Ok(list) => list,
        Err(failure)
            if failure.code == "incus.api_failed"
                && (failure.detail.contains("Project not found")
                    || failure.detail.contains("404")) =>
        {
            return Ok(Vec::new());
        }
        Err(failure) => return Err(incus_error(failure)),
    };
    let Some(items) = list.as_array() else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_owned();
            let status = item.get("status")?.as_str()?.to_owned();
            let boot_autostart = item
                .pointer("/config/boot.autostart")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            Some(ListedContainer {
                name,
                status,
                boot_autostart,
            })
        })
        .collect())
}

/// Redacts `text` with [`orbit_redact::redact_credentials`], then keeps its last `lines` non-empty
/// lines joined with ` | `, at most 1,000 characters.
pub fn tail(text: &str, lines: usize) -> String {
    orbit_redact::redact_tail(text, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn file_request(listener: &UnixListener) -> (UnixStream, String, Vec<u8>) {
        let (mut stream, _) = listener.accept().expect("Incus request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut reader = BufReader::new(&mut stream);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).expect("request header"), 0);
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map_or(0, |(_, value)| {
                value.trim().parse().expect("content length")
            });
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("request body");
        (stream, head, body)
    }

    fn file_response(mut stream: UnixStream, status: &str, headers: &str, body: &str) {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
        .expect("Incus response");
    }

    #[test]
    fn release_env_is_staged_with_checked_metadata_before_atomic_rename() {
        const FILE: &str = "/srv/workspace/.env";
        const CONTENT: &str = "API_SECRET=fixture-only\n";
        const FILE_API: &str =
            "/1.0/instances/instance-7-abcdefabcdef/files?project=releases&path=";
        const ENCODED_FILE: &str = "%2Fsrv%2Fworkspace%2F.env";
        const FILE_META: &str =
            "X-Incus-type: file\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 33\r\nX-Incus-mode: 0640\r\n";

        let dir = tempfile::tempdir().expect("scratch socket directory");
        let socket = dir.path().join("incus.sock");
        let listener = UnixListener::bind(&socket).expect("Incus socket");
        let server = std::thread::spawn(move || {
            let (stream, head, body) = file_request(&listener);
            assert!(head.starts_with(&format!("HEAD {FILE_API}{ENCODED_FILE} ")));
            assert!(body.is_empty());
            file_response(stream, "200 OK", FILE_META, "");

            let (stream, head, _) = file_request(&listener);
            assert!(
                head.starts_with("GET /1.0/instances/instance-7-abcdefabcdef?project=releases ")
            );
            file_response(
                stream,
                "200 OK",
                "",
                r#"{"type":"sync","metadata":{"status":"Running"}}"#,
            );

            let (stream, head, body) = file_request(&listener);
            assert!(head.starts_with(&format!("POST {FILE_API}{ENCODED_FILE}.orbit-new-")));
            let staged_dir = head
                .split_once("&path=")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap();
            assert!(head.contains("X-Incus-type: directory\r\n"));
            assert!(head.contains("X-Incus-mode: 0700\r\n"));
            assert!(body.is_empty());
            file_response(stream, "200 OK", "", "");

            let encoded_staged = format!("{staged_dir}%2Fcontent");
            let (stream, head, body) = file_request(&listener);
            assert!(head.starts_with(&format!("POST {FILE_API}{encoded_staged} ")));
            assert!(head.contains(FILE_META));
            assert_eq!(body, CONTENT.as_bytes());
            file_response(stream, "200 OK", "", "");

            let (stream, head, body) = file_request(&listener);
            assert!(head.starts_with(&format!("HEAD {FILE_API}{encoded_staged} ")));
            assert!(body.is_empty());
            file_response(stream, "200 OK", FILE_META, "");

            let staged = format!(
                "{FILE}.orbit-new-{}/content",
                staged_dir.split_once(".orbit-new-").unwrap().1
            );
            let (stream, head, body) = file_request(&listener);
            assert!(
                head.starts_with(
                    "POST /1.0/instances/instance-7-abcdefabcdef/exec?project=releases "
                )
            );
            let exec: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                exec["command"],
                json!(["mv", "-f", "-T", "--", staged, FILE])
            );
            assert_eq!(exec["record-output"], false);
            assert!(exec["environment"].as_object().unwrap().is_empty());
            // Refusing the rename leaves the original alone and lets us verify cleanup.
            file_response(
                stream,
                "500 Error",
                "",
                &json!({"type": "error", "error": CONTENT}).to_string(),
            );

            for path in [&encoded_staged, staged_dir] {
                let (stream, head, body) = file_request(&listener);
                assert!(head.starts_with(&format!("DELETE {FILE_API}{path} ")));
                assert!(body.is_empty());
                file_response(stream, "200 OK", "", "");
            }
        });
        let client = Local::at(socket.to_str().unwrap());
        let result = publish_release_env(
            &client,
            "releases",
            "instance-7-abcdefabcdef",
            FILE,
            CONTENT.as_bytes(),
        );
        let error = result.expect_err("the Incus fixture refused the rename");
        assert_eq!(
            error,
            "env.write_failed: cannot publish the release .env (incus.api_failed)"
        );
        server
            .join()
            .expect("publication only used the typed file and exec endpoints");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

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
        let failure = InstanceQuery::new("p", "../x", 1).expect_err("a bad name");
        assert!(incus_error(failure).starts_with("incus.input_invalid: "));
    }

    #[test]
    fn presence_reads_the_container_without_its_snapshots() {
        let fake = orbit_incus::fake::Fake::new();
        let socket = fake.socket();
        let at = |name| exists_at(Some(&socket), "orbit-dev", name);
        // The fake holds no snapshot list, so a read of the history would fail.
        fake.insert(
            "/1.0/instances/instance-7?project=orbit-dev",
            json!({"name": "instance-7", "status": "Running", "config": {}}),
        );
        assert_eq!(at("instance-7"), Ok(true));
        assert_eq!(at("instance-8"), Ok(false));
        let targets: Vec<_> = fake.calls().into_iter().map(|call| call.target).collect();
        assert_eq!(
            targets,
            [
                "/1.0/instances/instance-7?project=orbit-dev",
                "/1.0/instances/instance-8?project=orbit-dev",
            ]
        );
    }

    #[test]
    fn presence_reports_a_bad_target_or_an_unreachable_incus() {
        for (project, name) in [("orbit-dev", "../x"), ("../x", "instance-7")] {
            let error = exists(project, name).expect_err("a bad target");
            assert!(error.starts_with("incus.input_invalid: "), "{error}");
        }
        let folder = tempfile::tempdir().expect("folder");
        let socket = folder.path().join("none.sock");
        let error = exists_at(socket.to_str(), "orbit-dev", "instance-7").expect_err("no Incus");
        assert!(error.starts_with("incus.api_failed: "), "{error}");
    }

    const OK: &[u8] = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
    const MISSING: &[u8] = b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n";

    fn response(kind: &str, mode: &str, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: {kind}\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: {mode}\r\nContent-Length: {}\r\n\r\n",
            body.len(),
        )
        .into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn repairs_a_conflicting_wait_online_link_and_keeps_the_repaired_link() {
        let fake = orbit_incus::fake::Fake::new();
        let local = Local::at(&fake.socket());
        let target = "/1.0/instances/demo/files?project=orbit-dev&path=%2Fetc%2Fsystemd%2Fsystem%2Fsystemd-networkd-wait-online.service";
        let exchange = |method, headers: &[&str], body: &[u8], reply: &[u8]| {
            fake.file_exchange(&format!("{method} {target} HTTP/1.0"), headers, body, reply);
        };
        let head = response("symlink", "0777", b"");
        let masked = response("symlink", "0777", b"/dev/null");
        exchange("HEAD", &[], b"", &head);
        exchange(
            "GET",
            &[],
            b"",
            &response("symlink", "0777", b"/etc/other-unit"),
        );
        exchange("DELETE", &[], b"", OK);
        exchange("POST", &["X-Incus-type: symlink"], b"/dev/null", OK);
        exchange("GET", &[], b"", &masked);
        exchange("HEAD", &[], b"", &head);
        exchange("GET", &[], b"", &masked);
        let deadline = after(5);
        assert!(ensure_mask(&local, "orbit-dev", "demo", deadline).expect("repair the link"));
        assert!(!ensure_mask(&local, "orbit-dev", "demo", deadline).expect("keep the link"));
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn creates_missing_wait_online_parents_while_the_guest_is_stopped() {
        let fake = orbit_incus::fake::Fake::new();
        let local = Local::at(&fake.socket());
        let exchange = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            fake.file_exchange(
                &format!(
                    "{method} /1.0/instances/demo/files?project=orbit-dev&path={path} HTTP/1.0"
                ),
                headers,
                body,
                reply,
            );
        };
        let mask = "%2Fetc%2Fsystemd%2Fsystem%2Fsystemd-networkd-wait-online.service";
        let directory = response("directory", "0755", b"");
        exchange("HEAD", mask, &[], b"", MISSING);
        exchange("HEAD", "%2Fetc", &[], b"", &directory);
        exchange("HEAD", "%2Fetc%2Fsystemd", &[], b"", &directory);
        exchange("HEAD", "%2Fetc%2Fsystemd%2Fsystem", &[], b"", MISSING);
        exchange(
            "POST",
            "%2Fetc%2Fsystemd%2Fsystem",
            &["X-Incus-type: directory", "X-Incus-mode: 0755"],
            b"",
            OK,
        );
        exchange("HEAD", "%2Fetc%2Fsystemd%2Fsystem", &[], b"", &directory);
        exchange("POST", mask, &["X-Incus-type: symlink"], b"/dev/null", OK);
        exchange(
            "GET",
            mask,
            &[],
            b"",
            &response("symlink", "0777", b"/dev/null"),
        );
        assert!(ensure_mask(&local, "orbit-dev", "demo", after(5)).expect("create the mask"));
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn a_running_guest_never_gets_a_staged_secret_with_other_metadata() {
        const FILE_API: &str = "/1.0/instances/demo/files?project=orbit-dev&path=";
        const STAGED_META: &str =
            "X-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 1000\r\nX-Incus-mode: 0644\r\n";
        let dir = tempfile::tempdir().expect("scratch socket directory");
        let socket = dir.path().join("incus.sock");
        let listener = UnixListener::bind(&socket).expect("Incus socket");
        let server = std::thread::spawn(move || {
            let next = |method: &str, path: &str, status: &str, headers: &str, body: &str| {
                let (stream, head, _) = file_request(&listener);
                assert!(head.starts_with(&format!("{method} {path}")), "{head}");
                file_response(stream, status, headers, body);
                head
            };
            next(
                "HEAD",
                &format!("{FILE_API}%2Fetc%2Fsecret "),
                "404 Not Found",
                "",
                "",
            );
            next(
                "HEAD",
                &format!("{FILE_API}%2Fetc "),
                "200 OK",
                "X-Incus-type: directory\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\n",
                "",
            );
            next(
                "HEAD",
                &format!("{FILE_API}%2Fetc%2Fsecret "),
                "404 Not Found",
                "",
                "",
            );
            next(
                "GET",
                "/1.0/instances/demo?project=orbit-dev ",
                "200 OK",
                "",
                r#"{"type":"sync","metadata":{"status":"Running"}}"#,
            );
            let head = next(
                "POST",
                &format!("{FILE_API}%2Fetc%2Fsecret.orbit-new-"),
                "200 OK",
                "",
                "",
            );
            assert!(head.contains("X-Incus-mode: 0700\r\n"));
            let staged = head
                .split_once("&path=")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned();
            next(
                "POST",
                &format!("{FILE_API}{staged}%2Fcontent "),
                "200 OK",
                "",
                "",
            );
            // Incus answers other permissions than asked: the copy is removed, never renamed into place.
            next(
                "HEAD",
                &format!("{FILE_API}{staged}%2Fcontent "),
                "200 OK",
                STAGED_META,
                "",
            );
            next(
                "DELETE",
                &format!("{FILE_API}{staged}%2Fcontent "),
                "200 OK",
                "",
                "",
            );
            next("DELETE", &format!("{FILE_API}{staged} "), "200 OK", "", "");
        });
        let path = FilePath::new("orbit-dev", "demo", "/etc/secret").expect("path");
        let owner = FileOwner {
            uid: 0,
            gid: 1000,
            mode: 0o640,
        };
        let client = Local::at(socket.to_str().unwrap());
        let error = ensure_file(&client, path, owner, b"TOKEN=fixture\n", after(5))
            .expect_err("a staged copy with other metadata is refused");
        assert!(error.starts_with("incus.readback_mismatch: "), "{error}");
        assert!(!error.contains("TOKEN"), "{error}");
        server
            .join()
            .expect("no exec ran after the refused read-back");
    }

    #[test]
    fn file_convergence_recreates_wrong_metadata_and_verifies_content() {
        let fake = orbit_incus::fake::Fake::new();
        let local = Local::at(&fake.socket());
        let target = "/1.0/instances/demo/files?project=orbit-dev&path=%2Fetc%2Fsettings";
        let path = FilePath::new("orbit-dev", "demo", "/etc/settings").expect("path");
        let exchange = |method, headers: &[&str], body: &[u8], reply: &[u8]| {
            fake.file_exchange(&format!("{method} {target} HTTP/1.0"), headers, body, reply);
        };
        let content = b"settings=1\n";
        let owner = FileOwner {
            uid: 0,
            gid: 0,
            mode: 0o600,
        };
        let read_back = response("file", "0600", content);
        // A stopped guest: nothing reads the file while it is written, and no `mv` can run.
        fake.insert(
            "/1.0/instances/demo?project=orbit-dev",
            json!({"status": "Stopped"}),
        );
        exchange("HEAD", &[], b"", &response("file", "0644", b""));
        exchange("HEAD", &[], b"", &response("file", "0644", b""));
        exchange("DELETE", &[], b"", OK);
        exchange(
            "POST",
            &["X-Incus-type: file", "X-Incus-mode: 0600"],
            content,
            OK,
        );
        exchange("HEAD", &[], b"", &response("file", "0600", b""));
        exchange("GET", &[], b"", &read_back);
        exchange("HEAD", &[], b"", &response("file", "0600", b""));
        exchange("GET", &[], b"", &read_back);
        exchange("HEAD", &[], b"", &response("symlink", "0777", b""));
        let deadline = after(5);
        assert!(ensure_file(&local, path, owner, content, deadline).expect("update the mode"));
        assert!(!ensure_file(&local, path, owner, content, deadline).expect("same file"));
        assert!(
            ensure_file(&local, path, owner, content, deadline).is_err(),
            "a final link must be left alone"
        );
        fake.assert_file_exchanges_finished();
    }
}
