//! The Conn Server of a development Instance, served from the host's shared read-only
//! runtime mount `/opt/<prefix>-runtime/conn-server/current/conn-server`.
//!
//! - `instance.create`'s `conn` phase ([`start`]): ensures the host runtime holds an active Conn Server. A new
//!   Instance requires the verified pinned release under `<runtime_root>/conn-server/<sha256>` and fails with a
//!   named error without one; an Instance whose server already ran keeps the active install when the Hub has
//!   no active release, and fails closed with the same named error on a node with none. Writes `conn-server.service`
//!   run by `agent` on the container's loopback port 3773 with a state folder of the Instance's
//!   own, starts/restarts the service against the host's canonical pinned binary, removes legacy
//!   `/opt/conn-server` inside the guest once running from the host mount, publishes the `conn` (TCP) and
//!   `conn-udp` (QUIC) proxy devices, and adds the workspace as its project once. Answers `{environment_id, version}`.
//! - Before a copy's first start ([`prepare_copy`]): write its own unit and remove the seed's proxies.
//!   The copy adds UDP while waiting for systemd and TCP during checkout, after pinning the NIC.
//! - `/etc/orbit/instance` ([`Conn::orbit_instance_file`]): the Instance's Orbit Project and identity, which Conn Server
//!   reads for its `orbitInstance`. [`start`], [`prepare_copy`] (before the copy's server first boots) and a transfer's
//!   import and publication write it; `instance.dev_env` rewrites its `ORBIT_URL` when the domain changes. It is
//!   separate from `/etc/orbit/instance.env` and holds no secret.
//! - `conn.session_issue` ([`session_issue`]): one session that lasts until revoked, through the server's own CLI as
//!   `agent`. Its token leaves the node only sealed to the key the order names.
//! - `conn.session_revoke` ([`session_revoke`]): revokes the sessions under the given subjects through the server's HTTP API, which closes their open
//!   sockets at once (a revoke by the CLI reaches them only at the server's 30-second check). The agent asks with a
//!   five-minute session it issues for this call and ends it after.
//!
//! The node reaches the server through the proxy device, over plain HTTP on its own address. No token goes into a command
//! line, a file or an error.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use orbit_agent::conn_guest::orbit_instance::OrbitInstance;
use orbit_agent::conn_guest::{
    self, AdoptionCheck, DEFERRED_CONN_SERVER_SWEEP_INTERVAL, DeferredSweepStep, IssueParams,
    MAX_ANSWER, RevokeParams, TurnActivity, run_deferred_conn_server_sweep_with,
    sweep_deferred_conn_servers_with, text,
};
use orbit_agent::conn_relay::{Access, Session};
use orbit_command::BoundedCommand;
use orbit_incus::{DeviceRequest, FileKind, FileOwner, FilePath, Local, LocalCommand};
use orbit_proto::conn_server::{InstanceConnServer, InstanceConnServerState};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::incus::{self, exec, incus_error};
use super::rebind::sync_model_env;
use super::{AGENT_UID, WORKSPACE, build_jobs, container_name, parse, project_of};
use crate::executor::roles;
use crate::executor::{Context, instance_lock};

/// The server's port inside the container, on loopback only.
pub const PORT: u16 = 3773;
/// The Incus proxy device that publishes the server's HTTP on the node.
pub const DEVICE: &str = "conn";
/// The Incus proxy device that publishes the server's QUIC on the same node address and port.
pub const DEVICE_UDP: &str = "conn-udp";
pub(crate) const UNIT: &str = "conn-server.service";
pub(super) const UNIT_PATH: &str = "/etc/systemd/system/conn-server.service";
pub(crate) const SOCKET_UNIT: &str = "conn-server.socket";
pub(super) const SOCKET_UNIT_PATH: &str = "/etc/systemd/system/conn-server.socket";
pub(super) const SOCKET_WANTS_PATH: &str =
    "/etc/systemd/system/sockets.target.wants/conn-server.socket";
const SOCKETS_WANTS_DIR: &str = "/etc/systemd/system/sockets.target.wants";
/// Marker printed in `conn-server serve --help` by Conn Server binaries that support systemd
/// `LISTEN_FDS` socket activation.
pub(crate) const SOCKET_ACTIVATION_MARKER: &str = "LISTEN_FDS";
/// Timeout for probing `<binary> serve --help` for `LISTEN_FDS` socket-activation support.
const CAPABILITY_PROBE_LIMIT: Duration = Duration::from_secs(5);
/// Maximum stdout bytes captured from `<binary> serve --help` during capability detection.
const CAPABILITY_PROBE_STDOUT_LIMIT: usize = 64 * 1024;
const LEGACY_ROOT: &str = "/opt/conn-server";
const LEGACY_BINARY: &str = "/opt/conn-server/current/conn-server";
const USER: &str = "agent";
const HOME: &str = "/home/agent";

/// Shared host runtime path to the active Conn Server binary inside every development container.
pub(crate) fn runtime_binary(s: &roles::Settings) -> String {
    format!(
        "{}/{}/current/{}",
        roles::runtime::root(s),
        roles::runtime::conn_server::DIR_NAME,
        roles::runtime::conn_server::BINARY_NAME
    )
}
const ROOT_FILE: FileOwner = FileOwner {
    uid: 0,
    gid: 0,
    mode: 0o644,
};

/// The folder that holds each Instance's state folder and started mark.
pub(super) const STATE_PARENT: &str = "/home/agent/.conn";

/// The Instance's own state folder: a copy starts with an empty one, so it gets its own environment id.
fn state_dir(id: u64) -> String {
    format!("{STATE_PARENT}/instance-{id}")
}

/// The mark that the Instance's server once started and became ready. It keeps the `.project` name it had while it
/// recorded a Conn Server project registration, so the marks existing Instances hold stay valid.
fn started_mark(id: u64) -> String {
    format!("{STATE_PARENT}/instance-{id}.project")
}

/// Whether `name` in [`STATE_PARENT`] is the state folder or started mark of an Instance other than `id`. Another
/// Instance's state holds the sessions its server issued.
pub(super) fn foreign_state(name: &str, id: u64) -> bool {
    name.strip_prefix("instance-")
        .map(|rest| rest.strip_suffix(".project").unwrap_or(rest))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n != id)
}

/// The non-secret variables [`unit`] sets for the server, which `tasks.check` gives its command too. The model key reaches
/// the server only through the drop-in's `EnvironmentFile`, never through these. `jobs` is the container's
/// ([`build_jobs`]).
pub(super) fn check_environment(jobs: u64) -> [(&'static str, String); 4] {
    [
        ("HOME", HOME.to_owned()),
        ("XDG_RUNTIME_DIR", format!("/run/user/{AGENT_UID}")),
        ("AGY_CLI_DISABLE_AUTO_UPDATE", "true".to_owned()),
        ("CARGO_BUILD_JOBS", jobs.to_string()),
    ]
}

/// What the Hub sends for the Instance's server.
#[derive(Debug, Clone, Deserialize)]
pub struct Conn {
    /// The node's private address the proxy listens on.
    pub listen: Ipv4Addr,
    /// The node port the Hub reserved for the Instance.
    pub port: u16,
    /// The server's label, `<instance>.<project slug>`.
    pub label: String,
    /// The title of the workspace's project.
    pub title: String,
    /// The Orbit Project's id, for `/etc/orbit/instance`. An older Hub order leaves out every identity field.
    #[serde(default)]
    pub project_id: Option<u64>,
    /// The Instance's id.
    #[serde(default)]
    pub instance_id: Option<u64>,
    /// The Orbit Project's slug.
    #[serde(default)]
    pub project_slug: Option<String>,
    /// The Instance's name.
    #[serde(default)]
    pub instance_name: Option<String>,
    /// The node that serves the Instance: a transfer's destination.
    #[serde(default)]
    pub node_name: Option<String>,
    /// The Instance's `https://<primary Route domain>`.
    #[serde(default)]
    pub url: Option<String>,
}

/// The root-owned file Conn Server reads for its `orbitInstance` (`conn-server/src/environment.rs`). It is not
/// `instance.env`, the dev servers' `EnvironmentFile`: the two never merge.
pub(crate) const ORBIT_INSTANCE_PATH: &str = "/etc/orbit/instance";

pub(crate) use orbit_agent::conn_guest::orbit_instance::with_orbit_url;

impl Conn {
    /// The container's `/etc/orbit/instance`, or `None` for an order without the Instance's ids (an older Hub). The
    /// ids are positive decimals without leading zeros; an optional fact Conn Server would refuse is left out.
    pub fn orbit_instance_file(&self) -> Option<String> {
        OrbitInstance {
            project_id: self.project_id,
            instance_id: self.instance_id,
            project_slug: self.project_slug.as_deref(),
            project_name: &self.title,
            instance_name: self.instance_name.as_deref(),
            node_name: self.node_name.as_deref(),
            url: self.url.as_deref(),
        }
        .file()
    }
}

/// Writes `conn`'s `/etc/orbit/instance` (root, `0644`, published atomically in a running container) when the order
/// names the Instance's ids. Answers whether the file changed.
pub(super) fn write_orbit_instance(project: &str, name: &str, conn: &Conn) -> Result<bool, String> {
    let Some(content) = conn.orbit_instance_file() else {
        return Ok(false);
    };
    incus::push_file_changed(
        project,
        name,
        ORBIT_INSTANCE_PATH,
        0,
        0,
        "0644",
        content.as_bytes(),
    )
}

/// Tells a running Conn Server to re-read `/etc/orbit/instance` (`docs/orbit-instance-reload.md`). Best effort: its
/// inotify watch and two-second poll pick the file up anyway. Conn Server 0.4.0 and older stop on `SIGHUP`, so only a
/// running server whose binary reports a later version gets it.
pub(super) fn signal_reload(project: &str, name: &str) {
    let Ok(out) = exec(
        project,
        name,
        15,
        &["sh", "-c", SERVICE_VERSION_SCRIPT, "sh", UNIT],
    ) else {
        return;
    };
    let mut lines = out.lines();
    let (Some(pid), Some(version)) = (lines.next(), lines.next()) else {
        return;
    };
    if !pid.bytes().all(|b| b.is_ascii_digit()) || pid.is_empty() || !reloads_on_sighup(version) {
        return;
    }
    let _ = exec(project, name, 15, &["kill", "-HUP", "--", pid]);
}

/// Prints the main process id of the active unit `$1` and its binary's `--version` line; nothing when it does not run.
const SERVICE_VERSION_SCRIPT: &str = r#"
set -eu
props=$(systemctl show --property=ActiveState --property=MainPID -- "$1")
active=$(printf '%s\n' "$props" | sed -n 's/^ActiveState=//p')
pid=$(printf '%s\n' "$props" | sed -n 's/^MainPID=//p')
case "$pid" in
    ''|*[!0-9]*|0) exit 0 ;;
esac
[ "$active" = active ] || exit 0
printf '%s\n' "$pid"
"/proc/$pid/exe" --version 2>/dev/null | head -n 1
"#;

/// Whether a `conn-server X.Y.Z ...` version line names a server that reloads on `SIGHUP`: any release after 0.4.0.
pub(crate) fn reloads_on_sighup(version_line: &str) -> bool {
    let Some(version) = version_line
        .strip_prefix("conn-server ")
        .and_then(|rest| rest.split_whitespace().next())
    else {
        return false;
    };
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<u64> = match core.split('.').map(str::parse).collect() {
        Ok(parts) => parts,
        Err(_) => return false,
    };
    let [major, minor, patch] = parts[..] else {
        return false;
    };
    (major, minor, patch) > (0, 4, 0)
}

impl Conn {
    pub fn check(&self) -> Result<(), String> {
        if self.port < 1024 {
            return Err("params.conn.port must be 1024 or higher".into());
        }
        if !label(&self.label) {
            return Err("params.conn.label is not <instance>.<project>".into());
        }
        if !text(&self.title) {
            return Err("params.conn.title is not a title".into());
        }
        Ok(())
    }

    fn address(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.listen, self.port)
    }

    fn device(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("type".into(), "proxy".into()),
            ("bind".into(), "host".into()),
            ("listen".into(), format!("tcp:{}", self.address())),
            ("connect".into(), format!("tcp:127.0.0.1:{PORT}")),
        ])
    }

    fn udp_device(&self) -> BTreeMap<String, String> {
        udp_device_at(self.address())
    }
}

/// The `conn-udp` device that forwards QUIC from `address` on the node to the server.
fn udp_device_at(address: SocketAddrV4) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("type".into(), "proxy".into()),
        ("bind".into(), "host".into()),
        ("listen".into(), format!("udp:{address}")),
        ("connect".into(), format!("udp:127.0.0.1:{PORT}")),
    ])
}

/// A label of lowercase letters, digits, dots and inner hyphens.
fn label(l: &str) -> bool {
    (1..=127).contains(&l.len())
        && !l.starts_with(['-', '.'])
        && l.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-".contains(&c))
}

/// Companion systemd socket unit holding `127.0.0.1:3773` open across `conn-server.service`
/// restarts so reconnecting clients queue in the kernel backlog instead of hitting `ECONNREFUSED`.
pub fn socket_unit() -> String {
    format!(
        "# Managed by Orbit.\n[Unit]\nDescription=Conn Server Socket\n\n\
         [Socket]\nListenStream=127.0.0.1:{PORT}\nBacklog=128\nReusePort=false\n\n\
         [Install]\nWantedBy=sockets.target\n"
    )
}

/// The unit that runs the server as `agent` from `<runtime_root>/conn-server/current/conn-server`.
///
/// The server binds HTTP and QUIC on loopback port 3773. The proxy devices `conn` (TCP) and `conn-udp` (UDP)
/// publish both on the node.
#[cfg(test)]
pub fn unit(s: &roles::Settings, id: u64, conn: &Conn) -> String {
    unit_for_mode(s, id, conn, 2, false)
}

// systemd expands the inherited PATH as one argument. Keep the Instance's
// selected PHP and Bun minors, proxies and other unit variables intact.
fn service_command(binary: &str) -> String {
    let Some(root) = binary.strip_suffix("/conn-server/current/conn-server") else {
        return binary.into();
    };
    format!("/usr/bin/env PATH={root}/bin:${{PATH}} SHELL={root}/conn-login {binary}")
}

/// Renders `conn-server.service` either with systemd socket activation (`Requires=`/`After=`
/// `conn-server.socket`) or without it for legacy Conn Server binaries that bind port 3773 directly. `jobs` is the
/// container's `CARGO_BUILD_JOBS` ([`build_jobs`]).
pub fn unit_for_mode(
    s: &roles::Settings,
    id: u64,
    conn: &Conn,
    jobs: u64,
    socket_activation: bool,
) -> String {
    let binary = service_command(&runtime_binary(s));
    let (after, requires) = if socket_activation {
        (
            format!("network.target user@{AGENT_UID}.service {SOCKET_UNIT}"),
            format!("user@{AGENT_UID}.service {SOCKET_UNIT}"),
        )
    } else {
        (
            format!("network.target user@{AGENT_UID}.service"),
            format!("user@{AGENT_UID}.service"),
        )
    };
    format!(
        "# Managed by Orbit.\n[Unit]\nDescription=Conn Server\nAfter={after}\n\
         Requires={requires}\n\n\
         [Service]\nUser={USER}\nEnvironment=HOME={HOME}\nEnvironment=XDG_RUNTIME_DIR=/run/user/{AGENT_UID}\n\
         Environment=AGY_CLI_DISABLE_AUTO_UPDATE=true\nEnvironment=CARGO_BUILD_JOBS={jobs}\n\
         WorkingDirectory={WORKSPACE}\nOOMPolicy=continue\n\
         ExecStart={binary} serve --host 127.0.0.1 --port {PORT} --base-dir {state} --label {label} --no-browser\n\
         {ready}\nTimeoutStartSec=60\n\
         Restart=always\nRestartSec=2\n\n[Install]\nWantedBy=multi-user.target\n",
        state = state_dir(id),
        label = conn.label,
        ready = ready_line(),
    )
}

/// The unit's `ExecStartPost=`: the start ends once the server answers. It asks `/health`, which every
/// Conn Server release serves, because the unit outlives the release it starts.
fn ready_line() -> String {
    format!(
        "ExecStartPost=/bin/sh -c 'i=0; while [ \"$i\" -lt 550 ]; do /usr/bin/curl -q --fail --silent --output /dev/null --max-time 2 http://127.0.0.1:{PORT}/health && exit 0; sleep 0.1; i=$((i+1)); done; exit 1'"
    )
}

/// Probes `<binary> serve --help` (cached per canonical path + mtime + size) to determine whether
/// a host Conn Server binary supports systemd `LISTEN_FDS` socket activation.
/// Fails closed (`false`) on any execution error so older binaries never hit `EADDRINUSE`.
pub(crate) fn binary_supports_socket_activation(binary: &Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::SystemTime;

    type CacheKey = (std::path::PathBuf, Option<SystemTime>, u64);
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, bool>>> = OnceLock::new();

    let canonical = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    let meta = std::fs::metadata(&canonical).ok();
    let key = meta
        .as_ref()
        .map(|m| (canonical.clone(), m.modified().ok(), m.len()));
    if let Some(ref k) = key
        && let Ok(guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
        && let Some(&cached) = guard.get(k)
    {
        return cached;
    }
    let supported = probe_binary_socket_activation(&canonical);
    if let Some(k) = key
        && let Ok(mut guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
    {
        guard.insert(k, supported);
    }
    supported
}

fn probe_binary_socket_activation(binary: &Path) -> bool {
    probe_binary_socket_activation_with_limit(binary, CAPABILITY_PROBE_LIMIT)
}

fn probe_binary_socket_activation_with_limit(binary: &Path, limit: Duration) -> bool {
    // A just-written binary can be busy for a moment. That says nothing about it, and the answer is cached.
    let Ok(output) = orbit_agent::stage::run_unpacked(|| {
        let mut command = BoundedCommand::new(binary, limit);
        command
            .args(["serve", "--help"])
            .env_clear()
            .stdout_limit(CAPABILITY_PROBE_STDOUT_LIMIT)
            .discard_stderr();
        command
    }) else {
        return false;
    };
    output.success() && output.stdout_lossy().contains(SOCKET_ACTIVATION_MARKER)
}

/// Before a copy's first start: its own unit and optional socket unit, without the seed's listeners.
pub fn prepare_copy(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    conn: &Conn,
) -> Result<(), String> {
    let client = Local::default();
    // The copy's own limits: its seed's unit holds its default's.
    let jobs = build_jobs::read(&client, project, name)?;
    let socket_activation = roles::runtime::active_conn_server(Path::new(&roles::runtime::root(s)))
        .is_some_and(|(_, path)| binary_supports_socket_activation(&path));
    write_unit(
        &client,
        project,
        name,
        &unit_for_mode(s, id, conn, jobs, socket_activation),
    )?;
    if socket_activation {
        write_socket_unit(&client, project, name)?;
    } else {
        remove_socket_unit_files(&client, project, name)?;
    }
    // The seed holds its default's `/etc/orbit/instance`: the copy names itself before its server first boots, or,
    // for an order without its ids, names no Instance rather than its default.
    if conn.orbit_instance_file().is_none() {
        let path = FilePath::new(project, name, ORBIT_INSTANCE_PATH).map_err(incus_error)?;
        client
            .delete_file(path, Instant::now() + Duration::from_secs(30))
            .map_err(incus_error)?;
    }
    write_orbit_instance(project, name, conn)?;
    remove_seed_proxies(project, name, None)?;
    // A profile must never bring back a listener on the seed's port.
    let guest = incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    if [DEVICE, DEVICE_UDP]
        .iter()
        .any(|d| guest.expanded_devices.contains_key(*d))
    {
        return Err("a profile supplies a Conn proxy on the copy".into());
    }
    Ok(())
}

fn remove_seed_proxies(project: &str, name: &str, socket: Option<String>) -> Result<(), String> {
    for device in [DEVICE, DEVICE_UDP] {
        orbit_incus::device_ensure(&DeviceRequest {
            project: project.into(),
            instance: name.into(),
            device: device.into(),
            socket: socket.clone(),
            state: orbit_incus::State::Absent,
            timeout_ms: 30_000,
            ..DeviceRequest::default()
        })
        .map_err(incus_error)?;
    }
    Ok(())
}

/// Add the copy's UDP device while systemd comes up. Finish before any NIC change.
pub(super) fn publish_udp(project: &str, name: &str, conn: &Conn) -> Result<(), String> {
    ensure_device(project, name, DEVICE_UDP, conn.udp_device(), None)
}

/// The proxy devices `conn` and `conn-udp` at `conn`'s node address and port: a copy's or a moved container's own.
pub fn publish(project: &str, name: &str, conn: &Conn) -> Result<(), String> {
    publish_at(project, name, conn, None)
}

fn publish_at(
    project: &str,
    name: &str,
    conn: &Conn,
    socket: Option<String>,
) -> Result<(), String> {
    // UDP first: a client that reads the server's QUIC offer over TCP can then use it.
    ensure_device(project, name, DEVICE_UDP, conn.udp_device(), socket.clone())?;
    ensure_device(project, name, DEVICE, conn.device(), socket)
}

fn ensure_device(
    project: &str,
    name: &str,
    device: &str,
    config: BTreeMap<String, String>,
    socket: Option<String>,
) -> Result<(), String> {
    orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: device.into(),
        config: Some(config),
        timeout_ms: 30_000,
        socket,
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(incus_error)
}

/// Gives an Instance published before `conn-udp` existed that device, at the address its `conn` device holds.
fn backfill_udp(project: &str, name: &str) -> Result<(), String> {
    let read = incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    backfill_udp_at(project, name, &read, None)
}

/// Adds or corrects `conn-udp` from `read`, and never writes `conn`. An Instance without `conn` publishes nothing.
fn backfill_udp_at(
    project: &str,
    name: &str,
    read: &incus::ExpandedInstance,
    socket: Option<String>,
) -> Result<(), String> {
    let Some(address) = published_address(read) else {
        return Ok(());
    };
    let wanted = udp_device_at(address);
    if read.expanded_devices.get(DEVICE_UDP) == Some(&wanted) {
        return Ok(());
    }
    ensure_device(project, name, DEVICE_UDP, wanted, socket)
}

fn write_file_if_changed(
    client: &Local,
    project: &str,
    name: &str,
    file_path: &str,
    wanted: &str,
) -> Result<bool, String> {
    let path = FilePath::new(project, name, file_path).map_err(incus_error)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut existing = Vec::new();
    let owner = client
        .get_file(path, &mut existing, deadline)
        .map_err(incus_error)?;
    if owner == Some(ROOT_FILE) && existing == wanted.as_bytes() {
        return Ok(false);
    }
    put_file(
        client,
        path,
        ROOT_FILE,
        wanted.len() as u64,
        wanted.as_bytes(),
        30,
    )?;
    Ok(true)
}

fn write_unit(client: &Local, project: &str, name: &str, wanted: &str) -> Result<bool, String> {
    write_file_if_changed(client, project, name, UNIT_PATH, wanted)
}

fn write_socket_unit(client: &Local, project: &str, name: &str) -> Result<bool, String> {
    write_file_if_changed(client, project, name, SOCKET_UNIT_PATH, &socket_unit())
}

fn remove_socket_unit_files(client: &Local, project: &str, name: &str) -> Result<bool, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut removed = false;
    for target in [SOCKET_WANTS_PATH, SOCKET_UNIT_PATH] {
        let path = FilePath::new(project, name, target).map_err(incus_error)?;
        removed |= client.delete_file(path, deadline).map_err(incus_error)?;
    }
    Ok(removed)
}

fn put_file(
    client: &Local,
    path: FilePath<'_>,
    owner: FileOwner,
    size: u64,
    source: impl Read,
    secs: u64,
) -> Result<(), String> {
    client
        .put_file(
            path,
            owner,
            size,
            source,
            Instant::now() + Duration::from_secs(secs),
        )
        .map_err(incus_error)
}

/// Starts or converges `conn-server.service` (and companion `conn-server.socket` when the host
/// Conn Server binary supports `LISTEN_FDS` socket activation) in one container exec: enables
/// lingering if needed, reloads systemd only when a unit changed or is not yet loaded, enables
/// units if unlinked, transitions cleanly onto or off socket activation without `EADDRINUSE`,
/// and restarts only when the unit or running binary changed.
const START_SERVICE_SCRIPT: &str = r#"
set -eu
changed=$1 pinned=$2 unit=$3 user=$4 linger_dir=$5 wants_dir=$6
socket_activation=$7 socket_unit=$8 sockets_wants_dir=$9
if [ ! -e "$linger_dir/$user" ]; then
    loginctl enable-linger "$user"
fi
if [ "$socket_activation" = 1 ]; then
    if [ "$changed" = 1 ]; then
        systemctl daemon-reload
    else
        load_state=$(systemctl show --property=LoadState --value -- "$unit" 2>/dev/null || true)
        socket_load=$(systemctl show --property=LoadState --value -- "$socket_unit" 2>/dev/null || true)
        if [ "$load_state" != loaded ] || [ "$socket_load" != loaded ]; then
            systemctl daemon-reload
        fi
    fi
    if [ ! -L "$sockets_wants_dir/$socket_unit" ]; then
        systemctl enable --no-reload --quiet -- "$socket_unit"
    fi
    if [ ! -L "$wants_dir/$unit" ]; then
        systemctl enable --no-reload --quiet -- "$unit"
    fi
    socket_active=$(systemctl show --property=ActiveState --value -- "$socket_unit" 2>/dev/null || true)
    props=$(systemctl show --property=ActiveState --property=MainPID -- "$unit")
    active=$(printf '%s\n' "$props" | sed -n 's/^ActiveState=//p')
    pid=$(printf '%s\n' "$props" | sed -n 's/^MainPID=//p')
    case "$pid" in
        ''|*[!0-9]*) printf 'invalid MainPID\n' >&2; exit 2 ;;
    esac
    if [ "$socket_active" != active ]; then
        if [ "$pid" -ne 0 ] || [ "$active" = active ]; then
            systemctl stop -- "$unit"
        fi
        systemctl start -- "$socket_unit"
        systemctl start -- "$unit"
    elif [ "$changed" = 1 ]; then
        systemctl restart -- "$unit"
    elif [ "$pid" -ne 0 ]; then
        exe=$(readlink -n "/proc/$pid/exe" 2>/dev/null || true)
        if [ "$exe" != "$pinned" ]; then
            systemctl restart -- "$unit"
        elif [ "$active" != active ]; then
            systemctl start -- "$unit"
        fi
    else
        systemctl start -- "$unit"
    fi
else
    socket_active=$(systemctl show --property=ActiveState --value -- "$socket_unit" 2>/dev/null || true)
    stopped_for_socket=0
    if [ "$socket_active" = active ]; then
        systemctl stop -- "$unit" "$socket_unit"
        stopped_for_socket=1
    fi
    if [ -L "$sockets_wants_dir/$socket_unit" ]; then
        systemctl disable --no-reload --quiet -- "$socket_unit"
    fi
    if [ "$changed" = 1 ] || [ "$stopped_for_socket" = 1 ]; then
        systemctl daemon-reload
    else
        load_state=$(systemctl show --property=LoadState --value -- "$unit" 2>/dev/null || true)
        if [ "$load_state" != loaded ]; then
            systemctl daemon-reload
        fi
    fi
    if [ ! -L "$wants_dir/$unit" ]; then
        systemctl enable --no-reload --quiet -- "$unit"
    fi
    if [ "$stopped_for_socket" = 1 ]; then
        systemctl start -- "$unit"
    elif [ "$changed" = 1 ]; then
        systemctl restart -- "$unit"
    else
        props=$(systemctl show --property=ActiveState --property=MainPID -- "$unit")
        active=$(printf '%s\n' "$props" | sed -n 's/^ActiveState=//p')
        pid=$(printf '%s\n' "$props" | sed -n 's/^MainPID=//p')
        case "$pid" in
            ''|*[!0-9]*) printf 'invalid MainPID\n' >&2; exit 2 ;;
        esac
        if [ "$pid" -ne 0 ]; then
            exe=$(readlink -n "/proc/$pid/exe" 2>/dev/null || true)
            if [ "$exe" != "$pinned" ]; then
                systemctl restart -- "$unit"
            elif [ "$active" != active ]; then
                systemctl start -- "$unit"
            fi
        else
            systemctl start -- "$unit"
        fi
    fi
fi
"#;

/// Provision the user manager before Conn starts so agents can run in transient scopes.
#[allow(clippy::too_many_arguments)]
fn start_service(
    unit_changed: bool,
    pinned_binary: &str,
    linger_dir: &str,
    wants_dir: &str,
    socket_activation: bool,
    sockets_wants_dir: &str,
    mut run: impl FnMut(u64, &[&str]) -> Result<String, String>,
) -> Result<(), String> {
    let changed = if unit_changed { "1" } else { "0" };
    let sock_flag = if socket_activation { "1" } else { "0" };
    run(
        65,
        &[
            "sh",
            "-c",
            START_SERVICE_SCRIPT,
            "sh",
            changed,
            pinned_binary,
            UNIT,
            USER,
            linger_dir,
            wants_dir,
            sock_flag,
            SOCKET_UNIT,
            sockets_wants_dir,
        ],
    )?;
    Ok(())
}

/// Whether the `conn` phase starts a new Instance's server or one that already ran. Only the Instance's own started
/// mark, written once its server first became ready, makes it existing: a copy holds its source's mark, so it starts
/// as new and needs the verified Conn Server release.
pub(crate) fn conn_server_use(started: bool) -> roles::runtime::ConnServerUse {
    if started {
        roles::runtime::ConnServerUse::ExistingInstance
    } else {
        roles::runtime::ConnServerUse::NewInstance
    }
}

/// The `conn` phase: ensures the host shared Conn Server is installed, writes the unit pointing at
/// `<runtime_root>/conn-server/current/conn-server` (plus `conn-server.socket` when supported),
/// starts/restarts the service against the resolved pinned binary, cleans up legacy
/// `/opt/conn-server` once confirmed running from the host runtime, publishes the proxy, and
/// marks the first ready start. Conn Server needs no project row: task threads launch on the workspace folder.
/// Answers `{environment_id, version}`.
pub fn start(
    ctx: &Context,
    project: &str,
    name: &str,
    id: u64,
    source: Option<u64>,
    conn: &Conn,
) -> Result<Value, String> {
    let s = ctx.roles.effective();
    // This start (re)starts the Conn Server onto the pinned Conn Server: an outcome recorded before says
    // nothing about it until the next reconciliation.
    ctx.deferred_conn_servers.forget(project, name);
    let client = Local::default();
    let mark_path = started_mark(id);
    let mark = FilePath::new(project, name, &mark_path).map_err(incus_error)?;
    let started = client
        .stat_file(mark, Instant::now() + Duration::from_secs(30))
        .map_err(incus_error)?
        .is_some();
    let (active_id, pinned_binary) =
        roles::runtime::ensure_host_conn_server(&s, conn_server_use(started))?;
    let socket_activation = binary_supports_socket_activation(Path::new(&pinned_binary));
    let jobs = build_jobs::read(&client, project, name)?;
    let environment_changed = sync_model_env(ctx, project, name)?;
    let identity_changed = write_orbit_instance(project, name, conn)?;
    let socket_changed = if socket_activation {
        write_socket_unit(&client, project, name)?
    } else {
        false
    };
    let changed = write_unit(
        &client,
        project,
        name,
        &unit_for_mode(&s, id, conn, jobs, socket_activation),
    )? || socket_changed
        || environment_changed;
    start_service(
        changed,
        &pinned_binary,
        "/var/lib/systemd/linger",
        "/etc/systemd/system/multi-user.target.wants",
        socket_activation,
        SOCKETS_WANTS_DIR,
        |secs, argv| exec(project, name, secs, argv),
    )?;
    if !socket_activation && remove_socket_unit_files(&client, project, name)? {
        let _ = exec(project, name, 30, &["systemctl", "daemon-reload"]);
    }
    if identity_changed && !changed {
        // A server that kept running re-reads its Orbit facts.
        signal_reload(project, name);
    }
    // Best-effort one-time cleanup of legacy per-container `/opt/conn-server` only after the
    // service is confirmed running from `<runtime_root>/conn-server/...`.
    if let Ok(Some(exe)) = running_service_exe(project, name) {
        cleanup_legacy_guest_install(&client, project, name, &roles::runtime::root(&s), &exe);
    }
    publish(project, name, conn)?;
    conn_guest::answers(conn.address())?;
    let environment = state_environment(&client, project, name, id)?;
    if let Some(src) = source.filter(|s| *s != id) {
        let src_dir = state_dir(src);
        let src_mark = started_mark(src);
        let deadline = Instant::now() + Duration::from_secs(15);
        let has_dir = client
            .stat_file(
                FilePath::new(project, name, &src_dir).map_err(incus_error)?,
                deadline,
            )
            .map_err(incus_error)?
            .is_some();
        let has_mark = client
            .stat_file(
                FilePath::new(project, name, &src_mark).map_err(incus_error)?,
                deadline,
            )
            .map_err(incus_error)?
            .is_some();
        if has_dir || has_mark {
            exec(project, name, 60, &["rm", "-rf", "--", &src_dir, &src_mark])?;
        }
    }
    // The server answered with its environment id: its first start succeeded.
    if !started {
        let owner = FileOwner {
            uid: AGENT_UID,
            gid: AGENT_UID,
            mode: 0o600,
        };
        put_file(&client, mark, owner, 2, &b"1\n"[..], 30)?;
    }
    Ok(json!({"environment_id": environment, "version": active_id}))
}

/// Rewrites `ExecStart=` in a `conn-server.service` unit from legacy `/opt/conn-server/current/conn-server`
/// (or another `.../conn-server/current/conn-server`) to `target_binary`, preserving `--base-dir`,
/// `--label`, and every other flag, environment variable, and line verbatim.
/// Returns `Some(updated)` only if the unit changed.
pub(crate) fn rewrite_unit_exec_start(unit_text: &str, target_binary: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(unit_text.len() + 32);
    for segment in unit_text.split_inclusive('\n') {
        let (line, newline) = match segment.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (segment, ""),
        };
        if let Some(rest) = line.strip_prefix("ExecStart=") {
            let rest = if rest.starts_with("/usr/bin/env PATH=") && rest.contains("/conn-login ") {
                rest.split_once("/conn-login ").map_or(rest, |(_, cmd)| cmd)
            } else {
                rest
            };
            let split_at = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let (binary, args) = rest.split_at(split_at);
            let is_conn_binary =
                binary == LEGACY_BINARY || binary.ends_with("/conn-server/current/conn-server");
            let command = service_command(target_binary);
            if is_conn_binary && line != format!("ExecStart={command}{args}") {
                out.push_str("ExecStart=");
                out.push_str(&command);
                out.push_str(args);
                out.push_str(newline);
                changed = true;
                continue;
            }
        }
        out.push_str(segment);
    }
    changed.then_some(out)
}

/// Rewrites the `ExecStartPost=` of a `conn-server.service` unit that asks the server another question than
/// [`ready_line`] does, preserving every other line verbatim. Returns `Some(updated)` only if the unit changed.
pub(crate) fn rewrite_unit_ready(unit_text: &str) -> Option<String> {
    let ready = ready_line();
    let asks_server = format!(" http://127.0.0.1:{PORT}/");
    let updated: String = unit_text
        .split_inclusive('\n')
        .map(|segment| {
            let line = segment.trim_end_matches('\n');
            if line.starts_with("ExecStartPost=") && line.contains(&asks_server) {
                segment.replace(line, &ready)
            } else {
                segment.to_owned()
            }
        })
        .collect();
    (updated != unit_text).then_some(updated)
}

/// Removes the `Environment=CONN_QUIC=0` that units carried while the node forwarded only TCP, preserving every
/// other line verbatim. Returns `Some(updated)` only if the unit changed.
pub(crate) fn rewrite_unit_quic(unit_text: &str) -> Option<String> {
    let updated: String = unit_text
        .split_inclusive('\n')
        .filter(|segment| segment.trim_end_matches('\n') != "Environment=CONN_QUIC=0")
        .collect();
    (updated != unit_text).then_some(updated)
}

/// Sets the unit's `Environment=CARGO_BUILD_JOBS=` to `jobs`, once, and adds it to a unit without one, preserving every
/// other line verbatim. Returns `Some(updated)` only if the unit changed.
pub(crate) fn rewrite_unit_build_jobs(unit_text: &str, jobs: u64) -> Option<String> {
    const SETTING: &str = "Environment=CARGO_BUILD_JOBS=";
    let wanted = format!("{SETTING}{jobs}\n");
    let mut set = !unit_text.lines().any(|line| line.starts_with(SETTING));
    let mut missing = set;
    let mut updated = String::with_capacity(unit_text.len() + wanted.len());
    for segment in unit_text.split_inclusive('\n') {
        if !segment.starts_with(SETTING) {
            updated.push_str(segment);
            if missing && segment.trim_end() == "[Service]" {
                updated.push_str(&wanted);
                missing = false;
            }
        } else if !set {
            updated.push_str(&wanted);
            set = true;
        }
    }
    (updated != unit_text).then_some(updated)
}

/// Rewrites `[Unit]` `After=` and `Requires=` lines in `conn-server.service` to add or remove
/// `conn-server.socket`, preserving every other line verbatim.
/// Returns `Some(updated)` only if the unit changed.
pub(crate) fn rewrite_unit_socket_activation(unit_text: &str, enable: bool) -> Option<String> {
    let mut changed = false;
    let mut in_unit_section = false;
    let mut saw_unit_section = false;
    let mut saw_after = false;
    let mut saw_requires = false;
    let mut out = String::with_capacity(unit_text.len() + 64);

    let flush_missing =
        |out: &mut String, changed: &mut bool, saw_after: bool, saw_requires: bool| {
            if enable {
                if !saw_after {
                    out.push_str(&format!("After={SOCKET_UNIT}\n"));
                    *changed = true;
                }
                if !saw_requires {
                    out.push_str(&format!("Requires={SOCKET_UNIT}\n"));
                    *changed = true;
                }
            }
        };

    for segment in unit_text.split_inclusive('\n') {
        let (line, newline) = match segment.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (segment, ""),
        };
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_unit_section {
                flush_missing(&mut out, &mut changed, saw_after, saw_requires);
            }
            in_unit_section = trimmed == "[Unit]";
            if in_unit_section {
                saw_unit_section = true;
            }
            out.push_str(segment);
            continue;
        }
        if in_unit_section {
            let directive = if let Some(rest) = line.strip_prefix("After=") {
                saw_after = true;
                Some(("After=", rest))
            } else if let Some(rest) = line.strip_prefix("Requires=") {
                saw_requires = true;
                Some(("Requires=", rest))
            } else {
                None
            };
            if let Some((prefix, rest)) = directive {
                let mut tokens: Vec<&str> = rest.split_whitespace().collect();
                let has_socket = tokens.contains(&SOCKET_UNIT);
                if enable && !has_socket {
                    tokens.push(SOCKET_UNIT);
                    out.push_str(prefix);
                    out.push_str(&tokens.join(" "));
                    out.push_str(newline);
                    changed = true;
                    continue;
                } else if !enable && has_socket {
                    tokens.retain(|t| *t != SOCKET_UNIT);
                    changed = true;
                    if !tokens.is_empty() {
                        out.push_str(prefix);
                        out.push_str(&tokens.join(" "));
                        out.push_str(newline);
                    }
                    continue;
                }
            }
        }
        out.push_str(segment);
    }

    if in_unit_section {
        if !out.is_empty() && !out.ends_with('\n') && enable && (!saw_after || !saw_requires) {
            out.push('\n');
        }
        flush_missing(&mut out, &mut changed, saw_after, saw_requires);
    } else if enable && !saw_unit_section {
        let prefix = format!("[Unit]\nAfter={SOCKET_UNIT}\nRequires={SOCKET_UNIT}\n\n");
        out.insert_str(0, &prefix);
        changed = true;
    }

    changed.then_some(out)
}

/// Whether `unit_text` already configures `conn-server.socket` in both `After=` and `Requires=`
/// inside `[Unit]`.
pub(crate) fn unit_has_socket_activation(unit_text: &str) -> bool {
    let mut in_unit_section = false;
    let mut has_after = false;
    let mut has_requires = false;
    for line in unit_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_unit_section = trimmed == "[Unit]";
            continue;
        }
        if !in_unit_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("After=") {
            has_after |= rest.split_whitespace().any(|t| t == SOCKET_UNIT);
        } else if let Some(rest) = line.strip_prefix("Requires=") {
            has_requires |= rest.split_whitespace().any(|t| t == SOCKET_UNIT);
        }
    }
    has_after && has_requires
}

/// Migrates a container's `conn-server.service` unit in place (without starting or restarting the
/// container) if its `ExecStart` still points at legacy `/opt/conn-server/current/conn-server`, its
/// `ExecStartPost` asks another path than `/health`, it turns QUIC off or its `CARGO_BUILD_JOBS` is not the one the
/// container's limits give ([`build_jobs`]).
/// When `socket_activation` is `Some(enabled)`, also converges `conn-server.socket` and the
/// service's `[Unit]` dependency lines to match `enabled`.
/// Returns `Ok(true)` if any unit file was modified.
pub(super) fn migrate_unit_for_mode(
    client: &Local,
    s: &roles::Settings,
    project: &str,
    name: &str,
    socket_activation: Option<bool>,
) -> Result<bool, String> {
    let path = FilePath::new(project, name, UNIT_PATH).map_err(incus_error)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut existing = Vec::new();
    let Some(_) = client
        .get_file(path, &mut existing, deadline)
        .map_err(incus_error)?
    else {
        return Ok(false);
    };
    let mut text = String::from_utf8_lossy(&existing).into_owned();
    let mut service_changed = false;
    let target_binary = runtime_binary(s);
    if let Some(updated) = rewrite_unit_exec_start(&text, &target_binary) {
        text = updated;
        service_changed = true;
    }
    if let Some(updated) = rewrite_unit_ready(&text) {
        text = updated;
        service_changed = true;
    }
    if let Some(updated) = rewrite_unit_quic(&text) {
        text = updated;
        service_changed = true;
    }
    let jobs = build_jobs::read(client, project, name)?;
    if let Some(updated) = rewrite_unit_build_jobs(&text, jobs) {
        text = updated;
        service_changed = true;
    }
    let mut socket_changed = false;
    if let Some(enabled) = socket_activation {
        if let Some(updated) = rewrite_unit_socket_activation(&text, enabled) {
            text = updated;
            service_changed = true;
        }
        if enabled {
            socket_changed = write_socket_unit(client, project, name)?;
        } else {
            socket_changed = remove_socket_unit_files(client, project, name)?;
        }
    }
    if service_changed {
        put_file(
            client,
            path,
            ROOT_FILE,
            text.len() as u64,
            text.as_bytes(),
            30,
        )?;
    }
    Ok(service_changed || socket_changed)
}

/// Migrates a container's `conn-server.service` `ExecStart=` in place (without altering socket
/// activation or restarting the container).
/// Returns `Ok(true)` if the unit file was rewritten.
pub(super) fn migrate_unit_if_needed(
    client: &Local,
    s: &roles::Settings,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    migrate_unit_for_mode(client, s, project, name, None)
}

/// Non-disruptive `ExecStart=`-only migration for a running container before active-turn probing.
pub(super) fn migrate_running_exec_start(
    s: &roles::Settings,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    migrate_unit_if_needed(&Local::default(), s, project, name)
}

/// Migrates a stopped container's `conn-server.service` (and companion `conn-server.socket` when
/// supported by the active host Conn Server) in place without starting it.
pub(super) fn migrate_stopped_unit(
    s: &roles::Settings,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    let socket_activation = roles::runtime::active_conn_server(Path::new(&roles::runtime::root(s)))
        .map(|(_, path)| binary_supports_socket_activation(&path));
    migrate_unit_for_mode(&Local::default(), s, project, name, socket_activation)
}

/// The environment id in the state folder the Instance's unit names, which its server made at its first start.
fn state_environment(client: &Local, project: &str, name: &str, id: u64) -> Result<String, String> {
    let file = format!("{}/userdata/environment-id", state_dir(id));
    read_unit_file(client, project, name, &file)
        .map(|text| text.trim().to_owned())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "conn.unready: the state folder names no environment".into())
}

/// Reads the live executable path (`/proc/$MainPID/exe`) of `conn-server.service` inside a running
/// container. Returns `Ok(None)` when the unit is not active or has no live `MainPID`.
const READ_SERVICE_EXE_SCRIPT: &str = r#"
set -eu
unit=$1
props=$(systemctl show --property=ActiveState --property=MainPID -- "$unit")
active=$(printf '%s\n' "$props" | sed -n 's/^ActiveState=//p')
pid=$(printf '%s\n' "$props" | sed -n 's/^MainPID=//p')
case "$active" in
    inactive|failed) exit 0 ;;
    active) test "$pid" -gt 0; readlink -n "/proc/$pid/exe" ;;
    *) exit 1 ;;
esac
"#;

fn running_service_exe(project: &str, name: &str) -> Result<Option<String>, String> {
    running_service_exe_with_limit(project, name, 15)
}

fn running_service_exe_with_limit(
    project: &str,
    name: &str,
    secs: u64,
) -> Result<Option<String>, String> {
    let out = exec(
        project,
        name,
        secs,
        &["sh", "-c", READ_SERVICE_EXE_SCRIPT, "sh", UNIT],
    )?;
    let exe = out.trim();
    Ok((!exe.is_empty()).then(|| exe.to_owned()))
}

fn service_started(project: &str, name: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let out = exec(
        project,
        name,
        15,
        &[
            "env",
            "TZ=UTC",
            "systemctl",
            "show",
            "--property=ExecMainStartTimestamp",
            "--value",
            "--",
            UNIT,
        ],
    )?;
    conn_guest::systemd_time(out.trim()).ok_or_else(|| "conn.conn_server_changed".into())
}

/// Prints the main process id of unit `$1` and `current` when it runs with the runtime `$2`'s `PATH` and `SHELL`,
/// without the retired `CONN_QUIC=0`, with `$4` as its `CARGO_BUILD_JOBS`, and with every development runtime parity
/// variable declared in `$3` (`90-<prefix>-runtime.conf`), else `old`. It inspects only these values and never prints the environment.
const SERVICE_ENVIRONMENT_SCRIPT: &str = r#"
set -eu
unit=$1 root=$2 runtime_conf=$3 jobs=$4
pid=$(systemctl show --property=MainPID --value -- "$unit")
test "$pid" -gt 0
env=/proc/$pid/environ
test -r "$env"
status=current
grep -zq "^PATH=$root/bin:" "$env" || { test "$?" -eq 1; status=old; }
grep -zFxq "SHELL=$root/conn-login" "$env" || { test "$?" -eq 1; status=old; }
if grep -zFxq "CONN_QUIC=0" "$env"; then status=old; else test "$?" -eq 1; fi
grep -zFxq "CARGO_BUILD_JOBS=$jobs" "$env" || { test "$?" -eq 1; status=old; }
if [ -n "$runtime_conf" ] && [ -r "$runtime_conf" ]; then
    if grep -Fq "ORBIT_TEST_NATS_SERVER=" "$runtime_conf"; then
        grep -zq "^ORBIT_TEST_NATS_SERVER=" "$env" || { test "$?" -eq 1; status=old; }
    fi
    if grep -Fq "CARGO_INCREMENTAL=0" "$runtime_conf"; then
        grep -zFxq "CARGO_INCREMENTAL=0" "$env" || { test "$?" -eq 1; status=old; }
    fi
    # Match Linux x86-64 app-dev Cargo parity from roles/instances.rs; gated on runtime_conf so
    # production and non-x86-64 configs without this entry are never marked old.
    cargo_flags="CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C link-arg=-fuse-ld=mold -C link-arg=-B$root/bin"
    if grep -Fq "$cargo_flags" "$runtime_conf"; then
        grep -zFxq "$cargo_flags" "$env" || { test "$?" -eq 1; status=old; }
    fi
    # All of the node's compiler cache or none of it (roles/instances.rs): each variable the file sets is the
    # server's too, and a server of a container that lost the cache no longer wraps rustc with it.
    wrapped=0
    for key in RUSTC_WRAPPER SCCACHE_WEBDAV_ENDPOINT SCCACHE_WEBDAV_DISABLE_CREATE_DIR SCCACHE_SKIP_CACHE_CHECK SCCACHE_SERVER_UDS; do
        want=$(sed -n "s|.* \($key=[^ ]*\).*|\1|p" "$runtime_conf")
        if [ -n "$want" ]; then
            wrapped=1
            grep -zFxq "$want" "$env" || { test "$?" -eq 1; status=old; }
        fi
    done
    if [ "$wrapped" -eq 0 ]; then
        if grep -zFxq "RUSTC_WRAPPER=$root/bin/sccache" "$env"; then status=old; else test "$?" -eq 1; fi
    fi
fi
echo "$pid $status"
"#;

fn service_environment(
    project: &str,
    name: &str,
    root: &str,
    runtime_conf: &str,
    jobs: u64,
) -> Result<(u32, bool), String> {
    service_environment_with(root, runtime_conf, jobs, |argv| {
        exec(project, name, 15, argv)
    })
}

/// The server's main process id and whether its live environment is the one its unit now sets.
fn service_environment_with(
    root: &str,
    runtime_conf: &str,
    jobs: u64,
    run: impl FnOnce(&[&str]) -> Result<String, String>,
) -> Result<(u32, bool), String> {
    let out = run(&[
        "sh",
        "-c",
        SERVICE_ENVIRONMENT_SCRIPT,
        "sh",
        UNIT,
        root,
        runtime_conf,
        &jobs.to_string(),
    ])?;
    let (pid, status) = out
        .trim()
        .split_once(' ')
        .ok_or("conn.conn_server_changed")?;
    let pid = pid.parse::<u32>().map_err(|_| "conn.conn_server_changed")?;
    match status {
        "current" => Ok((pid, true)),
        "old" => Ok((pid, false)),
        _ => Err("conn.conn_server_changed".into()),
    }
}

/// Whether the running server still holds an old process environment, which only an idle restart replaces.
pub(super) fn requires_environment_adoption(
    s: &roles::Settings,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    Ok(running_service_exe(project, name)?.is_some()
        && !service_environment(
            project,
            name,
            &roles::runtime::root(s),
            &roles::instances::runtime_conf_path(&s.prefix),
            build_jobs::read(&Local::default(), project, name)?,
        )?
        .1)
}

const SERVICE_CHANGED: &str = "conn.conn_server_changed";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RunningConnIdentity {
    boot_id: String,
    pid: u32,
    starttime: String,
    exe: String,
}

#[derive(Debug)]
struct RunningConnProbe {
    active_exe: Option<String>,
    pid: Option<u32>,
    boot_id: Option<String>,
    starttime: Option<String>,
    socket_active: bool,
    environment_current: bool,
    has_legacy_dir: bool,
}

impl RunningConnProbe {
    fn identity(&self) -> Option<RunningConnIdentity> {
        Some(RunningConnIdentity {
            boot_id: self.boot_id.clone()?,
            pid: self.pid?,
            starttime: self.starttime.clone()?,
            exe: self.active_exe.clone()?,
        })
    }

    fn parse(output: &str) -> Result<Self, String> {
        let invalid = SERVICE_CHANGED;
        let fields: Vec<_> = output.trim_end_matches('\n').split('\t').collect();
        let [pid, boot, start, status, socket, legacy, exe] = fields.as_slice() else {
            return Err(invalid.into());
        };
        let flag = |value: &str| match value {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => Err(invalid),
        };
        let mut probe = Self {
            active_exe: None,
            pid: None,
            boot_id: None,
            starttime: None,
            socket_active: flag(socket)?,
            environment_current: false,
            has_legacy_dir: flag(legacy)?,
        };
        if (*pid, *boot, *start, *status, *exe) == ("0", "-", "-", "inactive", "-") {
            return Ok(probe);
        }
        let pid = pid.parse::<u32>().map_err(|_| invalid)?;
        if pid == 0 || !exe.starts_with('/') || exe.contains('\n') {
            return Err(invalid.into());
        }
        probe.active_exe = Some((*exe).into());
        probe.pid = Some(pid);
        probe.environment_current = match *status {
            "current" => true,
            "old" => false,
            _ => return Err(invalid.into()),
        };
        // Missing optional process metadata prevents memoization, never service reconciliation.
        probe.boot_id = uuid::Uuid::parse_str(boot).ok().map(|_| (*boot).into());
        probe.starttime = start.parse::<u64>().ok().map(|_| (*start).into());
        Ok(probe)
    }
}

/// One guest exec. Only the environment verdict leaves the guest. The process name in
/// /proc/PID/stat can itself contain spaces and parentheses. After the last ") " the
/// first word is field 3 (state), so word 20 is field 22 (starttime).
const RUNNING_CONN_SCRIPT: &str = r#"
set -efu
unit=$1 root=$2 socket_unit=$3 legacy_root=$4 proc=$5 runtime_conf=$6 jobs=$7
legacy=0 socket=0
if [ -d "$legacy_root" ] && [ ! -L "$legacy_root" ]; then legacy=1; fi
if state=$(systemctl show --property=ActiveState --value -- "$socket_unit") && [ "$state" = active ]; then socket=1; fi
props=$(systemctl show --property=ActiveState --property=MainPID -- "$unit")
active=$(printf '%s\n' "$props" | sed -n 's/^ActiveState=//p')
pid=$(printf '%s\n' "$props" | sed -n 's/^MainPID=//p')
case "$active" in
    inactive|failed) pid=0 boot=- start=- status=inactive exe=- ;;
    active)
        test "$pid" -gt 0
        exe=$(readlink "$proc/$pid/exe")
        env=$proc/$pid/environ
        test -r "$env"
        status=current
        grep -zq "^PATH=$root/bin:" "$env" || { test "$?" -eq 1; status=old; }
        grep -zFxq "SHELL=$root/conn-login" "$env" || { test "$?" -eq 1; status=old; }
        if grep -zFxq "CONN_QUIC=0" "$env"; then status=old; else test "$?" -eq 1; fi
        grep -zFxq "CARGO_BUILD_JOBS=$jobs" "$env" || { test "$?" -eq 1; status=old; }
        if [ -n "$runtime_conf" ] && [ -r "$runtime_conf" ]; then
            if grep -Fq "ORBIT_TEST_NATS_SERVER=" "$runtime_conf"; then
                grep -zq "^ORBIT_TEST_NATS_SERVER=" "$env" || { test "$?" -eq 1; status=old; }
            fi
            if grep -Fq "CARGO_INCREMENTAL=0" "$runtime_conf"; then
                grep -zFxq "CARGO_INCREMENTAL=0" "$env" || { test "$?" -eq 1; status=old; }
            fi
            # Match Linux x86-64 app-dev Cargo parity from roles/instances.rs; gated on runtime_conf so
            # production and non-x86-64 configs without this entry are never marked old.
            cargo_flags="CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C link-arg=-fuse-ld=mold -C link-arg=-B$root/bin"
            if grep -Fq "$cargo_flags" "$runtime_conf"; then
                grep -zFxq "$cargo_flags" "$env" || { test "$?" -eq 1; status=old; }
            fi
            # All of the node's compiler cache or none of it (roles/instances.rs): each variable the file sets is the
            # server's too, and a server of a container that lost the cache no longer wraps rustc with it.
            wrapped=0
            for key in RUSTC_WRAPPER SCCACHE_WEBDAV_ENDPOINT SCCACHE_WEBDAV_DISABLE_CREATE_DIR SCCACHE_SKIP_CACHE_CHECK SCCACHE_SERVER_UDS; do
                want=$(sed -n "s|.* \($key=[^ ]*\).*|\1|p" "$runtime_conf")
                if [ -n "$want" ]; then
                    wrapped=1
                    grep -zFxq "$want" "$env" || { test "$?" -eq 1; status=old; }
                fi
            done
            if [ "$wrapped" -eq 0 ]; then
                if grep -zFxq "RUSTC_WRAPPER=$root/bin/sccache" "$env"; then status=old; else test "$?" -eq 1; fi
            fi
        fi
        boot=$(cat "$proc/sys/kernel/random/boot_id") || boot=-
        start=-
        if stat=$(cat "$proc/$pid/stat"); then
            case "$stat" in
                *") "*) set -- ${stat##*) }; start=${20:--} ;;
            esac
        fi ;;
    *) exit 1 ;;
esac
printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$pid" "$boot" "$start" "$status" "$socket" "$legacy" "$exe"
"#;

fn probe_running_conn_server(
    project: &str,
    name: &str,
    root: &str,
    runtime_conf: &str,
    jobs: u64,
) -> Result<RunningConnProbe, String> {
    let argv = [
        "sh",
        "-c",
        RUNNING_CONN_SCRIPT,
        "sh",
        UNIT,
        root,
        SOCKET_UNIT,
        LEGACY_ROOT,
        "/proc",
        runtime_conf,
        &jobs.to_string(),
    ];
    RunningConnProbe::parse(&exec(project, name, 15, &argv)?)
}

fn is_socket_unit_active(project: &str, name: &str) -> bool {
    exec(
        project,
        name,
        15,
        &[
            "systemctl",
            "show",
            "--property=ActiveState",
            "--value",
            "--",
            SOCKET_UNIT,
        ],
    )
    .map(|out| out.trim() == "active")
    .unwrap_or(false)
}

fn read_unit_file(client: &Local, project: &str, name: &str, file_path: &str) -> Option<String> {
    let path = FilePath::new(project, name, file_path).ok()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut buf = Vec::new();
    let owner = client.get_file(path, &mut buf, deadline).ok()??;
    let _ = owner;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// First-time idle cutover of a running container from direct TCP binding to systemd socket
/// activation: stops `conn-server.service` so port 3773 is released, enables & starts
/// `conn-server.socket`, and starts `conn-server.service` with `LISTEN_FDS=1`.
const ENABLE_SOCKET_ACTIVATION_SCRIPT: &str = r#"
set -eu
unit=$1 socket_unit=$2
systemctl daemon-reload
systemctl stop -- "$unit"
systemctl enable --now -- "$socket_unit"
systemctl start -- "$unit"
"#;

/// Safe rollback of a socket-activated container to a legacy Conn Server binary that does not support
/// `LISTEN_FDS`: stops both units and disables the socket unit before deleting its file.
const DISABLE_SOCKET_ACTIVATION_SCRIPT: &str = r#"
set -eu
unit=$1 socket_unit=$2
systemctl stop -- "$unit" "$socket_unit"
systemctl disable --no-reload --quiet -- "$socket_unit" 2>/dev/null || true
"#;

/// Whether `exe` (from `/proc/$MainPID/exe`) proves `conn-server.service` is running from the
/// shared host runtime `<runtime_root>/conn-server/...` rather than legacy `/opt/conn-server`.
pub(crate) fn running_from_runtime(exe: &str, runtime_root: &str) -> bool {
    let cleaned = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    let prefix = format!("{runtime_root}/{}/", roles::runtime::conn_server::DIR_NAME);
    cleaned.starts_with(&prefix) && !cleaned.starts_with(&format!("{LEGACY_ROOT}/"))
}

/// Best-effort one-time removal of legacy `/opt/conn-server` inside a running container, ONLY after
/// confirming `conn-server.service` is running from `<runtime_root>/conn-server/...` and
/// `/opt/conn-server` is a real directory (never following a symlink).
fn cleanup_legacy_guest_install(
    client: &Local,
    project: &str,
    name: &str,
    runtime_root: &str,
    exe: &str,
) {
    if !running_from_runtime(exe, runtime_root) {
        return;
    }
    let Ok(legacy) = FilePath::new(project, name, LEGACY_ROOT) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let Ok(Some(info)) = client.stat_file(legacy, deadline) else {
        return;
    };
    if info.kind != FileKind::Directory {
        return;
    }
    match client.delete_tree(legacy, deadline) {
        Ok(_) => {
            tracing::info!(
                %project,
                container = %name,
                "removed legacy guest /opt/conn-server after cutover to host runtime"
            );
        }
        Err(error) => {
            tracing::warn!(
                %project,
                container = %name,
                error = %incus_error(error),
                "failed to remove legacy guest /opt/conn-server; continuing"
            );
        }
    }
}

/// Decision for active-turn-safe Conn Server reconciliation on a running container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconcileDecision {
    /// Service is not active or has no live MainPID.
    NotRunning,
    /// Already running the host's active Conn Server binary.
    UpToDate,
    /// Running an older binary and confirmed idle (`active_turns == 0`); safe to restart.
    RestartNow,
    /// Running an older binary, but active turns are running; defer restart.
    DeferBusy(usize),
    /// Running an older binary, and active-turn probe failed (fail-closed); defer restart.
    DeferProbeFailed,
}

/// Pure decision logic for active-turn-safe restart of a running container's Conn Server.
#[cfg(test)]
pub(crate) fn decide_conn_server_reconcile(
    active_exe: Option<&str>,
    expected_exe: &str,
    probe: impl FnOnce() -> Result<TurnActivity, String>,
) -> (ReconcileDecision, Option<String>) {
    decide_conn_server_reconcile_with_socket(active_exe, expected_exe, true, probe)
}

/// Pure decision logic for active-turn-safe reconciliation of a running container's Conn Server,
/// accounting for both binary drift and systemd socket-activation cutover/rollback.
pub(crate) fn decide_conn_server_reconcile_with_socket(
    active_exe: Option<&str>,
    expected_exe: &str,
    socket_converged: bool,
    probe: impl FnOnce() -> Result<TurnActivity, String>,
) -> (ReconcileDecision, Option<String>) {
    let Some(exe) = active_exe else {
        return (ReconcileDecision::NotRunning, None);
    };
    if exe == expected_exe && socket_converged {
        return (ReconcileDecision::UpToDate, None);
    }
    match probe() {
        Ok(TurnActivity::Idle) => (ReconcileDecision::RestartNow, None),
        Ok(TurnActivity::Active(count)) => (ReconcileDecision::DeferBusy(count), None),
        Err(error) => (ReconcileDecision::DeferProbeFailed, Some(error)),
    }
}

/// Issues a short-lived `orchestration:read` session and probes the running Conn Server for active
/// turns, immediately logging out the temporary session. Fails closed on any error.
/// Uses `running_exe` (the live daemon's binary) when available so a newly published Conn Server CLI
/// never migrates or diverges from an older live daemon's `--base-dir`.
fn probe_active_turns(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    running_exe: Option<&str>,
) -> Result<TurnActivity, String> {
    let at = published(project, name)?;
    let started = service_started(project, name)?;
    conn_guest::with_provider_session(
        at,
        &|a| cli_with_exe(s, project, name, id, running_exe, a, None),
        |token| {
            // The published port must lead to the server of this state folder: another one's idle threads say nothing.
            let expected = state_environment(&Local::default(), project, name, id)?;
            if conn_guest::session_environment(at, token)? != expected {
                return Err("conn.environment_mismatch".into());
            }
            Ok(match conn_guest::idle_for_adoption(at, token, started)? {
                AdoptionCheck::Idle => TurnActivity::Idle,
                AdoptionCheck::Active | AdoptionCheck::Inconclusive => TurnActivity::Active(1),
            })
        },
    )
}

/// Outcome of reconciling a running container's Conn Server against the host's active Conn Server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnServerReconcileOutcome {
    /// The host has no complete active Conn Server to compare against (missing, corrupt or unreadable install).
    NoHostConnServer,
    /// `conn-server.service` is not running.
    NotRunning,
    /// Already running the host's active Conn Server `target` with converged socket activation.
    UpToDate {
        target: String,
        identity: Option<RunningConnIdentity>,
    },
    /// Confirmed idle and restarted onto the host's active Conn Server `target`.
    Restarted {
        target: String,
        identity: Option<RunningConnIdentity>,
    },
    /// Runs an older Conn Server than `target`; the restart waits (never forced on a busy Conn Server).
    Deferred {
        target: String,
        reason: DeferReason,
        identity: Option<RunningConnIdentity>,
    },
}

/// Why a Conn Server's restart onto the host's active Conn Server waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferReason {
    /// Active turns are running.
    Busy,
    /// The active-turn probe failed, so the Conn Server is treated as busy (fail-closed).
    ProbeFailed,
}

impl ConnServerReconcileOutcome {
    // Process identity stays local. Only the reconciliation state and target go to the Hub.
    pub(super) fn into_identity(self) -> Option<RunningConnIdentity> {
        match self {
            Self::NoHostConnServer | Self::NotRunning => None,
            Self::UpToDate { identity, .. }
            | Self::Restarted { identity, .. }
            | Self::Deferred { identity, .. } => identity,
        }
    }

    /// What the Orbit Agent reports for the Instance: `None` when there is nothing to compare
    /// (no host Conn Server, or the Conn Server is not running).
    pub(crate) fn observation(&self) -> Option<InstanceConnServer> {
        let (state, target) = match self {
            Self::NoHostConnServer | Self::NotRunning => return None,
            Self::UpToDate { target, .. } | Self::Restarted { target, .. } => {
                (InstanceConnServerState::Current, target)
            }
            Self::Deferred {
                target,
                reason: DeferReason::Busy,
                ..
            } => (InstanceConnServerState::DeferredBusy, target),
            Self::Deferred {
                target,
                reason: DeferReason::ProbeFailed,
                ..
            } => (InstanceConnServerState::DeferredProbeFailed, target),
        };
        Some(InstanceConnServer {
            state,
            target: Some(target.clone()),
        })
    }
}

/// What the Orbit Agent reports for an Instance whose Conn Server reconciliation failed. The error itself
/// stays in the log: it may name paths or units, and the report carries states only.
pub(crate) fn failed_conn_server_observation() -> InstanceConnServer {
    InstanceConnServer {
        state: InstanceConnServerState::Failed,
        target: None,
    }
}

/// Records the outcome of one Conn Server reconciliation of the running container `(project, name)`, in
/// its container run `run` ([`incus::running_since`]), in `conn_servers`: a deferred Conn Server joins
/// the background sweep, and every other outcome leaves it. A failed reconciliation is reported as
/// failed and keeps the sweep membership it had.
pub(crate) fn record_conn_server_outcome(
    conn_servers: &conn_guest::DeferredConnServerSet,
    project: &str,
    name: &str,
    outcome: Result<&ConnServerReconcileOutcome, &str>,
    run: Option<String>,
) {
    match outcome {
        Ok(outcome) => {
            if matches!(outcome, ConnServerReconcileOutcome::Deferred { .. }) {
                conn_servers.insert(project, name);
            } else {
                conn_servers.remove(project, name);
            }
            conn_servers.observe(project, name, outcome.observation(), run);
        }
        Err(_) => conn_servers.observe(project, name, Some(failed_conn_server_observation()), run),
    }
}

/// The current run of the container `(project, name)`, to record a Conn Server outcome against; `None`
/// when it cannot be read, which keeps the outcome reported for as long as the container runs.
pub(crate) fn container_run(project: &str, name: &str) -> Option<String> {
    incus::running_since(project, name).ok().flatten()
}

/// Return the live process identity with the outcome so wake can reuse the probe.
pub(super) fn reconcile_running_conn_server(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    needs_daemon_reload: bool,
) -> Result<ConnServerReconcileOutcome, String> {
    let active = roles::runtime::active_conn_server(Path::new(&roles::runtime::root(s)));
    reconcile_against_install(s, project, name, id, needs_daemon_reload, active)
}

/// Reconciles a running container's `conn-server.service` against the host's active Conn Server:
/// 1. Adds the `conn-udp` device if it is missing or differs ([`backfill_udp`]), rewrites an outdated unit in
///    place ([`migrate_unit_for_mode`]) and runs non-disruptive `systemctl daemon-reload`.
/// 2. Compares `/proc/$MainPID/exe` against the host's resolved active Conn Server binary, checks
///    whether systemd socket activation (`conn-server.socket`) matches the binary's capability, and checks the
///    process environment ([`RUNNING_CONN_SCRIPT`]).
/// 3. If older, its environment is old or socket activation needs cutover/rollback, probes for active turns (fail-closed):
///    defers restart if busy or probe fails; only when confirmed idle (`active_turns == 0`),
///    converges `conn-server.socket` if needed and restarts seamlessly (`systemctl restart` once
///    socket-activated), verifies health, and removes legacy `/opt/conn-server` if present.
fn reconcile_against_install(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    needs_daemon_reload: bool,
    active: Option<(String, PathBuf)>,
) -> Result<ConnServerReconcileOutcome, String> {
    let runtime_root = roles::runtime::root(s);
    let runtime_conf = roles::instances::runtime_conf_path(&s.prefix);
    let Some((active_id, expected_path)) = active else {
        return Ok(ConnServerReconcileOutcome::NoHostConnServer);
    };
    let expected_exe = expected_path.to_string_lossy();
    let socket_supported = binary_supports_socket_activation(&expected_path);
    let client = Local::default();
    backfill_udp(project, name)?;
    if migrate_unit_if_needed(&client, s, project, name)? || needs_daemon_reload {
        exec(project, name, 30, &["systemctl", "daemon-reload"])?;
    }
    let jobs = build_jobs::read(&client, project, name)?;
    let mut probe = probe_running_conn_server(project, name, &runtime_root, &runtime_conf, jobs)?;
    let socket_active = probe.socket_active;
    let service_has_socket = read_unit_file(&client, project, name, UNIT_PATH)
        .is_some_and(|text| unit_has_socket_activation(&text));
    let socket_file_text = read_unit_file(&client, project, name, SOCKET_UNIT_PATH);
    let socket_converged = if socket_supported {
        socket_active
            && service_has_socket
            && socket_file_text.as_deref() == Some(socket_unit().as_str())
    } else {
        !socket_active && !service_has_socket && socket_file_text.is_none()
    };
    let (decision, probe_error) = decide_conn_server_reconcile_with_socket(
        probe.active_exe.as_deref(),
        &expected_exe,
        socket_converged && probe.environment_current,
        || probe_active_turns(s, project, name, id, probe.active_exe.as_deref()),
    );
    let outcome = match decision {
        ReconcileDecision::NotRunning => ConnServerReconcileOutcome::NotRunning,
        ReconcileDecision::UpToDate => ConnServerReconcileOutcome::UpToDate {
            target: active_id,
            identity: probe.identity(),
        },
        ReconcileDecision::RestartNow => {
            // The idle check applies only to the same process, with the same environment.
            let check =
                probe_running_conn_server(project, name, &runtime_root, &runtime_conf, jobs)?;
            if check.active_exe != probe.active_exe
                || check.pid != probe.pid
                || check.environment_current != probe.environment_current
                || check.boot_id != probe.boot_id
                || check.starttime != probe.starttime
            {
                return Err(SERVICE_CHANGED.into());
            }
            if !probe.environment_current && socket_converged {
                // An earlier pass may have rewritten the unit and ended before systemd read it.
                exec(project, name, 30, &["systemctl", "daemon-reload"])?;
                exec(project, name, 65, &["systemctl", "try-restart", "--", UNIT])?;
            } else if socket_supported {
                if socket_converged {
                    // Already socket-activated: `conn-server.socket` stays open across restart.
                    exec(project, name, 65, &["systemctl", "restart", "--", UNIT])?;
                } else {
                    migrate_unit_for_mode(&client, s, project, name, Some(true))?;
                    if socket_active {
                        exec(project, name, 30, &["systemctl", "daemon-reload"])?;
                        exec(
                            project,
                            name,
                            30,
                            &[
                                "systemctl",
                                "enable",
                                "--no-reload",
                                "--quiet",
                                "--",
                                SOCKET_UNIT,
                            ],
                        )?;
                        exec(project, name, 65, &["systemctl", "restart", "--", UNIT])?;
                    } else {
                        exec(
                            project,
                            name,
                            75,
                            &[
                                "sh",
                                "-c",
                                ENABLE_SOCKET_ACTIVATION_SCRIPT,
                                "sh",
                                UNIT,
                                SOCKET_UNIT,
                            ],
                        )?;
                    }
                }
            } else if socket_converged {
                exec(project, name, 65, &["systemctl", "restart", "--", UNIT])?;
            } else {
                // Roll back socket activation cleanly before starting a legacy binary so it never
                // collides with `conn-server.socket` on port 3773 (`EADDRINUSE`).
                exec(
                    project,
                    name,
                    30,
                    &[
                        "sh",
                        "-c",
                        DISABLE_SOCKET_ACTIVATION_SCRIPT,
                        "sh",
                        UNIT,
                        SOCKET_UNIT,
                    ],
                )?;
                migrate_unit_for_mode(&client, s, project, name, Some(false))?;
                exec(project, name, 30, &["systemctl", "daemon-reload"])?;
                exec(project, name, 65, &["systemctl", "start", "--", UNIT])?;
            }
            conn_guest::answers(published(project, name)?)?;
            let restarted =
                probe_running_conn_server(project, name, &runtime_root, &runtime_conf, jobs)?;
            if !restarted.environment_current || restarted.pid == probe.pid {
                return Err("conn.provider_path_pending".into());
            }
            probe = restarted;
            tracing::info!(
                instance = id,
                conn_server = %active_id,
                socket_activation = socket_supported,
                "restarted idle Conn Server onto host runtime Conn Server"
            );
            ConnServerReconcileOutcome::Restarted {
                target: active_id,
                identity: probe.identity(),
            }
        }
        ReconcileDecision::DeferBusy(count) => {
            tracing::info!(
                instance = id,
                active_turns = count,
                target = %active_id,
                "deferring Conn Server restart: active turns in progress"
            );
            ConnServerReconcileOutcome::Deferred {
                target: active_id,
                identity: probe.identity(),
                reason: DeferReason::Busy,
            }
        }
        ReconcileDecision::DeferProbeFailed => {
            tracing::warn!(
                instance = id,
                error = probe_error.as_deref().unwrap_or("unknown"),
                target = %active_id,
                "deferring Conn Server restart: active-turn probe failed (fail-closed)"
            );
            ConnServerReconcileOutcome::Deferred {
                target: active_id,
                identity: probe.identity(),
                reason: DeferReason::ProbeFailed,
            }
        }
    };
    if matches!(
        outcome,
        ConnServerReconcileOutcome::UpToDate { .. } | ConnServerReconcileOutcome::Restarted { .. }
    ) && probe.has_legacy_dir
        && let Some(exe) = probe.active_exe.as_deref()
    {
        cleanup_legacy_guest_install(&client, project, name, &runtime_root, exe);
    }
    Ok(outcome)
}

/// Acquires `instance_lock::try_hold` (preserving hibernation idle activity) for `id` and runs
/// `work`. Returns [`DeferredSweepStep::KeepDeferred`] without blocking if another order holds
/// the instance right now.
fn with_deferred_instance_lock(
    id: u64,
    work: impl FnOnce() -> DeferredSweepStep,
) -> DeferredSweepStep {
    let Some(mut guard) = instance_lock::try_hold(id) else {
        return DeferredSweepStep::KeepDeferred;
    };
    guard.preserve_activity();
    work()
}

/// Checks one deferred `(project, name)` container under `ctx.running` and `instance_lock`.
/// Never holds `role::lock`, preserving strict lock ordering with `prune_after_reconcile`.
fn sweep_one_deferred_container(
    ctx: &Context,
    s: &roles::Settings,
    project: &str,
    name: &str,
) -> DeferredSweepStep {
    let Some(id) = name
        .strip_prefix("instance-")
        .and_then(|raw| raw.parse::<u64>().ok())
    else {
        return DeferredSweepStep::NotRunning;
    };
    let Some(_running_hold) = ctx.running.hold() else {
        return DeferredSweepStep::KeepDeferred;
    };
    with_deferred_instance_lock(id, || match incus::instance(project, name) {
        Ok(Some(found)) if found.status == "Running" => {
            let outcome = reconcile_running_conn_server(s, project, name, id, false);
            let run = container_run(project, name);
            if let Err(error) = &outcome {
                tracing::warn!(
                    instance = id,
                    %project,
                    container = %name,
                    %error,
                    "deferred Conn Server reconciliation failed; will retry on next sweep"
                );
            }
            deferred_sweep_step(&ctx.deferred_conn_servers, project, name, outcome, run)
        }
        Ok(_) => {
            ctx.deferred_conn_servers.observe(project, name, None, None);
            DeferredSweepStep::NotRunning
        }
        Err(error) => {
            tracing::warn!(
                instance = id,
                %project,
                container = %name,
                %error,
                "deferred Conn Server sweep could not inspect container status; will retry"
            );
            DeferredSweepStep::KeepDeferred
        }
    })
}

/// Reports the sweep's reconciliation `outcome` for `(project, name)` and tells the sweep what to do
/// with the container: a failed reconciliation is reported failed and retried on the next sweep, so
/// it stays deferred.
fn deferred_sweep_step(
    conn_servers: &conn_guest::DeferredConnServerSet,
    project: &str,
    name: &str,
    outcome: Result<ConnServerReconcileOutcome, String>,
    run: Option<String>,
) -> DeferredSweepStep {
    conn_servers.observe(
        project,
        name,
        match &outcome {
            Ok(outcome) => outcome.observation(),
            Err(_) => Some(failed_conn_server_observation()),
        },
        run,
    );
    match outcome {
        Ok(ConnServerReconcileOutcome::Restarted { .. }) => DeferredSweepStep::Restarted,
        Ok(ConnServerReconcileOutcome::UpToDate { .. }) => DeferredSweepStep::UpToDate,
        Ok(
            ConnServerReconcileOutcome::NotRunning | ConnServerReconcileOutcome::NoHostConnServer,
        ) => DeferredSweepStep::NotRunning,
        Ok(ConnServerReconcileOutcome::Deferred { .. }) | Err(_) => DeferredSweepStep::KeepDeferred,
    }
}

/// Runs one blocking sweep pass over `ctx.deferred_conn_servers`.
/// All per-instance locks drop before `prune_after_reconcile` acquires `role::lock`.
fn sweep_deferred_conn_servers(ctx: &Context, shutdown: &tokio::sync::watch::Receiver<bool>) {
    let s = ctx.roles.effective();
    sweep_deferred_conn_servers_with(
        &ctx.deferred_conn_servers,
        || *shutdown.borrow(),
        |project, name| sweep_one_deferred_container(ctx, &s, project, name),
        || {
            if let Some(_running_hold) = ctx.running.hold() {
                roles::runtime::prune_after_reconcile(&s);
            }
        },
    );
}

/// Background task that lazily swaps deferred Conn Servers once their active turns finish.
///
/// Parks with zero polling while `ctx.deferred_conn_servers` is empty; wakes when a container defers
/// during `reconcile_running_conn_server`, re-checks deferred containers every 30 s, and prunes
/// superseded Conn Server directories as soon as the set drains back to empty.
pub(crate) async fn run_deferred_conn_server_sweep(
    ctx: std::sync::Arc<Context>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let deferred = std::sync::Arc::clone(&ctx.deferred_conn_servers);
    let sweep_shutdown = shutdown.clone();
    run_deferred_conn_server_sweep_with(
        deferred,
        DEFERRED_CONN_SERVER_SWEEP_INTERVAL,
        shutdown,
        move || {
            let sweep_ctx = std::sync::Arc::clone(&ctx);
            let sweep_stop = sweep_shutdown.clone();
            async move {
                let _ = tokio::task::spawn_blocking(move || {
                    sweep_deferred_conn_servers(&sweep_ctx, &sweep_stop);
                })
                .await;
            }
        },
    )
    .await;
}

/// Runs Conn as its service user without recording its output in Incus logs.
fn agent_command(
    client: &Local,
    project: &str,
    name: &str,
    deadline: Instant,
    args: &[&str],
) -> Result<Zeroizing<String>, String> {
    let argv: Vec<String> = ["/usr/bin/env", "HOME=/home/agent", "USER=agent"]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let output = client
        .exec(
            project,
            name,
            &LocalCommand {
                argv: &argv,
                uid: AGENT_UID,
                gid: AGENT_UID,
                cwd: HOME,
                stdin: None,
                max_output: MAX_ANSWER as usize,
            },
            deadline,
        )
        .map_err(|error| format!("conn-server exec: {}", error.code))?;
    let stdout = Zeroizing::new(output.stdout);
    let _stderr = Zeroizing::new(output.stderr);
    if output.code != 0 {
        return Err(format!("conn-server exited with {}", output.code));
    }
    let answer = std::str::from_utf8(&stdout).map_err(|_| "conn-server returned invalid UTF-8")?;
    Ok(Zeroizing::new(answer.to_owned()))
}

/// Selects the Conn Server CLI binary to invoke inside a container:
/// 1. If `conn-server.service` is live and `running_exe` is a non-`(deleted)` `conn-server` path
///    under `<runtime_root>/conn-server/` or `/opt/conn-server/`, use that exact running binary so
///    we never run a newer CLI against an older live daemon's `--base-dir`.
/// 2. Otherwise prefer `<runtime_root>/conn-server/current/conn-server` when present in the
///    container, falling back to legacy `/opt/conn-server/current/conn-server` on pre-migration
///    containers.
pub(crate) fn select_cli_binary(
    running_exe: Option<&str>,
    runtime_root: &str,
    runtime_bin: &str,
    runtime_bin_exists: impl FnOnce() -> bool,
) -> String {
    if let Some(exe) = running_exe
        && !exe.is_empty()
        && !exe.ends_with(" (deleted)")
    {
        let path = Path::new(exe);
        let safe_path = path
            .components()
            .all(|c| !matches!(c, std::path::Component::ParentDir));
        let trusted_prefix = exe.starts_with(&format!(
            "{runtime_root}/{}/",
            roles::runtime::conn_server::DIR_NAME
        )) || exe.starts_with(&format!("{LEGACY_ROOT}/"));
        let is_conn_binary = path.file_name().and_then(|n| n.to_str())
            == Some(roles::runtime::conn_server::BINARY_NAME);
        if safe_path && trusted_prefix && is_conn_binary {
            return exe.to_owned();
        }
    }
    if runtime_bin_exists() {
        runtime_bin.to_owned()
    } else {
        LEGACY_BINARY.to_owned()
    }
}

fn container_has_runtime_binary(
    client: &Local,
    project: &str,
    name: &str,
    preferred: &str,
    deadline: Option<Instant>,
) -> bool {
    let limit = Instant::now() + Duration::from_secs(10);
    let end = deadline.unwrap_or(limit).min(limit);
    if let Ok(path) = FilePath::new(project, name, preferred)
        && let Ok(stat) = client.stat_file(path, end)
    {
        return stat.is_some();
    }
    Path::new(preferred).exists()
}

fn resolve_cli_binary_with_exe(
    client: &Local,
    s: &roles::Settings,
    project: &str,
    name: &str,
    running_exe: Option<&str>,
    deadline: Option<Instant>,
) -> String {
    let runtime_root = roles::runtime::root(s);
    let preferred = runtime_binary(s);
    select_cli_binary(running_exe, &runtime_root, &preferred, || {
        container_has_runtime_binary(client, project, name, &preferred, deadline)
    })
}

// Incus accepts whole-second limits for the service and device lookups.
fn remaining_secs(deadline: Instant) -> Result<u64, String> {
    let secs = deadline.saturating_duration_since(Instant::now()).as_secs();
    if secs == 0 {
        return Err("conn-server lookup: timed out".into());
    }
    Ok(secs)
}

/// Runs the server's CLI on the Instance's own state folder, matching the live daemon's binary
/// version whenever `conn-server.service` is running.
fn cli(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    args: &[&str],
    deadline: Option<Instant>,
) -> Result<Zeroizing<String>, String> {
    let secs = deadline
        .map(remaining_secs)
        .transpose()?
        .unwrap_or(15)
        .min(15);
    let running_exe = running_service_exe_with_limit(project, name, secs)
        .ok()
        .flatten();
    cli_with_exe(s, project, name, id, running_exe.as_deref(), args, deadline)
}

fn cli_with_exe(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    running_exe: Option<&str>,
    args: &[&str],
    deadline: Option<Instant>,
) -> Result<Zeroizing<String>, String> {
    let client = Local::default();
    let binary = resolve_cli_binary_with_exe(&client, s, project, name, running_exe, deadline);
    let state = state_dir(id);
    let mut argv = vec![binary.as_str()];
    argv.extend_from_slice(args);
    argv.extend(["--base-dir", state.as_str()]);
    let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
    if Instant::now() >= deadline {
        return Err("conn-server exec: timed out".into());
    }
    agent_command(&client, project, name, deadline, &argv)
}

/// The container, refused unless it runs: a frozen or stopped Instance serves no session.
fn running(ctx: &Context, id: u64) -> Result<Option<(String, String)>, String> {
    let project = project_of(&ctx.roles, id)?;
    let name = container_name(id);
    match container_status(&project, &name)?.as_deref() {
        None => Ok(None),
        Some("Running") => Ok(Some((project, name))),
        Some(status) => Err(format!(
            "conn.environment_asleep: instance {id} is {}; wake it first",
            status.to_lowercase()
        )),
    }
}

fn container_status(project: &str, name: &str) -> Result<Option<String>, String> {
    #[cfg(test)]
    if let Some(status) = TEST_CONTAINER_STATUS.get() {
        return Ok(status.map(str::to_owned));
    }
    Ok(incus::instance(project, name)?.map(|found| found.status))
}

#[cfg(test)]
thread_local! {
    /// The status [`container_status`] answers on this thread in place of Incus.
    static TEST_CONTAINER_STATUS: std::cell::Cell<Option<Option<&'static str>>> =
        const { std::cell::Cell::new(None) };
}

/// Session orders on this thread find a container with `status`, or none.
#[cfg(test)]
pub(crate) fn test_container_status(status: Option<&'static str>) {
    TEST_CONTAINER_STATUS.set(Some(status));
}

/// `conn.session_issue`: a session that lasts until revoked, with the server's default scopes. A session an earlier run
/// left under the same subject goes first. Answers `{session_id, sealed}`, `sealed` holding `{"token"}`.
pub fn session_issue(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: IssueParams = parse(params)?;
    p.check()?;
    let _instance = instance_lock::hold(p.instance_id);
    let (project, name) = running(ctx, p.instance_id)?.ok_or_else(|| {
        format!(
            "conn.environment_missing: instance {} has no container",
            p.instance_id
        )
    })?;
    let id = p.instance_id;
    conn_guest::session_issue(
        &|args, end| cli(&ctx.roles, &project, &name, id, args, Some(end)),
        &p,
    )
}

/// `conn.session_revoke` ([`conn_guest::session_revoke`]) on the Instance's container. A container that is gone holds
/// none.
pub fn session_revoke(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: RevokeParams = parse(params)?;
    p.check()?;
    let _instance = instance_lock::hold(p.instance_id);
    let Some((project, name)) = running(ctx, p.instance_id)? else {
        return Ok(p.none_held());
    };
    let id = p.instance_id;
    let deadline = conn_guest::session_deadline();
    conn_guest::session_revoke(
        &|args, end| cli(&ctx.roles, &project, &name, id, args, Some(end)),
        &|| published_with_limit(&project, &name, remaining_secs(deadline)?),
        &p,
        deadline,
    )
}

#[derive(PartialEq, Eq)]
struct ProviderReadyStamp {
    identity: RunningConnIdentity,
    drivers: Vec<conn_guest::Driver>,
}

// Instance orders serialize mutations for a guest. Never hold the map across guest or HTTP I/O.
type ProviderCache = HashMap<(String, String), ProviderReadyStamp>;
static PROVIDER_READY: LazyLock<Mutex<ProviderCache>> = LazyLock::new(Mutex::default);

fn provider_cache() -> std::sync::MutexGuard<'static, ProviderCache> {
    PROVIDER_READY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn invalidate_providers(project: &str, name: &str) {
    provider_cache().remove(&(project.to_owned(), name.to_owned()));
}

fn refresh_with_cache(
    project: &str,
    name: &str,
    available: &[conn_guest::Driver],
    force: bool,
    identity: Option<RunningConnIdentity>,
    probe: impl FnOnce() -> Result<RunningConnProbe, String>,
    refresh: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<bool, String> {
    if available.is_empty() {
        invalidate_providers(project, name);
        return Ok(false);
    }
    let identity = match identity {
        Some(identity) => identity,
        None => {
            let probe = probe().inspect_err(|_| invalidate_providers(project, name))?;
            let Some(identity) = probe.identity() else {
                invalidate_providers(project, name);
                return probe.active_exe.as_deref().map_or(Ok(false), refresh);
            };
            identity
        }
    };
    let mut drivers = available.to_vec();
    drivers.sort_unstable();
    let stamp = ProviderReadyStamp { identity, drivers };
    let key = (project.to_owned(), name.to_owned());
    {
        let mut cache = provider_cache();
        if !force && cache.get(&key) == Some(&stamp) {
            return Ok(false);
        }
        // A failed refresh (including a forced one) must leave no earlier success behind.
        cache.remove(&key);
    }
    let refreshed = refresh(&stamp.identity.exe)?;
    provider_cache().insert(key, stamp);
    Ok(refreshed)
}

/// Issues a short-lived `orchestration:read` session on a running Instance's Conn Server, checks whether any enabled
/// host-installed agent CLI still reports `installed != true` (or `force` after runtime CLI publication), triggers a
/// non-disruptive provider refresh only when needed, and immediately logs out the temporary session.
pub(super) fn refresh_providers_if_needed(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    available_drivers: &[conn_guest::Driver],
    force: bool,
) -> Result<bool, String> {
    refresh_providers_with_identity(s, project, name, id, available_drivers, force, None)
}

/// Reuse the process observed by reconciliation, including a replacement after an idle restart.
pub(super) fn refresh_providers_with_identity(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    available_drivers: &[conn_guest::Driver],
    force: bool,
    identity: Option<RunningConnIdentity>,
) -> Result<bool, String> {
    refresh_with_cache(
        project,
        name,
        available_drivers,
        force,
        identity,
        || {
            probe_running_conn_server(
                project,
                name,
                &roles::runtime::root(s),
                &roles::instances::runtime_conf_path(&s.prefix),
                build_jobs::read(&Local::default(), project, name)?,
            )
        },
        |exe| {
            let at = published(project, name)?;
            conn_guest::answers(at)?;
            conn_guest::with_provider_session(
                at,
                &|a| cli_with_exe(s, project, name, id, Some(exe), a, None),
                |token| {
                    conn_guest::refresh_providers_if_needed(at, token, available_drivers, force)
                },
            )
        },
    )
}

/// Refuses the first turn on a new thread while the approved version of the CLI its provider runs is not active on the
/// node: after a failed download the links still name the withdrawn one. The Hub keeps the turn and sends it again; the
/// provider rollout installs the CLI meanwhile.
pub(crate) fn require_managed_cli(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    provider: &str,
) -> Result<(), String> {
    let approved = orbit_agent::provider_cli::approved_pins(std::path::Path::new(&s.state));
    let active = approved_drivers(
        roles::runtime::installed_agent_drivers(s),
        approved.as_ref(),
    );
    if active.len() == roles::runtime::AgentCli::ALL.len() {
        return Ok(());
    }
    let exe = running_service_exe(project, name)?
        .ok_or("conn.unavailable: the Instance's Conn Server is not running")?;
    let at = published(project, name)?;
    let missing = conn_guest::with_provider_session(
        at,
        &|a| cli_with_exe(s, project, name, id, Some(&exe), a, None),
        |token| conn_guest::read_missing_cli(at, token, &active, provider),
    )?;
    missing_cli_refusal(missing)
}

/// The drivers whose active release is the approved one. Without an approved set every active one counts.
fn approved_drivers(
    active: Vec<conn_guest::Driver>,
    approved: Option<&[orbit_agent::provider_cli::Pin; 4]>,
) -> Vec<conn_guest::Driver> {
    let Some(pins) = approved else {
        return active;
    };
    active
        .into_iter()
        .filter(|(driver, version)| {
            pins.iter()
                .any(|pin| pin.cli.driver() == *driver && pin.version == *version)
        })
        .collect()
}

fn missing_cli_refusal(missing: Option<roles::runtime::AgentCli>) -> Result<(), String> {
    missing.map_or(Ok(()), |cli| {
        Err(format!(
            "conn.provider_cli_missing: the node has not installed the approved {} CLI yet",
            cli.folder()
        ))
    })
}

pub(crate) enum RelayPurpose {
    Task(Access),
    Annotation,
}

/// Read status and the published address together, without starting or thawing the guest.
pub(crate) fn relay_session(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    purpose: RelayPurpose,
) -> Result<Session, String> {
    let read =
        incus::read(project, name)?.ok_or("conn.environment_missing: no Instance on this node")?;
    session_for(&read, purpose, &|args| {
        cli(s, project, name, id, args, None)
    })
}

fn session_for(
    read: &incus::ExpandedInstance,
    purpose: RelayPurpose,
    cli: conn_guest::Cli<'_>,
) -> Result<Session, String> {
    let access = match purpose {
        RelayPurpose::Task(access) if super::github::restricted(read) => access,
        RelayPurpose::Task(_) => {
            return Err("conn.environment_missing: no restricted Instance on this node".into());
        }
        RelayPurpose::Annotation if read.status == "Running" => Access::Prompt,
        RelayPurpose::Annotation => {
            return Err("conn.unavailable: the Instance is not running".into());
        }
    };
    let address = published_address(read)
        .ok_or("conn.environment_missing: the Instance publishes no Conn Server")?;
    conn_guest::relay_session(cli, format!("http://{address}"), access)
}

/// Converges an inactive container's systemd units before `ensure_ready` starts `conn-server.service`.
///
/// When rolling back (`!socket_supported`) on a container that just booted with a previously
/// enabled `conn-server.socket`, stops and disables `conn-server.socket` BEFORE removing the
/// socket unit files and reloading systemd so port 3773 is released and the legacy binary never
/// hits `EADDRINUSE`.
fn converge_inactive_before_start(
    socket_supported: bool,
    socket_active: bool,
    socket_unit_present: bool,
    mut migrate_unit: impl FnMut(bool) -> Result<bool, String>,
    mut run: impl FnMut(u64, &[&str]) -> Result<String, String>,
) {
    if socket_supported {
        if migrate_unit(true).unwrap_or(false) {
            let _ = run(30, &["systemctl", "daemon-reload"]);
        }
        let _ = run(
            30,
            &[
                "systemctl",
                "enable",
                "--no-reload",
                "--quiet",
                "--",
                SOCKET_UNIT,
            ],
        );
    } else {
        let stopped_socket = if socket_active || socket_unit_present {
            let _ = run(
                30,
                &[
                    "sh",
                    "-c",
                    DISABLE_SOCKET_ACTIVATION_SCRIPT,
                    "sh",
                    UNIT,
                    SOCKET_UNIT,
                ],
            );
            true
        } else {
            false
        };
        let migrated = migrate_unit(false).unwrap_or(false);
        if stopped_socket || migrated {
            let _ = run(30, &["systemctl", "daemon-reload"]);
        }
    }
}

fn converge_inactive_conn_server(s: &roles::Settings, project: &str, name: &str) {
    if let Some((_, expected_path)) =
        roles::runtime::active_conn_server(Path::new(&roles::runtime::root(s)))
    {
        let client = Local::default();
        let socket_supported = binary_supports_socket_activation(&expected_path);
        let socket_active = !socket_supported && is_socket_unit_active(project, name);
        let socket_unit_present =
            !socket_supported && read_unit_file(&client, project, name, SOCKET_UNIT_PATH).is_some();
        converge_inactive_before_start(
            socket_supported,
            socket_active,
            socket_unit_present,
            |enabled| migrate_unit_for_mode(&client, s, project, name, Some(enabled)),
            |secs, argv| exec(project, name, secs, argv),
        );
    }
}

/// Reconciles a resumed Conn Server or starts an inactive one, then checks that it answers on its
/// published address. The wake order already holds the Instance lock. The `conn-udp` device comes first, so it is
/// there before a server that starts here offers QUIC.
pub(super) fn ensure_ready(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    conn_servers: &conn_guest::DeferredConnServerSet,
) -> Result<Option<RunningConnIdentity>, String> {
    let active = roles::runtime::active_conn_server(Path::new(&roles::runtime::root(s)));
    let reconcile = should_reconcile(active.is_some(), || {
        backfill_udp(project, name)?;
        running_service_exe(project, name)
    });
    ensure_ready_with(
        conn_servers,
        (project, name),
        reconcile,
        || {
            let outcome = reconcile_against_install(s, project, name, id, false, active);
            (outcome, container_run(project, name))
        },
        || converge_inactive_conn_server(s, project, name),
        |argv| exec(project, name, 75, argv),
        || conn_guest::answers(published(project, name)?),
    )
}

// With a host install, reconciliation itself backfills UDP and discovers a stopped service.
fn should_reconcile(
    host_active: bool,
    fallback: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<bool, String> {
    Ok(host_active || fallback()?.is_some())
}

/// Reconciles the Conn Server of a container that a wake resumed: `node.converge` skips a frozen one, so it still runs
/// as it was before an update of the node. A busy Conn Server joins the background sweep.
pub(super) fn reconcile_resumed(
    s: &roles::Settings,
    project: &str,
    name: &str,
    id: u64,
    conn_servers: &conn_guest::DeferredConnServerSet,
) -> Result<Option<RunningConnIdentity>, String> {
    reconcile_recorded(conn_servers, (project, name), || {
        let outcome = reconcile_running_conn_server(s, project, name, id, false);
        (outcome, container_run(project, name))
    })
    .map(ConnServerReconcileOutcome::into_identity)
}

/// Runs `reconcile` and records its outcome for the background sweep and the node's report.
pub(super) fn reconcile_recorded(
    conn_servers: &conn_guest::DeferredConnServerSet,
    (project, name): (&str, &str),
    reconcile: impl FnOnce() -> (Result<ConnServerReconcileOutcome, String>, Option<String>),
) -> Result<ConnServerReconcileOutcome, String> {
    let (outcome, run) = reconcile();
    record_conn_server_outcome(
        conn_servers,
        project,
        name,
        outcome.as_ref().map_err(String::as_str),
        run,
    );
    outcome
}

/// Before a wake boots a stopped container: its current unit and its `conn-udp` device.
pub(super) fn prepare_boot(s: &roles::Settings, project: &str, name: &str) -> Result<(), String> {
    migrate_stopped_unit(s, project, name)?;
    backfill_udp(project, name)
}

fn ensure_ready_with(
    conn_servers: &conn_guest::DeferredConnServerSet,
    (project, name): (&str, &str),
    reconcile_first: Result<bool, String>,
    reconcile: impl FnOnce() -> (Result<ConnServerReconcileOutcome, String>, Option<String>),
    converge_inactive: impl FnOnce(),
    start: impl FnOnce(&[&str]) -> Result<String, String>,
    environment: impl FnOnce() -> Result<(), String>,
) -> Result<Option<RunningConnIdentity>, String> {
    let unready = |error: String| {
        if error.starts_with("conn.unready:") {
            error
        } else {
            format!("conn.unready: {error}")
        }
    };
    let (inactive, identity) = if reconcile_first.map_err(unready)? {
        let outcome =
            reconcile_recorded(conn_servers, (project, name), reconcile).map_err(unready)?;
        (
            matches!(outcome, ConnServerReconcileOutcome::NotRunning),
            outcome.into_identity(),
        )
    } else {
        (true, None)
    };
    if inactive {
        converge_inactive();
        start(&["systemctl", "start", "--", UNIT])
            .map_err(|error| format!("conn.unready: conn-server.service did not start: {error}"))?;
    }
    environment().map_err(unready)?;
    Ok(identity)
}

/// Where the container's proxy device publishes the server on the node.
fn published(project: &str, name: &str) -> Result<SocketAddrV4, String> {
    published_with_limit(project, name, 30)
}

fn published_with_limit(project: &str, name: &str, secs: u64) -> Result<SocketAddrV4, String> {
    let read = incus::read_with_limit(project, name, secs)?
        .ok_or_else(|| format!("container {name} not found"))?;
    published_address(&read)
        .ok_or_else(|| format!("conn.environment_missing: {name} publishes no Conn Server"))
}

fn published_address(read: &incus::ExpandedInstance) -> Option<SocketAddrV4> {
    read.expanded_devices
        .get(DEVICE)?
        .get("listen")?
        .strip_prefix("tcp:")?
        .parse()
        .ok()
}

#[cfg(test)]
pub(super) mod tests {
    use orbit_agent::conn_guest::session_id;

    use super::*;

    #[test]
    fn a_cli_left_on_the_withdrawn_version_is_not_available_to_a_new_thread() {
        use orbit_agent::provider_cli::{AgentCli, Pin};
        let pins = AgentCli::ALL.map(|cli| Pin {
            cli,
            version: "2.0.0".to_owned(),
            artifact: serde_json::from_value(json!({
                "url": "https://releases.test/cli.tgz",
                "sha256": "0".repeat(64),
            }))
            .unwrap(),
        });
        let active = AgentCli::ALL.map(|cli| {
            let version = if cli == AgentCli::Grok {
                "1.0.0"
            } else {
                "2.0.0"
            };
            (cli.driver(), version.to_owned())
        });
        let available = approved_drivers(active.to_vec(), Some(&pins));
        assert_eq!(available.len(), AgentCli::ALL.len() - 1);
        assert!(
            !available
                .iter()
                .any(|(driver, _)| *driver == AgentCli::Grok.driver())
        );
        assert_eq!(approved_drivers(active.to_vec(), None), active);
    }

    #[test]
    fn annotation_deliver_linux_lookup_accepts_ordinary_instances_only_for_delivery() {
        let mut guest: incus::ExpandedInstance = serde_json::from_value(json!({
            "status": "Running",
            "expanded_devices": {"conn": {"listen": "tcp:127.0.0.1:4801"}}
        }))
        .unwrap();
        let issue = |args: &[&str]| {
            assert!(args.contains(&"orchestration:operate"));
            Ok(Zeroizing::new(
                r#"{"sessionId":"0b6f1f0e-3c2a-4b8e-9d4f-2a1b3c4d5e6f","token":"fake"}"#.to_owned(),
            ))
        };
        let refuse = |_: &[&str]| unreachable!("an ineligible guest must never execute the CLI");
        for access in [Access::Observe, Access::Prompt] {
            assert!(session_for(&guest, RelayPurpose::Task(access), &refuse).is_err());
        }
        session_for(&guest, RelayPurpose::Annotation, &issue).unwrap();
        guest
            .config
            .insert("user.orbit.restricted_guest".into(), "true".into());
        session_for(&guest, RelayPurpose::Annotation, &issue).unwrap();
        session_for(&guest, RelayPurpose::Task(Access::Prompt), &issue).unwrap();

        for status in ["Stopped", "Frozen"] {
            guest.status = status.into();
            assert!(session_for(&guest, RelayPurpose::Annotation, &refuse).is_err());
        }
    }

    fn conn() -> Conn {
        Conn {
            listen: Ipv4Addr::new(10, 44, 0, 10),
            port: 4801,
            label: "feature.shop".into(),
            title: "Shop".into(),
            project_id: None,
            instance_id: None,
            project_slug: None,
            instance_name: None,
            node_name: None,
            url: None,
        }
    }

    /// The `conn` order the Hub sends for Instance `instance_id` named `name` on `node`.
    fn order(instance_id: u64, name: &str, node: &str, url: Option<&str>) -> Conn {
        serde_json::from_value(json!({
            "listen": "10.44.0.10", "port": 4801, "label": format!("{name}.shop"),
            "title": "Shop \"Main\" $HOME \\ 50%", "project_id": 12, "instance_id": instance_id,
            "project_slug": "shop", "instance_name": name, "node_name": node, "url": url,
        }))
        .unwrap()
    }

    /// Conn Server's `parse_orbit_instance` and `orbit_project_name` (`conn-server/src/environment.rs`), line for line,
    /// so the rendered file is proved against the reader's contract. Answers the parsed facts by key.
    fn conn_server_parse(text: &str) -> Option<BTreeMap<&'static str, String>> {
        use std::collections::HashMap;
        let fields: HashMap<_, _> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim(), value.trim()))
            .collect();
        let field = |name| fields.get(name).copied().filter(|value| !value.is_empty());
        let id = |name| {
            let value = field(name)?;
            if value.starts_with('0') || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let number = value.parse::<i64>().ok()?;
            (number <= 9_007_199_254_740_991).then_some(number)
        };
        let project_name = |value: &str| -> Option<String> {
            let Some(quoted) = value.strip_prefix('"') else {
                return Some(value.to_owned());
            };
            let mut chars = quoted.strip_suffix('"')?.chars();
            let mut name = String::new();
            while let Some(ch) = chars.next() {
                name.push(match ch {
                    '\\' => match chars.next()? {
                        ch @ ('\\' | '"' | '$') => ch,
                        'n' => '\n',
                        'r' => '\r',
                        _ => return None,
                    },
                    '"' => return None,
                    ch => ch,
                });
            }
            (!name.trim().is_empty()).then_some(name)
        };
        let mut out = BTreeMap::new();
        out.insert("project_id", id("ORBIT_PROJECT_ID")?.to_string());
        out.insert("instance_id", id("ORBIT_INSTANCE_ID")?.to_string());
        let url =
            field("ORBIT_URL").filter(|v| v.starts_with("https://") || v.starts_with("http://"));
        for (key, value) in [
            ("project_slug", field("ORBIT_PROJECT").map(str::to_owned)),
            (
                "project_name",
                field("ORBIT_PROJECT_NAME").and_then(project_name),
            ),
            ("instance_name", field("ORBIT_INSTANCE").map(str::to_owned)),
            ("node_name", field("ORBIT_NODE").map(str::to_owned)),
            ("url", url.map(str::to_owned)),
        ] {
            if let Some(value) = value {
                out.insert(key, value);
            }
        }
        Some(out)
    }

    #[test]
    fn the_orbit_instance_file_names_the_instance_as_conn_server_reads_it() {
        let file = order(345, "feature-x", "shark", Some("https://x.shop.orbit"))
            .orbit_instance_file()
            .unwrap();
        assert_eq!(
            file,
            "# Managed by Orbit.\nORBIT_PROJECT_ID=12\nORBIT_INSTANCE_ID=345\nORBIT_PROJECT=shop\n\
             ORBIT_PROJECT_NAME=\"Shop \\\"Main\\\" \\$HOME \\\\ 50%\"\nORBIT_INSTANCE=feature-x\n\
             ORBIT_NODE=shark\nORBIT_URL=https://x.shop.orbit\n"
        );
        let parsed = conn_server_parse(&file).unwrap();
        assert_eq!(parsed["project_id"], "12");
        assert_eq!(parsed["instance_id"], "345");
        assert_eq!(parsed["project_slug"], "shop");
        assert_eq!(parsed["project_name"], "Shop \"Main\" $HOME \\ 50%");
        assert_eq!(parsed["instance_name"], "feature-x");
        assert_eq!(parsed["node_name"], "shark");
        assert_eq!(parsed["url"], "https://x.shop.orbit");
        assert!(!file.contains("APP_URL"), "never merged with instance.env");
    }

    #[test]
    fn project_names_with_shell_syntax_and_newlines_round_trip_unexpanded() {
        for name in [
            "Shop",
            "$(rm -rf /) `id` ${HOME}",
            "a\\nb \"quoted\" 'single'",
            "line\nbreak\rreturn",
            "  padded  ",
            "#hash = equals",
            "Ünïcødé ✓",
        ] {
            let conn = Conn {
                title: name.into(),
                ..order(7, "t", "n", None)
            };
            let file = conn.orbit_instance_file().unwrap();
            assert_eq!(file.lines().count(), 7, "{name:?} stays on one line");
            assert_eq!(
                conn_server_parse(&file).unwrap()["project_name"],
                name,
                "{name:?}"
            );
        }
        // A blank name or one with other control characters is left out; the ids still parse.
        for name in ["   ", "bell\u{7}"] {
            let conn = Conn {
                title: name.into(),
                ..order(7, "t", "n", None)
            };
            let file = conn.orbit_instance_file().unwrap();
            assert!(!file.contains("ORBIT_PROJECT_NAME"), "{name:?}");
            assert_eq!(conn_server_parse(&file).unwrap()["instance_id"], "7");
        }
    }

    #[test]
    fn the_url_is_optional_and_only_http_or_https() {
        let none = order(8, "t", "n", None).orbit_instance_file().unwrap();
        assert!(!none.contains("ORBIT_URL"));
        assert!(!conn_server_parse(&none).unwrap().contains_key("url"));
        for bad in [
            "ftp://x",
            "https://a b",
            "x.shop.orbit",
            "https://x\nORBIT_INSTANCE_ID=1",
        ] {
            let file = order(8, "t", "n", Some(bad)).orbit_instance_file().unwrap();
            assert!(!file.contains("ORBIT_URL"), "{bad:?}");
            assert_eq!(conn_server_parse(&file).unwrap()["instance_id"], "8");
        }
    }

    #[test]
    fn an_order_without_ids_writes_no_file_and_older_orders_still_parse() {
        let old: Conn = serde_json::from_value(json!({
            "listen": "10.44.0.10", "port": 4801, "label": "feature.shop", "title": "Shop",
        }))
        .unwrap();
        old.check().unwrap();
        assert_eq!(old.orbit_instance_file(), None);
        // Zero is not a positive id.
        assert_eq!(
            Conn {
                instance_id: Some(0),
                ..order(1, "t", "n", None)
            }
            .orbit_instance_file(),
            None
        );
        // Optional facts that would break a line are left out, never written raw.
        let file = Conn {
            instance_name: Some("x\nORBIT_INSTANCE_ID=1".into()),
            node_name: Some(" padded".into()),
            ..order(9, "t", "n", None)
        }
        .orbit_instance_file()
        .unwrap();
        assert!(!file.contains("ORBIT_INSTANCE="));
        assert!(!file.contains("ORBIT_NODE"));
        assert_eq!(conn_server_parse(&file).unwrap()["instance_id"], "9");
    }

    /// A copy's file replaces its seed's whole: nothing of the default's id or name survives.
    #[test]
    fn a_copy_overwrites_the_default_instance_file_it_inherited() {
        let seed = order(3, "default", "shark", Some("https://shop.orbit"))
            .orbit_instance_file()
            .unwrap();
        let copy = order(345, "task-746", "shark", None)
            .orbit_instance_file()
            .unwrap();
        assert_ne!(seed, copy);
        let parsed = conn_server_parse(&copy).unwrap();
        assert_eq!(parsed["instance_id"], "345");
        assert_eq!(parsed["instance_name"], "task-746");
        assert!(!parsed.contains_key("url"), "not the default's URL");
        assert!(!copy.contains("ORBIT_INSTANCE_ID=3\n"));
        assert!(!copy.contains("default"));
    }

    /// A transfer's destination order names the new node; the rest of the identity stays.
    #[test]
    fn a_transfer_names_the_destination_node() {
        let source = order(345, "feature-x", "shark", Some("https://x.shop.orbit"));
        let moved = order(345, "feature-x", "beast", Some("https://x.shop.orbit"));
        let (before, after) = (
            conn_server_parse(&source.orbit_instance_file().unwrap()).unwrap(),
            conn_server_parse(&moved.orbit_instance_file().unwrap()).unwrap(),
        );
        assert_eq!(before["node_name"], "shark");
        assert_eq!(after["node_name"], "beast");
        let mut rest = after.clone();
        rest.insert("node_name", "shark".into());
        assert_eq!(rest, before);
    }

    #[test]
    fn with_orbit_url_replaces_only_the_url_line() {
        let file = order(345, "feature-x", "shark", Some("https://old.shop.orbit"))
            .orbit_instance_file()
            .unwrap();
        let renamed = with_orbit_url(&file, Some("https://new.shop.orbit"));
        assert_eq!(
            renamed,
            file.replace("https://old.shop.orbit", "https://new.shop.orbit")
        );
        let dropped = with_orbit_url(&file, None);
        assert_eq!(
            dropped,
            file.replace("ORBIT_URL=https://old.shop.orbit\n", "")
        );
        assert_eq!(
            with_orbit_url(&renamed, Some("https://new.shop.orbit")),
            renamed
        );
        let added = with_orbit_url(&dropped, Some("https://new.shop.orbit"));
        assert_eq!(
            conn_server_parse(&added).unwrap()["url"],
            "https://new.shop.orbit"
        );
    }

    /// A container for `dev_env::apply`: its files by path, whether it runs, what ran and how often Conn was told to
    /// reload.
    struct Container {
        files: BTreeMap<String, String>,
        running: bool,
        reloads: usize,
    }

    impl super::super::dev_env::Target for Container {
        fn write(&mut self, path: &str, content: &str) -> Result<bool, String> {
            Ok(self.files.insert(path.into(), content.into()).as_deref() != Some(content))
        }
        fn running(&mut self) -> Result<bool, String> {
            Ok(self.running)
        }
        fn run(&mut self, _argv: &[&str]) -> Result<(), String> {
            Ok(())
        }
        fn read(&mut self, path: &str) -> Result<Option<String>, String> {
            Ok(self.files.get(path).cloned())
        }
        fn reload_conn(&mut self) {
            self.reloads += 1;
        }
    }

    #[test]
    fn wake_waits_before_signaling_a_changed_conn_url() {
        use super::super::dev_env::{self, DevEnv};
        let file = order(345, "feature-x", "test", Some("https://old.shop.orbit"))
            .orbit_instance_file()
            .unwrap();
        let mut target = Container {
            files: BTreeMap::from([(ORBIT_INSTANCE_PATH.to_owned(), file)]),
            running: true,
            reloads: 0,
        };
        let mut apply = |domain: &str| {
            dev_env::apply_with_ready(
                "orbit",
                &mut target,
                &DevEnv {
                    domain: Some(domain.into()),
                    ..DevEnv::default()
                },
                &mut || Err("waiting for systemd".into()),
            )
        };
        apply("old.shop.orbit").unwrap();
        assert_eq!(apply("new.shop.orbit").unwrap_err(), "waiting for systemd");
        assert_eq!(target.reloads, 0);
        assert!(target.files[ORBIT_INSTANCE_PATH].contains("ORBIT_URL=https://old.shop.orbit\n"));
        let retry = DevEnv {
            domain: Some("new.shop.orbit".into()),
            ..DevEnv::default()
        };
        dev_env::apply("orbit", &mut target, &retry).unwrap();
        assert_eq!(target.reloads, 1);
    }

    /// A rename's (or a Route change's) `instance.dev_env` points `ORBIT_URL` at the new domain beside `instance.env`,
    /// and tells a running Conn Server to reload; the two files stay apart.
    #[test]
    fn a_rename_rewrites_the_orbit_url_and_reloads_a_running_server() {
        use super::super::dev_env::{self, DevEnv};
        let file = order(345, "feature-x", "shark", Some("https://old.shop.orbit"))
            .orbit_instance_file()
            .unwrap();
        let mut c = Container {
            files: BTreeMap::from([(ORBIT_INSTANCE_PATH.to_owned(), file.clone())]),
            running: true,
            reloads: 0,
        };
        let env = |domain: &str| DevEnv {
            domain: Some(domain.into()),
            ..DevEnv::default()
        };
        dev_env::apply("orbit", &mut c, &env("new.shop.orbit")).unwrap();
        let rewritten = &c.files[ORBIT_INSTANCE_PATH];
        assert_eq!(
            conn_server_parse(rewritten).unwrap()["url"],
            "https://new.shop.orbit"
        );
        assert_eq!(rewritten, &file.replace("old.shop.orbit", "new.shop.orbit"));
        assert!(!rewritten.contains("APP_URL"));
        assert!(!c.files["/etc/orbit/instance.env"].contains("ORBIT_INSTANCE_ID"));
        assert_eq!(c.reloads, 1);
        // The same domain again changes nothing and signals nothing.
        dev_env::apply("orbit", &mut c, &env("new.shop.orbit")).unwrap();
        assert_eq!(c.reloads, 1);

        // A sleeping container gets the file on wake without a signal; one without the file gets none.
        c.running = false;
        dev_env::apply("orbit", &mut c, &env("later.shop.orbit")).unwrap();
        assert!(c.files[ORBIT_INSTANCE_PATH].contains("ORBIT_URL=https://later.shop.orbit\n"));
        assert_eq!(c.reloads, 1);
        let mut bare = Container {
            files: BTreeMap::new(),
            running: true,
            reloads: 0,
        };
        dev_env::apply("orbit", &mut bare, &env("x.shop.orbit")).unwrap();
        assert!(!bare.files.contains_key(ORBIT_INSTANCE_PATH));
        assert_eq!(bare.reloads, 0);
    }

    #[test]
    fn only_conn_servers_after_0_4_0_get_sighup() {
        for yes in [
            "conn-server 0.4.1 (upstream server 1 contract, contract digest abc)",
            "conn-server 0.7.7",
            "conn-server 1.0.0-rc.1 (x)",
        ] {
            assert!(reloads_on_sighup(yes), "{yes}");
        }
        for no in [
            "conn-server 0.4.0",
            "conn-server 0.3.9 (x)",
            "other 0.9.0",
            "",
            "conn-server x.y",
        ] {
            assert!(!reloads_on_sighup(no), "{no}");
        }
    }

    /// A semver Conn Server folder an earlier agent installed from the retired embedded pin.
    const LEGACY_SEMVER_CONN_SERVER: &str = "0.7.5";

    /// A complete Conn Server install under `<root>/conn-server/<id>`, with `current` pointing at it when `active`.
    fn conn_server_tree(root: &Path, id: &str, active: bool) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = root.join(roles::runtime::conn_server::DIR_NAME).join(id);
        for (rel, exec) in [
            ("conn-server", true),
            ("chrome.json", false),
            ("sdk-host/index.mjs", false),
            ("sdk-host/drivers/claude.mjs", false),
            (
                "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                false,
            ),
        ] {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"ok").unwrap();
            if exec {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        if active {
            let current = root
                .join(roles::runtime::conn_server::DIR_NAME)
                .join("current");
            let _ = std::fs::remove_file(&current);
            std::os::unix::fs::symlink(id, current).unwrap();
        }
    }

    fn verified(sha256: &str) -> orbit_proto::conn_server::ConnServerIdentity {
        orbit_proto::conn_server::ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: sha256.to_owned(),
            bytes: 4096,
        }
    }

    #[test]
    fn new_instance_creation_fails_visibly_without_verified_conn_server_release() {
        use roles::runtime::ConnServerUse;
        use roles::runtime::conn_server::resolve_host_conn_server;

        // Without its own started mark the server never ran: the create starts a new Instance.
        assert_eq!(conn_server_use(false), ConnServerUse::NewInstance);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let digest = "d".repeat(64);

        // A cold node with no verified release: a named error, never the embedded pin.
        let err = resolve_host_conn_server(&root, None, ConnServerUse::NewInstance).unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_missing:"),
            "{err}"
        );

        // A legacy semver or earlier commit-keyed install stays stale for a new Instance.
        conn_server_tree(&root, LEGACY_SEMVER_CONN_SERVER, true);
        let err = resolve_host_conn_server(&root, None, ConnServerUse::NewInstance).unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_missing:"),
            "{err}"
        );
        conn_server_tree(&root, &"a".repeat(40), true);
        let err = resolve_host_conn_server(&root, None, ConnServerUse::NewInstance).unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_missing:"),
            "{err}"
        );

        // The pinned release whose download or checksum failed was never installed or activated.
        let err =
            resolve_host_conn_server(&root, Some(&verified(&digest)), ConnServerUse::NewInstance)
                .unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_unverified:"),
            "{err}"
        );
        assert!(err.contains(&digest), "{err}");
        assert!(
            err.contains(&"a".repeat(40)),
            "names the stale active install: {err}"
        );

        // Installed but not active (a half-finished converge) is refused too.
        conn_server_tree(&root, &digest, false);
        let err =
            resolve_host_conn_server(&root, Some(&verified(&digest)), ConnServerUse::NewInstance)
                .unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_unverified:"),
            "{err}"
        );

        // An invalid persisted identity is not a verified release.
        let err =
            resolve_host_conn_server(&root, Some(&verified("short")), ConnServerUse::NewInstance)
                .unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_unverified:"),
            "{err}"
        );

        // Through the `conn` phase's entry point too: nothing installs and the error stays named.
        let s = roles::tests::settings("orbit-no-conn-server-release");
        assert!(s.conn_server.is_none());
        let err =
            roles::runtime::ensure_host_conn_server(&s, ConnServerUse::NewInstance).unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_missing:"),
            "{err}"
        );
        assert!(!Path::new(&roles::runtime::root(&s)).exists());

        // Only the verified, active digest install starts a new Instance.
        conn_server_tree(&root, &digest, true);
        let (id, binary) =
            resolve_host_conn_server(&root, Some(&verified(&digest)), ConnServerUse::NewInstance)
                .unwrap();
        assert_eq!(id, digest);
        assert!(binary.ends_with(format!("conn-server/{digest}/conn-server")));
    }

    #[test]
    fn existing_instance_restart_succeeds_without_hub_conn_server_release() {
        use roles::runtime::ConnServerUse;
        use roles::runtime::conn_server::resolve_host_conn_server;

        // The Instance's own started mark means its server already ran: a restart, not a new Instance.
        assert_eq!(conn_server_use(true), ConnServerUse::ExistingInstance);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");

        // A cold node installs nothing for an existing Instance either: it fails closed with the named error.
        let err =
            resolve_host_conn_server(&root, None, ConnServerUse::ExistingInstance).unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_missing:"),
            "{err}"
        );
        let err = resolve_host_conn_server(
            &root,
            Some(&verified(&"f".repeat(64))),
            ConnServerUse::ExistingInstance,
        )
        .unwrap_err();
        assert!(
            err.starts_with("conn.conn_server_release_unverified:"),
            "{err}"
        );

        // The Hub has no active release (no `conn-server.json`): whatever complete install is active keeps the
        // Instance running, whether a legacy semver, an earlier commit-keyed or a digest-keyed one.
        for id in [
            LEGACY_SEMVER_CONN_SERVER.to_owned(),
            "a".repeat(40),
            "e".repeat(64),
        ] {
            conn_server_tree(&root, &id, true);
            let (active, _) =
                resolve_host_conn_server(&root, None, ConnServerUse::ExistingInstance).unwrap();
            assert_eq!(active, id);
            // `reconcile_running_conn_server` resolves the same active install without any release.
            assert_eq!(
                roles::runtime::active_conn_server(&root).map(|(id, _)| id),
                Some(id)
            );
        }

        // A verified release that is not active yet never blocks an existing Instance's restart.
        let (active, _) = resolve_host_conn_server(
            &root,
            Some(&verified(&"f".repeat(64))),
            ConnServerUse::ExistingInstance,
        )
        .unwrap();
        assert_eq!(active, "e".repeat(64));
    }

    #[test]
    fn the_unit_runs_the_server_from_the_host_runtime_with_the_instances_own_state() {
        let s = roles::tests::settings("orbit");
        let u = unit(&s, 12, &conn());
        assert!(u.contains(
            "ExecStart=/usr/bin/env PATH=/opt/orbit-runtime/bin:${PATH} SHELL=/opt/orbit-runtime/conn-login /opt/orbit-runtime/conn-server/current/conn-server serve --host 127.0.0.1 --port 3773 \
             --base-dir /home/agent/.conn/instance-12 --label feature.shop --no-browser"
        ));
        assert!(u.contains("User=agent\n"));
        assert!(u.contains("WantedBy=multi-user.target"));
        assert_ne!(unit(&s, 13, &conn()), u, "a copy has its own state folder");

        let alt = roles::tests::settings("orbit-alt");
        let u_alt = unit(&alt, 12, &conn());
        assert!(
            u_alt.contains(
                "ExecStart=/usr/bin/env PATH=/opt/orbit-alt-runtime/bin:${PATH} SHELL=/opt/orbit-alt-runtime/conn-login /opt/orbit-alt-runtime/conn-server/current/conn-server serve "
            )
        );
    }

    #[test]
    fn the_unit_orders_after_network_target_without_network_online() {
        let s = roles::tests::settings("orbit");
        let u = unit(&s, 12, &conn());
        assert!(
            u.contains("After=network.target user@2750.service\n"),
            "{u}"
        );
        assert!(!u.contains("network-online.target"), "{u}");
    }

    #[test]
    fn the_unit_sets_up_agent_scopes_and_bounds_build_concurrency() {
        let s = roles::tests::settings("orbit");
        let u = unit(&s, 12, &conn());
        for line in [
            "Requires=user@2750.service",
            "OOMPolicy=continue",
            "Environment=XDG_RUNTIME_DIR=/run/user/2750",
            "Environment=AGY_CLI_DISABLE_AUTO_UPDATE=true",
            "Environment=CARGO_BUILD_JOBS=2",
        ] {
            assert!(
                u.lines().any(|entry| entry == line),
                "missing {line} in {u}"
            );
        }
    }

    struct StartCase<'a> {
        changed: bool,
        pinned: &'a str,
        load_state: &'a str,
        active_state: &'a str,
        main_pid: &'a str,
        exe_target: &'a str,
        linger_exists: bool,
        wants_exists: bool,
        socket_activation: bool,
        socket_load_state: &'a str,
        socket_active_state: &'a str,
        socket_wants_exists: bool,
    }

    impl Default for StartCase<'_> {
        fn default() -> Self {
            Self {
                changed: false,
                pinned: "",
                load_state: "loaded",
                active_state: "inactive",
                main_pid: "0",
                exe_target: "",
                linger_exists: true,
                wants_exists: true,
                socket_activation: false,
                socket_load_state: "not-found",
                socket_active_state: "inactive",
                socket_wants_exists: false,
            }
        }
    }

    fn run_start_script(case: &StartCase<'_>) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = tempfile::tempdir().expect("scratch");
        let bin = scratch.path().join("bin");
        let linger = scratch.path().join("linger");
        let wants = scratch.path().join("wants");
        let sockets_wants = scratch.path().join("sockets_wants");
        let log = scratch.path().join("log");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&linger).unwrap();
        std::fs::create_dir_all(&wants).unwrap();
        std::fs::create_dir_all(&sockets_wants).unwrap();
        if case.linger_exists {
            std::fs::write(linger.join(USER), "").unwrap();
        }
        if case.wants_exists {
            std::os::unix::fs::symlink("/etc/systemd/system/conn-server.service", wants.join(UNIT))
                .unwrap();
        }
        if case.socket_wants_exists {
            std::os::unix::fs::symlink(
                "/etc/systemd/system/conn-server.socket",
                sockets_wants.join(SOCKET_UNIT),
            )
            .unwrap();
        }
        let log_path = log.display();
        for (name, body) in [
            (
                "loginctl",
                format!("#!/bin/sh\nprintf 'loginctl %s\\n' \"$*\" >> '{log_path}'\n"),
            ),
            (
                "systemctl",
                format!(
                    "#!/bin/sh\n\
                     if [ \"$1\" = show ]; then\n\
                       case \"$*\" in\n\
                         *LoadState*conn-server.socket*) printf '%s\\n' '{}' ;;\n\
                         *ActiveState*conn-server.socket*) printf '%s\\n' '{}' ;;\n\
                         *LoadState*) printf '%s\\n' '{}' ;;\n\
                         *) printf 'ActiveState=%s\\nMainPID=%s\\n' '{}' '{}' ;;\n\
                       esac\n\
                       exit 0\n\
                     fi\n\
                     printf 'systemctl %s\\n' \"$*\" >> '{log_path}'\n",
                    case.socket_load_state,
                    case.socket_active_state,
                    case.load_state,
                    case.active_state,
                    case.main_pid
                ),
            ),
            (
                "readlink",
                format!("#!/bin/sh\nprintf '%s' '{}'\n", case.exe_target),
            ),
        ] {
            let p = bin.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        start_service(
            case.changed,
            case.pinned,
            linger.to_str().unwrap(),
            wants.to_str().unwrap(),
            case.socket_activation,
            sockets_wants.to_str().unwrap(),
            |_, argv| {
                let out = std::process::Command::new(argv[0])
                    .args(&argv[1..])
                    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                    .output()
                    .map_err(|e| e.to_string())?;
                if !out.status.success() {
                    return Err(String::from_utf8_lossy(&out.stderr).into_owned());
                }
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            },
        )
        .unwrap();
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn service_start_enables_lingering_first_and_skips_reload_when_unchanged_and_loaded() {
        let changed_cmds = run_start_script(&StartCase {
            changed: true,
            pinned: "/opt/conn-server/pin/conn-server",
            linger_exists: false,
            wants_exists: false,
            ..StartCase::default()
        });
        assert_eq!(
            changed_cmds,
            [
                "loginctl enable-linger agent",
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.service",
                "systemctl restart -- conn-server.service",
            ]
        );

        let loaded_cmds = run_start_script(&StartCase {
            pinned: "/opt/conn-server/pin/conn-server",
            ..StartCase::default()
        });
        assert_eq!(loaded_cmds, ["systemctl start -- conn-server.service"]);

        let already_running = run_start_script(&StartCase {
            pinned: "/opt/conn-server/pin/conn-server",
            active_state: "active",
            main_pid: "123",
            exe_target: "/opt/conn-server/pin/conn-server",
            ..StartCase::default()
        });
        assert!(
            already_running.is_empty(),
            "already-active pinned server needs no reload or start: {already_running:?}"
        );
    }

    #[test]
    fn an_unchanged_unit_restarts_if_its_running_binary_differs_from_the_pin() {
        let pinned = "/opt/conn-server/0.7.2/conn-server";
        let old = run_start_script(&StartCase {
            pinned,
            active_state: "active",
            main_pid: "123",
            exe_target: "/opt/conn-server/0.7.1/conn-server",
            ..StartCase::default()
        });
        assert_eq!(old, ["systemctl restart -- conn-server.service"]);

        let not_loaded = run_start_script(&StartCase {
            pinned,
            load_state: "not-found",
            wants_exists: false,
            ..StartCase::default()
        });
        assert_eq!(
            not_loaded,
            [
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.service",
                "systemctl start -- conn-server.service",
            ]
        );
    }

    #[test]
    fn the_proxy_publishes_the_loopback_port_on_the_reserved_node_port() {
        assert_eq!(
            conn().device(),
            BTreeMap::from([
                ("type".into(), "proxy".into()),
                ("bind".into(), "host".into()),
                ("listen".into(), "tcp:10.44.0.10:4801".into()),
                ("connect".into(), "tcp:127.0.0.1:3773".into()),
            ])
        );
        assert_eq!(
            conn().udp_device(),
            BTreeMap::from([
                ("type".into(), "proxy".into()),
                ("bind".into(), "host".into()),
                ("listen".into(), "udp:10.44.0.10:4801".into()),
                ("connect".into(), "udp:127.0.0.1:3773".into()),
            ])
        );
    }

    const GUEST: &str = "/1.0/instances/instance-7?project=p";

    fn guest_devices(fake: &orbit_incus::fake::Fake) -> Value {
        fake.doc(GUEST).unwrap()["devices"].clone()
    }

    fn device_writes(fake: &orbit_incus::fake::Fake) -> usize {
        fake.calls().iter().filter(|c| c.method == "PUT").count()
    }

    #[test]
    fn publish_moves_both_proxies_to_the_instances_own_address_once() {
        let fake = orbit_incus::fake::Fake::new();
        // A copy or an import holds the devices of the container it came from.
        let old = Conn {
            port: 4700,
            ..conn()
        };
        let eth0 = json!({"type": "nic", "network": "br0"});
        fake.insert(
            GUEST,
            json!({"devices": {"eth0": eth0, "conn": old.device(), "conn-udp": old.udp_device()}}),
        );
        let wanted =
            json!({"eth0": eth0, "conn": conn().device(), "conn-udp": conn().udp_device()});
        for _ in 0..2 {
            publish_at("p", "instance-7", &conn(), Some(fake.socket())).unwrap();
            assert_eq!(guest_devices(&fake), wanted);
            assert_eq!(device_writes(&fake), 2, "a repeat only reads");
        }
    }

    #[test]
    fn copy_boot_has_neither_listener_and_keeps_the_nic() {
        let fake = orbit_incus::fake::Fake::new();
        let eth0 = json!({"type": "nic", "ipv4.address": "10.0.0.12"});
        let seed = Conn {
            port: 4700,
            ..conn()
        };
        fake.insert(GUEST, json!({"devices": {"eth0": eth0, "conn": seed.device(), "conn-udp": seed.udp_device()}}));
        for _ in 0..2 {
            remove_seed_proxies("p", "instance-7", Some(fake.socket())).unwrap();
            assert_eq!(guest_devices(&fake), json!({"eth0": eth0}));
            assert_eq!(device_writes(&fake), 2);
        }
        publish_at("p", "instance-7", &conn(), Some(fake.socket())).unwrap();
        assert_eq!(
            guest_devices(&fake),
            json!({"eth0": eth0, "conn": conn().device(), "conn-udp": conn().udp_device()})
        );
    }

    #[test]
    fn backfill_adds_or_corrects_only_conn_udp_at_the_published_address() {
        let stale = Conn {
            port: 4700,
            ..conn()
        };
        for held in [None, Some(stale.udp_device()), Some(conn().udp_device())] {
            let fake = orbit_incus::fake::Fake::new();
            let mut devices = BTreeMap::from([(DEVICE.to_owned(), conn().device())]);
            let current = held == Some(conn().udp_device());
            devices.extend(held.map(|device| (DEVICE_UDP.to_owned(), device)));
            fake.insert(GUEST, json!({"devices": devices}));
            let read = incus::ExpandedInstance {
                expanded_devices: devices,
                ..Default::default()
            };
            backfill_udp_at("p", "instance-7", &read, Some(fake.socket())).unwrap();
            assert_eq!(
                guest_devices(&fake),
                json!({"conn": conn().device(), "conn-udp": conn().udp_device()})
            );
            assert_eq!(device_writes(&fake), usize::from(!current));
        }
        // Without a `conn` device there is no address to publish at.
        let fake = orbit_incus::fake::Fake::new();
        let read = incus::ExpandedInstance::default();
        backfill_udp_at("p", "instance-7", &read, Some(fake.socket())).unwrap();
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn params_refuse_what_the_cli_could_read_as_an_option() {
        assert!(conn().check().is_ok());
        for bad in [
            Conn {
                label: "-x".into(),
                ..conn()
            },
            Conn {
                label: "Feature.Shop".into(),
                ..conn()
            },
            Conn {
                label: "a b".into(),
                ..conn()
            },
            Conn {
                title: "--help".into(),
                ..conn()
            },
            Conn {
                title: "a\nb".into(),
                ..conn()
            },
            Conn { port: 80, ..conn() },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        assert!(session_id("34b47148-e42d-4eb9-ba80-136a207be51f"));
        assert!(!session_id("--all"));
    }

    #[test]
    fn rewrite_unit_exec_start_migrates_legacy_path_and_preserves_flags() {
        let legacy = "# Managed by Orbit.\n[Unit]\nDescription=Conn Server\n\n\
            [Service]\nUser=agent\nEnvironment=CARGO_BUILD_JOBS=2\n\
            ExecStart=/opt/conn-server/current/conn-server serve --host 127.0.0.1 --port 3773 \
            --base-dir /home/agent/.conn/instance-42 --label dev.app --no-browser\n\
            Restart=always\n";
        let target = "/opt/orbit-alt-runtime/conn-server/current/conn-server";
        let updated = rewrite_unit_exec_start(legacy, target).expect("unit rewritten");
        assert!(updated.contains(&format!(
            "ExecStart=/usr/bin/env PATH=/opt/orbit-alt-runtime/bin:${{PATH}} SHELL=/opt/orbit-alt-runtime/conn-login {target} serve --host 127.0.0.1 --port 3773 \
             --base-dir /home/agent/.conn/instance-42 --label dev.app --no-browser\n"
        )));
        assert!(updated.contains("Environment=CARGO_BUILD_JOBS=2\n"));
        assert!(updated.contains("Restart=always\n"));
        // Idempotent once migrated.
        assert_eq!(rewrite_unit_exec_start(&updated, target), None);
        // Unrelated unit files stay untouched.
        assert_eq!(
            rewrite_unit_exec_start("[Service]\nExecStart=/usr/bin/other serve\n", target),
            None
        );
    }

    #[test]
    fn active_turn_safe_reconcile_defers_when_busy_or_probe_fails_and_restarts_only_when_idle() {
        let expected =
            "/opt/orbit-runtime/conn-server/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/conn-server";
        let old = "/opt/conn-server/0.7.3/conn-server";

        // Not running -> do not probe or restart.
        let (decision, err) = decide_conn_server_reconcile(None, expected, || {
            panic!("must not probe when service is not running")
        });
        assert_eq!(decision, ReconcileDecision::NotRunning);
        assert!(err.is_none());

        // Already running expected binary -> do not probe or restart.
        let (decision, err) = decide_conn_server_reconcile(Some(expected), expected, || {
            panic!("must not probe when already up to date")
        });
        assert_eq!(decision, ReconcileDecision::UpToDate);
        assert!(err.is_none());

        // Older binary + idle -> restart now.
        let (decision, err) =
            decide_conn_server_reconcile(Some(old), expected, || Ok(TurnActivity::Idle));
        assert_eq!(decision, ReconcileDecision::RestartNow);
        assert!(err.is_none());

        // Older binary + busy -> defer restart.
        let (decision, err) =
            decide_conn_server_reconcile(Some(old), expected, || Ok(TurnActivity::Active(2)));
        assert_eq!(decision, ReconcileDecision::DeferBusy(2));
        assert!(err.is_none());

        // Older binary + probe failure -> fail-closed, defer restart.
        let (decision, err) =
            decide_conn_server_reconcile(Some(old), expected, || Err("connection refused".into()));
        assert_eq!(decision, ReconcileDecision::DeferProbeFailed);
        assert_eq!(err.as_deref(), Some("connection refused"));
    }

    #[test]
    fn conn_server_reconcile_reports_missing_host_install_apart_from_a_stopped_service() {
        let mut s = crate::executor::tests::ctx().roles;
        // `/opt/<prefix>-runtime` does not exist for this prefix: the host has no Conn Server at all.
        s.prefix = format!("orbit-test-{}", uuid::Uuid::new_v4().simple());
        assert!(!Path::new(&roles::runtime::root(&s)).exists());
        assert_eq!(
            reconcile_running_conn_server(&s, "no-such-project", "instance-1", 1, false),
            Ok(ConnServerReconcileOutcome::NoHostConnServer)
        );
        // Neither a missing host install nor a stopped service has a Conn Server to report.
        assert_eq!(
            ConnServerReconcileOutcome::NoHostConnServer.observation(),
            None
        );
        assert_eq!(ConnServerReconcileOutcome::NotRunning.observation(), None);
    }

    #[test]
    fn conn_server_reconcile_outcomes_report_current_deferred_and_failed_states() {
        let conn_servers = conn_guest::DeferredConnServerSet::default();
        let target = "b".repeat(64);
        let record = |name: &str, outcome: Result<ConnServerReconcileOutcome, String>| {
            record_conn_server_outcome(
                &conn_servers,
                "p",
                name,
                outcome.as_ref().map_err(String::as_str),
                Some("run-1".to_owned()),
            );
        };
        record(
            "instance-1",
            Ok(ConnServerReconcileOutcome::Deferred {
                identity: None,
                target: target.clone(),
                reason: DeferReason::Busy,
            }),
        );
        record(
            "instance-2",
            Ok(ConnServerReconcileOutcome::Deferred {
                identity: None,
                target: target.clone(),
                reason: DeferReason::ProbeFailed,
            }),
        );
        record(
            "instance-3",
            Ok(ConnServerReconcileOutcome::Restarted {
                identity: None,
                target: target.clone(),
            }),
        );
        record(
            "instance-4",
            Ok(ConnServerReconcileOutcome::UpToDate {
                identity: None,
                target: target.clone(),
            }),
        );
        record("instance-5", Err("systemctl restart failed".into()));
        record("instance-6", Ok(ConnServerReconcileOutcome::NotRunning));

        let state = |id: u64| {
            conn_servers
                .observations(|_, _| Ok(Some("run-1".to_owned())))
                .get(&id)
                .map(|o| o.state)
        };
        assert_eq!(state(1), Some(InstanceConnServerState::DeferredBusy));
        assert_eq!(state(2), Some(InstanceConnServerState::DeferredProbeFailed));
        assert_eq!(state(3), Some(InstanceConnServerState::Current));
        assert_eq!(state(4), Some(InstanceConnServerState::Current));
        assert_eq!(state(5), Some(InstanceConnServerState::Failed));
        assert_eq!(state(6), None);
        assert_eq!(
            conn_servers.observations(|_, _| Ok(Some("run-1".to_owned())))[&1]
                .target
                .as_deref(),
            Some(target.as_str())
        );
        // The failure is reported as a state: its message stays out of the report.
        assert_eq!(
            conn_servers.observations(|_, _| Ok(Some("run-1".to_owned())))[&5],
            failed_conn_server_observation()
        );
        // Only deferred Conn Servers wait for the idle sweep; nothing else is restarted by it.
        assert_eq!(
            conn_servers.snapshot(),
            [
                ("p".to_owned(), "instance-1".to_owned()),
                ("p".to_owned(), "instance-2".to_owned())
            ]
        );

        // Once idle and restarted, the Instance leaves the sweep and reports current.
        record(
            "instance-1",
            Ok(ConnServerReconcileOutcome::Restarted {
                identity: None,
                target: target.clone(),
            }),
        );
        assert_eq!(state(1), Some(InstanceConnServerState::Current));
        assert_eq!(
            conn_servers.snapshot(),
            [("p".to_owned(), "instance-2".to_owned())]
        );
        // A stopped or destroyed Instance reports nothing.
        conn_servers.forget("p", "instance-2");
        assert_eq!(state(2), None);
        assert!(conn_servers.is_empty());
    }

    #[test]
    fn deferred_conn_server_sweep_reports_failed_reconcile_and_keeps_it_deferred() {
        let conn_servers = conn_guest::DeferredConnServerSet::default();
        let target = "b".repeat(64);
        conn_servers.insert("p", "instance-7");

        let step = deferred_sweep_step(
            &conn_servers,
            "p",
            "instance-7",
            Ok(ConnServerReconcileOutcome::Deferred {
                identity: None,
                target: target.clone(),
                reason: DeferReason::Busy,
            }),
            Some("run-1".to_owned()),
        );
        assert_eq!(step, DeferredSweepStep::KeepDeferred);
        assert_eq!(
            conn_servers.observations(|_, _| Ok(Some("run-1".to_owned())))[&7].state,
            InstanceConnServerState::DeferredBusy
        );

        // A failed idle restart is reported failed and retried on the next sweep.
        let step = deferred_sweep_step(
            &conn_servers,
            "p",
            "instance-7",
            Err("health failed".into()),
            Some("run-1".to_owned()),
        );
        assert_eq!(step, DeferredSweepStep::KeepDeferred);
        assert_eq!(
            conn_servers.observations(|_, _| Ok(Some("run-1".to_owned())))[&7].state,
            InstanceConnServerState::Failed
        );

        let step = deferred_sweep_step(
            &conn_servers,
            "p",
            "instance-7",
            Ok(ConnServerReconcileOutcome::Restarted {
                identity: None,
                target: target.clone(),
            }),
            Some("run-1".to_owned()),
        );
        assert_eq!(step, DeferredSweepStep::Restarted);
        assert_eq!(
            conn_servers.observations(|_, _| Ok(Some("run-1".to_owned())))[&7].state,
            InstanceConnServerState::Current
        );

        // The host Conn Server vanished: nothing to compare, so nothing to report or sweep.
        let step = deferred_sweep_step(
            &conn_servers,
            "p",
            "instance-7",
            Ok(ConnServerReconcileOutcome::NoHostConnServer),
            Some("run-1".to_owned()),
        );
        assert_eq!(step, DeferredSweepStep::NotRunning);
        assert!(
            conn_servers
                .observations(|_, _| Ok(Some("run-1".to_owned())))
                .is_empty()
        );
    }

    #[test]
    fn running_from_runtime_guards_legacy_cleanup() {
        assert!(running_from_runtime(
            &format!(
                "/opt/orbit-runtime/conn-server/{}/conn-server",
                "b".repeat(64)
            ),
            "/opt/orbit-runtime"
        ));
        assert!(running_from_runtime(
            &format!(
                "/opt/orbit-runtime/conn-server/{}/conn-server",
                LEGACY_SEMVER_CONN_SERVER
            ),
            "/opt/orbit-runtime"
        ));
        assert!(running_from_runtime(
            "/opt/orbit-alt-runtime/conn-server/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/conn-server",
            "/opt/orbit-alt-runtime"
        ));
        assert!(!running_from_runtime(
            "/opt/conn-server/0.7.3/conn-server",
            "/opt/orbit-runtime"
        ));
        assert!(!running_from_runtime(
            "/opt/conn-server/0.7.3/conn-server (deleted)",
            "/opt/orbit-runtime"
        ));
    }

    /// A unit written before asks the server for the path its release then served. The next release may not serve it,
    /// and the start would fail, so only that question changes.
    #[test]
    fn a_units_readiness_question_moves_to_health() {
        let s = roles::tests::settings("orbit");
        let current = unit(&s, 12, &conn());
        assert_eq!(rewrite_unit_ready(&current), None);
        let former = current.replace(":3773/health", ":3773/.well-known/conn/environment");
        assert_ne!(former, current);
        assert_eq!(rewrite_unit_ready(&former), Some(current));
        let other = "[Service]\nExecStartPost=/bin/true\n";
        assert_eq!(rewrite_unit_ready(other), None);
    }

    #[test]
    fn migrate_unit_if_needed_rewrites_stopped_container_unit_via_incus_file_api() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        let s = roles::tests::settings("orbit");
        let legacy = "[Service]\nEnvironment=CARGO_BUILD_JOBS=2\nEnvironment=CONN_QUIC=0\nEnvironment=CUSTOM=1\nExecStart=/opt/conn-server/current/conn-server serve --base-dir /home/agent/.conn/instance-7 --label a.b --no-browser\n";
        let expected = "[Service]\nEnvironment=CARGO_BUILD_JOBS=4\nEnvironment=CUSTOM=1\nExecStart=/usr/bin/env PATH=/opt/orbit-runtime/bin:${PATH} SHELL=/opt/orbit-runtime/conn-login /opt/orbit-runtime/conn-server/current/conn-server serve --base-dir /home/agent/.conn/instance-7 --label a.b --no-browser\n";
        let url = "/1.0/instances/instance-7/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service HTTP/1.0";
        let get_reply = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0644\r\nContent-Length: {}\r\n\r\n{legacy}",
            legacy.len()
        );
        fake.file_exchange(&format!("GET {url}"), &[], b"", get_reply.as_bytes());
        fake.file_exchange(
            &format!("POST {url}"),
            &["X-Incus-uid: 0", "X-Incus-gid: 0", "X-Incus-mode: 0644"],
            expected.as_bytes(),
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        limit(&fake, "12GiB", "8");
        assert_eq!(
            migrate_unit_if_needed(&client, &s, "orbit-instances", "instance-7"),
            Ok(true)
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn resolve_cli_binary_prefers_live_daemon_exe_then_runtime_then_legacy() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        let s = roles::tests::settings("orbit");
        let runtime_root = "/opt/orbit-runtime";
        let runtime_bin = "/opt/orbit-runtime/conn-server/current/conn-server";
        let old_runtime_exe =
            "/opt/orbit-runtime/conn-server/1111111111111111111111111111111111111111/conn-server";
        let old_legacy_exe = "/opt/conn-server/0.7.3/conn-server";

        // 1. Live older runtime daemon exe wins over newer `current` without even statting `current`.
        assert_eq!(
            select_cli_binary(Some(old_runtime_exe), runtime_root, runtime_bin, || {
                panic!("should not stat runtime_bin when live exe is usable")
            }),
            old_runtime_exe
        );

        // 2. Live legacy `/opt/conn-server/<ver>/conn-server` daemon exe wins over runtime `current`.
        assert_eq!(
            select_cli_binary(Some(old_legacy_exe), runtime_root, runtime_bin, || {
                panic!("should not stat runtime_bin when live legacy exe is usable")
            }),
            old_legacy_exe
        );

        // 3. Deleted live exe falls back to runtime_bin when present, else legacy.
        let deleted = format!("{old_runtime_exe} (deleted)");
        assert_eq!(
            select_cli_binary(Some(&deleted), runtime_root, runtime_bin, || true),
            runtime_bin
        );
        assert_eq!(
            select_cli_binary(Some(&deleted), runtime_root, runtime_bin, || false),
            LEGACY_BINARY
        );

        // 4. Untrusted or traversal exe path is rejected and falls back safely.
        assert_eq!(
            select_cli_binary(
                Some("/tmp/evil/conn-server"),
                runtime_root,
                runtime_bin,
                || true
            ),
            runtime_bin
        );
        assert_eq!(
            select_cli_binary(
                Some("/opt/orbit-runtime/conn-server/../../bin/conn-server"),
                runtime_root,
                runtime_bin,
                || true,
            ),
            runtime_bin
        );

        // 5. No live daemon (`None`): probes container via Incus and prefers runtime over legacy.
        let url = "/1.0/instances/instance-7/files?project=orbit-instances&path=%2Fopt%2Forbit-runtime%2Fconn-server%2Fcurrent%2Fconn-server HTTP/1.0";
        fake.file_exchange(
            &format!("HEAD {url}"),
            &[],
            b"",
            b"HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(
            resolve_cli_binary_with_exe(&client, &s, "orbit-instances", "instance-7", None, None),
            runtime_bin
        );

        // Missing in pre-migration container -> falls back to legacy `/opt/conn-server/current/conn-server`.
        fake.file_exchange(
            &format!("HEAD {url}"),
            &[],
            b"",
            b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(
            resolve_cli_binary_with_exe(&client, &s, "orbit-instances", "instance-7", None, None),
            LEGACY_BINARY
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn the_check_environment_is_the_units_own_and_holds_no_secret() {
        let s = roles::tests::settings("orbit");
        for jobs in [1, 2, 4, 6, 8] {
            let u = unit_for_mode(&s, 12, &conn(), jobs, true);
            for (key, value) in check_environment(jobs) {
                assert!(!key.contains("KEY") && !key.contains("TOKEN"), "{key}");
                assert!(
                    u.lines()
                        .any(|line| line == format!("Environment={key}={value}")),
                    "{key} in {u}"
                );
            }
            assert!(
                !u.contains("EnvironmentFile"),
                "the model key stays in the drop-in"
            );
        }
    }

    /// The effective limits of `instance-7`, as Incus answers them.
    fn limit(fake: &orbit_incus::fake::Fake, memory: &str, cpus: &str) {
        fake.insert(
            "/1.0/instances/instance-7?project=orbit-instances",
            json!({"expanded_config": {"limits.memory": memory, "limits.cpu": cpus}}),
        );
    }

    #[test]
    fn rewrite_unit_build_jobs_sets_one_line_and_is_idempotent() {
        let s = roles::tests::settings("orbit");
        let at = |jobs| unit_for_mode(&s, 12, &conn(), jobs, true);
        // Exactly the unit a fresh start writes, so neither path rewrites the other's.
        assert_eq!(rewrite_unit_build_jobs(&at(2), 6), Some(at(6)));
        assert_eq!(rewrite_unit_build_jobs(&at(8), 4), Some(at(4)));
        assert_eq!(rewrite_unit_build_jobs(&at(6), 6), None);
        let bare = "[Unit]\nDescription=x\n\n[Service]\nExecStart=/bin/true\n";
        let set = "[Unit]\nDescription=x\n\n[Service]\nEnvironment=CARGO_BUILD_JOBS=4\nExecStart=/bin/true\n";
        assert_eq!(rewrite_unit_build_jobs(bare, 4).as_deref(), Some(set));
        // The last of two assignments would win in systemd.
        let twice = set.replace("ExecStart=", "Environment=CARGO_BUILD_JOBS=2\nExecStart=");
        assert_eq!(rewrite_unit_build_jobs(&twice, 4).as_deref(), Some(set));
        assert_eq!(rewrite_unit_build_jobs(set, 4), None);
    }

    /// An existing container's unit follows its limits: a raised `limits.cpu`, then a lower memory limit, each once.
    #[test]
    fn migrate_unit_follows_the_containers_limits_and_reports_unreadable_ones() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        let s = roles::tests::settings("orbit");
        let url = "/1.0/instances/instance-7/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service HTTP/1.0";
        let held = |jobs: u64| {
            let text = unit_for_mode(&s, 7, &conn(), jobs, false);
            let reply = format!(
                "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0644\r\nContent-Length: {}\r\n\r\n{text}",
                text.len()
            );
            fake.file_exchange(&format!("GET {url}"), &[], b"", reply.as_bytes());
        };
        let migrate = || migrate_unit_if_needed(&client, &s, "orbit-instances", "instance-7");
        for (memory, cpus, before, after) in [
            ("8GiB", "4", 2, 2),
            ("24GiB", "4", 2, 4),
            ("24GiB", "8", 4, 8),
            ("24GiB", "8", 8, 8),
            ("12GiB", "8", 8, 4),
        ] {
            limit(&fake, memory, cpus);
            held(before);
            if before != after {
                fake.file_exchange(
                    &format!("POST {url}"),
                    &["X-Incus-uid: 0", "X-Incus-gid: 0", "X-Incus-mode: 0644"],
                    unit_for_mode(&s, 7, &conn(), after, false).as_bytes(),
                    b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
                );
            }
            assert_eq!(migrate(), Ok(before != after), "{memory} {cpus}");
            // A task's command gets what the unit now sets.
            let jobs = build_jobs::read(&client, "orbit-instances", "instance-7").unwrap();
            assert_eq!(jobs, after);
        }
        limit(&fake, "50%", "8");
        held(4);
        let error = migrate().unwrap_err();
        assert!(error.starts_with("instance.limits_unreadable: "), "{error}");
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn socket_unit_and_socket_activated_service_unit_match_spec() {
        let sock = socket_unit();
        for line in [
            "Description=Conn Server Socket",
            "ListenStream=127.0.0.1:3773",
            "Backlog=128",
            "ReusePort=false",
            "WantedBy=sockets.target",
        ] {
            assert!(sock.lines().any(|l| l == line), "missing {line} in {sock}");
        }

        let s = roles::tests::settings("orbit");
        let activated = unit_for_mode(&s, 12, &conn(), 2, true);
        let legacy = unit_for_mode(&s, 12, &conn(), 2, false);
        assert!(
            activated.contains("After=network.target user@2750.service conn-server.socket\n"),
            "{activated}"
        );
        assert!(
            activated.contains("Requires=user@2750.service conn-server.socket\n"),
            "{activated}"
        );
        assert!(
            !activated.contains("network-online.target"),
            "must not reintroduce network-online.target: {activated}"
        );
        assert!(unit_has_socket_activation(&activated));
        assert!(!unit_has_socket_activation(&legacy));
        assert!(!legacy.contains(SOCKET_UNIT));
        assert!(!sock.contains("ListenDatagram"), "{sock}");
        for unit in [&activated, &legacy] {
            assert!(!unit.contains("CONN_QUIC"), "{unit}");
        }
    }

    #[test]
    fn rewrite_unit_quic_removes_only_the_retired_line_and_is_idempotent() {
        let kept = "[Service]\nEnvironment=HOME=/home/agent\nEnvironment=CONN_QUIC_PORT=4000\nEnvironment=CUSTOM=1\n# Environment=CONN_QUIC=0 was here\nExecStart=/bin/true\n\n[Install]\nWantedBy=multi-user.target";
        let old = kept.replace(
            "Environment=CUSTOM=1\n",
            "Environment=CONN_QUIC=0\nEnvironment=CUSTOM=1\n",
        );
        assert_eq!(rewrite_unit_quic(&old).as_deref(), Some(kept));
        assert_eq!(rewrite_unit_quic(kept), None);
    }

    /// Runs [`SERVICE_ENVIRONMENT_SCRIPT`] against a live process that holds `quic` in its environment.
    pub(in super::super) fn live_environment_is_current(quic: Option<&str>) -> bool {
        live_environment_has(quic, 2)
    }

    /// [`live_environment_is_current`] for a container that builds with `jobs`; the process has 2.
    fn live_environment_has(quic: Option<&str>, jobs: u64) -> bool {
        let root = "/opt/orbit-runtime";
        let mut server = std::process::Command::new("/bin/sleep");
        server
            .arg("60")
            .env_clear()
            .env("PATH", format!("{root}/bin:/usr/bin:/bin"))
            .env("SHELL", format!("{root}/conn-login"))
            .env("CARGO_BUILD_JOBS", "2");
        if let Some(value) = quic {
            server.env("CONN_QUIC", value);
        }
        let mut server = server.spawn().unwrap();
        // `spawn` returns while the kernel still sets the new program up, and its environment reads as empty until then.
        let environment = format!("/proc/{}/environ", server.id());
        let started = std::time::Instant::now();
        while std::fs::read(&environment).unwrap().is_empty() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the process never got its environment"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // A function, not a file on `PATH`: a parallel test's fork can hold a new file open for writing, and the shell
        // then skips it as busy and asks the host's own `systemctl`.
        let stub = format!("systemctl() {{ echo {}; }}", server.id());
        let answer = service_environment_with(root, "", jobs, |argv| {
            let [shell, flag, script, args @ ..] = argv else {
                panic!("not a shell script: {argv:?}");
            };
            let out = std::process::Command::new(shell)
                .args([*flag, &format!("{stub}\n{script}")])
                .args(args)
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned());
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        });
        server.kill().unwrap();
        server.wait().unwrap();
        let (pid, current) = answer.unwrap();
        assert_eq!(pid, server.id());
        current
    }

    #[test]
    fn a_server_running_with_quic_off_restarts_only_when_idle() {
        assert!(live_environment_is_current(None));
        assert!(live_environment_is_current(Some("1")));
        assert!(!live_environment_has(None, 4), "the limits changed");
        let current = live_environment_is_current(Some("0"));
        assert!(!current);

        // The binary and the socket are up to date: only the live environment asks for the restart.
        let decide = |probe: Result<TurnActivity, String>| {
            decide_conn_server_reconcile_with_socket(Some(ACTIVE_EXE), ACTIVE_EXE, current, || {
                probe
            })
            .0
        };
        assert_eq!(
            decide(Ok(TurnActivity::Idle)),
            ReconcileDecision::RestartNow
        );
        assert_eq!(
            decide(Ok(TurnActivity::Active(1))),
            ReconcileDecision::DeferBusy(1)
        );
        assert_eq!(
            decide(Err("timeout".into())),
            ReconcileDecision::DeferProbeFailed
        );
    }

    #[test]
    fn rewrite_unit_socket_activation_round_trips_and_is_idempotent() {
        let s = roles::tests::settings("orbit");
        let legacy = unit_for_mode(&s, 12, &conn(), 2, false);
        let activated = unit_for_mode(&s, 12, &conn(), 2, true);

        let upgraded = rewrite_unit_socket_activation(&legacy, true).expect("legacy -> activated");
        assert_eq!(upgraded, activated);
        assert_eq!(rewrite_unit_socket_activation(&upgraded, true), None);

        let rolled_back =
            rewrite_unit_socket_activation(&activated, false).expect("activated -> legacy");
        assert_eq!(rolled_back, legacy);
        assert_eq!(rewrite_unit_socket_activation(&rolled_back, false), None);

        // Handles minimal unit missing After=/Requires= lines cleanly.
        let minimal = "[Unit]\nDescription=Conn Server\n\n[Service]\nExecStart=/bin/true\n";
        let added = rewrite_unit_socket_activation(minimal, true).expect("adds missing directives");
        assert!(unit_has_socket_activation(&added), "{added}");
        let stripped = rewrite_unit_socket_activation(&added, false).expect("strips directives");
        assert_eq!(stripped, minimal);
    }

    #[test]
    fn binary_capability_probe_distinguishes_socket_activated_and_legacy_binaries() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let new_bin = dir.path().join("conn-server-new");
        let old_bin = dir.path().join("conn-server-old");
        let broken_bin = dir.path().join("conn-server-broken");

        std::fs::write(
            &new_bin,
            "#!/bin/sh\necho 'Environment: CONN_HOME, LISTEN_PID, LISTEN_FDS, LISTEN_FDNAMES.'\n",
        )
        .unwrap();
        std::fs::write(
            &old_bin,
            "#!/bin/sh\necho 'Environment: CONN_HOME, CONN_SERVER_INERT.'\n",
        )
        .unwrap();
        std::fs::write(&broken_bin, "#!/bin/sh\nexit 2\n").unwrap();
        for p in [&new_bin, &old_bin, &broken_bin] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // As a process forked while the binary was written: it holds it open, so the first run is refused as busy.
        let writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&new_bin)
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(writer);
        });
        assert!(binary_supports_socket_activation(&new_bin));
        release.join().unwrap();
        assert!(!binary_supports_socket_activation(&old_bin));
        assert!(!binary_supports_socket_activation(&broken_bin));
        assert!(!binary_supports_socket_activation(
            &dir.path().join("missing-binary")
        ));

        // A wedged/hanging binary is killed by BoundedCommand's timeout and fails closed (`false`).
        let hanging_bin = dir.path().join("conn-server-hang");
        std::fs::write(&hanging_bin, "#!/bin/sh\nwhile :; do :; done\n").unwrap();
        std::fs::set_permissions(&hanging_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        assert!(!probe_binary_socket_activation_with_limit(
            &hanging_bin,
            Duration::from_millis(150),
        ));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bounded capability probe must abort hanging binary promptly"
        );
    }

    const OLD_EXE: &str = "/opt/orbit-runtime/conn-server/old/conn-server";
    const ACTIVE_EXE: &str = "/opt/orbit-runtime/conn-server/active/conn-server";

    const BOOT: &str = "49faef3e-276d-4199-b432-ddbba2848d08";

    fn identity() -> RunningConnIdentity {
        RunningConnIdentity {
            boot_id: BOOT.into(),
            pid: 42,
            starttime: "76543".into(),
            exe: ACTIVE_EXE.into(),
        }
    }

    #[test]
    fn one_guest_probe_checks_service_environment_identity_and_cleanup_paths() {
        use std::{fs, os::unix::fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = |p: &str| dir.path().join(p);
        fs::create_dir_all(path("proc/sys/kernel/random")).unwrap();
        fs::write(path("proc/sys/kernel/random/boot_id"), BOOT).unwrap();
        fs::create_dir(path("proc/42")).unwrap();
        symlink(ACTIVE_EXE, path("proc/42/exe")).unwrap();
        fs::write(
            path("proc/42/stat"),
            "42 (conn ) server (io)) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 76543 23\n",
        )
        .unwrap();
        let run = |state: &str, socket: &str, runtime_conf: &str| {
            let stub = r#"systemctl() {
                case "$*" in
                    *MainPID*) printf 'MainPID=42\nActiveState=%s\n' "$STATE" ;;
                    *conn-server.socket) echo "$SOCKET" ;;
                    *) exit 1 ;;
                esac
            }"#;
            let out = std::process::Command::new("sh")
                .args([
                    "-c",
                    &format!("{stub}\n{RUNNING_CONN_SCRIPT}"),
                    "sh",
                    UNIT,
                    "/runtime",
                    SOCKET_UNIT,
                ])
                .arg(path("legacy"))
                .arg(path("proc"))
                .arg(runtime_conf)
                .arg("4")
                .env("STATE", state)
                .env("SOCKET", socket)
                .output()
                .unwrap();
            let stdout = String::from_utf8(out.stdout).unwrap();
            assert!(!stdout.contains("PRIVATE"));
            if !out.status.success() {
                return Err("guest probe failed".into());
            }
            RunningConnProbe::parse(&stdout)
        };
        let current = "PATH=/runtime/bin:/bin\0SHELL=/runtime/conn-login\0CARGO_BUILD_JOBS=4\0PRIVATE=fixture\0";
        fs::write(path("proc/42/environ"), current).unwrap();
        let probe = run("active", "active", "").unwrap();
        assert_eq!(probe.identity(), Some(identity()));
        assert!(probe.socket_active && probe.environment_current);
        assert!(!probe.has_legacy_dir);
        fs::create_dir(path("legacy")).unwrap();
        for old in [
            format!("{current}CONN_QUIC=0\0"),
            current.replace("bin:", "bin-old:"),
            current.replace("conn-login", "sh"),
            current.replace("JOBS=4", "JOBS=2"),
            current.replace("CARGO_BUILD_JOBS=4\0", ""),
        ] {
            fs::write(path("proc/42/environ"), old).unwrap();
            let probe = run("active", "inactive", "").unwrap();
            assert!(!probe.socket_active && !probe.environment_current);
            assert!(probe.has_legacy_dir);
        }
        // When 90-<prefix>-runtime.conf declares dev parity variables, an older Conn Server process
        // missing any of them is marked old so the idle reconciler adopts them on restart.
        let runtime_conf = path("90-orbit-runtime.conf");
        let rustflags = "-C link-arg=-fuse-ld=mold -C link-arg=-B/runtime/bin";
        fs::write(
            &runtime_conf,
            format!(
                "[Manager]\nDefaultEnvironment=PATH=/runtime/bin:/bin ORBIT_TEST_NATS_SERVER=/runtime/bin/nats-server CARGO_INCREMENTAL=0 \"CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS={rustflags}\"\n"
            ),
        )
        .unwrap();
        let conf_str = runtime_conf.to_str().unwrap();
        let dev_current = format!(
            "{current}ORBIT_TEST_NATS_SERVER=/runtime/bin/nats-server\0CARGO_INCREMENTAL=0\0CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS={rustflags}\0"
        );
        fs::write(path("proc/42/environ"), &dev_current).unwrap();
        assert!(
            run("active", "active", conf_str)
                .unwrap()
                .environment_current
        );
        for missing in [
            current.to_owned(),
            dev_current.replace("ORBIT_TEST_NATS_SERVER=/runtime/bin/nats-server\0", ""),
            dev_current.replace("CARGO_INCREMENTAL=0\0", ""),
            dev_current.replace(rustflags, "-C link-arg=-fuse-ld=mold"),
        ] {
            fs::write(path("proc/42/environ"), missing).unwrap();
            assert!(
                !run("active", "active", conf_str)
                    .unwrap()
                    .environment_current
            );
        }
        // The compiler cache's five variables, each with the value the file has, and none of them once it has none.
        let cached = [
            "RUSTC_WRAPPER=/runtime/bin/sccache",
            "SCCACHE_WEBDAV_ENDPOINT=http://10.253.0.1:8319/sccache",
            "SCCACHE_WEBDAV_DISABLE_CREATE_DIR=true",
            "SCCACHE_SKIP_CACHE_CHECK=true",
            "SCCACHE_SERVER_UDS=/run/user/2750/orbit-sccache.sock",
        ];
        let plain_conf = fs::read_to_string(&runtime_conf).unwrap();
        let environ: String = cached.iter().map(|value| format!("{value}\0")).collect();
        let with_cache = format!("{dev_current}{environ}");
        let is_current = |environment: &str| {
            fs::write(path("proc/42/environ"), environment).unwrap();
            let whole = run("active", "active", conf_str)
                .unwrap()
                .environment_current;
            // The restart check of one Instance reads the same.
            let script = SERVICE_ENVIRONMENT_SCRIPT
                .replace("/proc/", &format!("{}/", path("proc").display()));
            let out = std::process::Command::new("sh")
                .args(["-c", &format!("systemctl() {{ echo 42; }}\n{script}"), "sh"])
                .args([UNIT, "/runtime", conf_str, "4"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout == b"42 current\n", whole);
            whole
        };
        assert!(is_current(&dev_current));
        assert!(!is_current(&with_cache), "the container lost the cache");
        fs::write(
            &runtime_conf,
            plain_conf.replace('\n', &format!(" {}\n", cached.join(" "))),
        )
        .unwrap();
        assert!(is_current(&with_cache));
        assert!(!is_current(&dev_current));
        for value in cached {
            let (key, _) = value.split_once('=').unwrap();
            assert!(
                !is_current(&with_cache.replace(&format!("{value}\0"), "")),
                "{key}"
            );
            assert!(
                !is_current(&with_cache.replace(value, &format!("{key}=other"))),
                "{key}"
            );
        }
        fs::remove_dir(path("legacy")).unwrap();
        symlink(path("proc"), path("legacy")).unwrap();
        fs::remove_file(path("proc/42/environ")).unwrap();
        assert!(run("active", "active", "").is_err());
        for state in ["inactive", "failed"] {
            let probe = run(state, "inactive", "").unwrap();
            assert!(probe.active_exe.is_none() && probe.identity().is_none());
            assert!(!probe.has_legacy_dir);
        }
        for state in ["activating", "deactivating", "unknown", ""] {
            assert!(run(state, "active", "").is_err());
        }
        for malformed in [
            "",
            "42\t-\t-\tcurrent\t1\t1",
            "0\t-\t-\tcurrent\t1\t1\t/exe",
            "42\t-\t-\told\t?\t1\t/exe",
        ] {
            assert!(RunningConnProbe::parse(malformed).is_err());
        }
    }

    #[test]
    fn provider_cache_requires_the_same_process_and_driver_set_and_a_successful_refresh() {
        let project = "cache-test";
        let name = "instance-1";
        let drivers = [("a", "1".into()), ("b", "2".into())];
        let run =
            |identity: RunningConnIdentity, available: &[conn_guest::Driver], force, result| {
                let exe = identity.exe.clone();
                refresh_with_cache(
                    project,
                    name,
                    available,
                    force,
                    Some(identity),
                    || panic!("already probed"),
                    |running| {
                        assert_eq!(running, exe);
                        result
                    },
                )
            };
        let hit = |id, drivers: &[conn_guest::Driver]| {
            assert_eq!(
                run(id, drivers, false, Err("unexpected session".into())),
                Ok(false)
            );
        };
        let miss = |id| assert_eq!(run(id, &drivers, false, Ok(true)), Ok(true));
        miss(identity());
        hit(identity(), &[drivers[1].clone(), drivers[0].clone()]);
        for other in [
            RunningConnIdentity {
                pid: 43,
                ..identity()
            },
            RunningConnIdentity {
                starttime: "76544".into(),
                ..identity()
            },
            RunningConnIdentity {
                boot_id: "another boot".into(),
                ..identity()
            },
            RunningConnIdentity {
                exe: OLD_EXE.into(),
                ..identity()
            },
        ] {
            miss(other.clone());
            hit(other, &drivers);
            miss(identity());
        }
        for changed in [
            vec![drivers[0].clone()],
            vec![("a", "2".into()), drivers[1].clone()],
        ] {
            assert_eq!(run(identity(), &changed, false, Ok(true)), Ok(true));
            hit(identity(), &changed);
            miss(identity());
        }
        assert_eq!(run(identity(), &drivers, true, Ok(true)), Ok(true));
        hit(identity(), &drivers);
        for force in [true, false] {
            assert!(run(identity(), &drivers, force, Err("failed".into())).is_err());
        }
        assert_eq!(run(identity(), &drivers, false, Ok(false)), Ok(false));
        hit(identity(), &drivers);
        invalidate_providers(project, name);
        miss(identity());
        invalidate_providers(project, name);
    }

    #[test]
    fn unprobed_wake_reads_identity_once_and_never_memoizes_incomplete_metadata() {
        let run = |boot: &str| {
            refresh_with_cache(
                "probe-test",
                "instance-1",
                &[("a", "1".into())],
                false,
                None,
                || {
                    RunningConnProbe::parse(&format!(
                        "42\t{boot}\t76543\tcurrent\t1\t0\t{ACTIVE_EXE}"
                    ))
                },
                |exe| {
                    assert_eq!(exe, ACTIVE_EXE);
                    Ok(true)
                },
            )
        };
        assert_eq!(run(BOOT), Ok(true));
        assert_eq!(run(BOOT), Ok(false));
        assert_eq!(run("-"), Ok(true));
        assert_eq!(run("-"), Ok(true));
        assert_eq!(run(BOOT), Ok(true));
        invalidate_providers("probe-test", "instance-1");
    }

    pub(in super::super) fn provider_cache_miss(project: &str, name: &str) -> bool {
        refresh_with_cache(
            project,
            name,
            &[("a", "1".into())],
            false,
            Some(identity()),
            || panic!("already probed"),
            |_| Ok(true),
        )
        .unwrap()
    }

    #[test]
    fn host_install_skips_the_guest_preprobe_even_when_the_service_needs_starting() {
        use std::cell::RefCell;
        for running in [true, false] {
            let calls = RefCell::new(Vec::new());
            let found = ensure_ready_with(
                &conn_guest::DeferredConnServerSet::default(),
                ("p", "instance-1"),
                should_reconcile(true, || {
                    panic!("redundant UDP backfill or executable probe")
                }),
                || {
                    calls.borrow_mut().push("reconcile");
                    let outcome = if running {
                        ConnServerReconcileOutcome::Restarted {
                            target: "active".into(),
                            identity: Some(identity()),
                        }
                    } else {
                        ConnServerReconcileOutcome::NotRunning
                    };
                    (Ok(outcome), None)
                },
                || calls.borrow_mut().push("converge"),
                |argv| {
                    assert_eq!(argv, ["systemctl", "start", "--", UNIT]);
                    calls.borrow_mut().push("start");
                    Ok(String::new())
                },
                || {
                    calls.borrow_mut().push("answers");
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(found, running.then(identity));
            if running {
                assert_eq!(*calls.borrow(), ["reconcile", "answers"]);
            } else {
                assert_eq!(
                    *calls.borrow(),
                    ["reconcile", "converge", "start", "answers"]
                );
            }
        }
    }

    #[derive(Default)]
    struct ConnServerWake {
        conn_servers: conn_guest::DeferredConnServerSet,
        events: std::cell::RefCell<Vec<&'static str>>,
        environment_error: Option<String>,
    }

    impl ConnServerWake {
        fn deferred() -> Self {
            let wake = Self::default();
            wake.conn_servers.insert("p", "instance-1");
            wake
        }

        fn run(
            &self,
            exe: Result<Option<&str>, String>,
            reconcile: impl FnOnce() -> Result<ConnServerReconcileOutcome, String>,
        ) -> Result<(), String> {
            ensure_ready_with(
                &self.conn_servers,
                ("p", "instance-1"),
                should_reconcile(false, || exe.map(|path| path.map(str::to_owned))),
                || {
                    self.events.borrow_mut().push("reconcile");
                    (reconcile(), Some("run-1".into()))
                },
                || self.events.borrow_mut().push("converge"),
                |argv| {
                    assert_eq!(argv, ["systemctl", "start", "--", UNIT]);
                    self.events.borrow_mut().push("start");
                    Ok(String::new())
                },
                || {
                    self.events.borrow_mut().push("environment");
                    self.environment_error.clone().map_or(Ok(()), Err)
                },
            )
            .map(drop)
        }

        fn observation(&self) -> Option<InstanceConnServer> {
            self.conn_servers
                .observations(|_, _| Ok(Some("run-1".into())))
                .remove(&1)
        }
    }

    #[test]
    fn wake_conn_server_reconcile_restarts_idle_stale_server() {
        let wake = ConnServerWake::deferred();
        wake.run(Ok(Some(OLD_EXE)), || {
            let (decision, _) =
                decide_conn_server_reconcile_with_socket(Some(OLD_EXE), ACTIVE_EXE, true, || {
                    Ok(TurnActivity::Idle)
                });
            assert_eq!(decision, ReconcileDecision::RestartNow);
            Ok(ConnServerReconcileOutcome::Restarted {
                identity: None,
                target: "active".into(),
            })
        })
        .unwrap();
        assert_eq!(*wake.events.borrow(), ["reconcile", "environment"]);
        assert!(wake.conn_servers.is_empty());
        assert_eq!(
            wake.observation(),
            Some(InstanceConnServer {
                state: InstanceConnServerState::Current,
                target: Some("active".into()),
            })
        );
    }

    #[test]
    fn wake_conn_server_reconcile_keeps_current_server_without_probing_turns() {
        let wake = ConnServerWake::deferred();
        wake.run(Ok(Some(ACTIVE_EXE)), || {
            let (socket_converged, path_current, shell_current) = (true, true, true);
            let (decision, _) = decide_conn_server_reconcile_with_socket(
                Some(ACTIVE_EXE),
                ACTIVE_EXE,
                socket_converged && path_current && shell_current,
                || panic!("a current Conn Server needs no turn probe"),
            );
            assert_eq!(decision, ReconcileDecision::UpToDate);
            Ok(ConnServerReconcileOutcome::UpToDate {
                identity: None,
                target: "active".into(),
            })
        })
        .unwrap();
        assert_eq!(*wake.events.borrow(), ["reconcile", "environment"]);
        assert!(wake.conn_servers.is_empty());
        assert_eq!(
            wake.observation().unwrap().state,
            InstanceConnServerState::Current
        );
    }

    #[test]
    fn wake_conn_server_reconcile_defers_busy_and_failed_turn_probes() {
        for (reason, state) in [
            (DeferReason::Busy, InstanceConnServerState::DeferredBusy),
            (
                DeferReason::ProbeFailed,
                InstanceConnServerState::DeferredProbeFailed,
            ),
        ] {
            let wake = ConnServerWake::default();
            wake.run(Ok(Some(OLD_EXE)), || {
                Ok(ConnServerReconcileOutcome::Deferred {
                    identity: None,
                    target: "active".into(),
                    reason,
                })
            })
            .unwrap();
            assert_eq!(*wake.events.borrow(), ["reconcile", "environment"]);
            assert_eq!(
                wake.conn_servers.snapshot(),
                [("p".into(), "instance-1".into())]
            );
            assert_eq!(wake.observation().unwrap().state, state);
        }
    }

    #[test]
    fn wake_conn_server_reconcile_stopped_converges_before_start() {
        let wake = ConnServerWake::default();
        wake.run(Ok(None), || {
            panic!("stopped service must skip reconciliation")
        })
        .unwrap();
        assert_eq!(*wake.events.borrow(), ["converge", "start", "environment"]);
        assert_eq!(wake.observation(), None);
    }

    #[test]
    fn wake_conn_server_reconcile_stopped_during_reconciliation_starts_again() {
        let wake = ConnServerWake::deferred();
        wake.run(Ok(Some(OLD_EXE)), || {
            Ok(ConnServerReconcileOutcome::NotRunning)
        })
        .unwrap();
        assert_eq!(
            *wake.events.borrow(),
            ["reconcile", "converge", "start", "environment"]
        );
        assert!(wake.conn_servers.is_empty());
        assert_eq!(wake.observation(), None);
    }

    #[test]
    fn wake_conn_server_reconcile_no_host_conn_server_checks_running_server() {
        let wake = ConnServerWake::deferred();
        wake.run(Ok(Some(OLD_EXE)), || {
            Ok(ConnServerReconcileOutcome::NoHostConnServer)
        })
        .unwrap();
        assert_eq!(*wake.events.borrow(), ["reconcile", "environment"]);
        assert!(wake.conn_servers.is_empty());
        assert_eq!(wake.observation(), None);
    }

    #[test]
    fn wake_conn_server_reconcile_executable_probe_error_fails_closed() {
        let wake = ConnServerWake::default();
        let error = wake
            .run(Err("readlink failed".into()), || {
                panic!("unknown service state")
            })
            .unwrap_err();
        assert!(error.starts_with("conn.unready:"), "{error}");
        assert!(wake.events.borrow().is_empty());
        assert_eq!(wake.observation(), None);
    }

    #[test]
    fn wake_conn_server_reconcile_error_records_failure_and_preserves_sweep_membership() {
        let wake = ConnServerWake::deferred();
        let error = wake
            .run(Ok(Some(OLD_EXE)), || Err("restart failed".into()))
            .unwrap_err();
        assert!(error.starts_with("conn.unready:"), "{error}");
        assert_eq!(*wake.events.borrow(), ["reconcile"]);
        assert_eq!(
            wake.conn_servers.snapshot(),
            [("p".into(), "instance-1".into())]
        );
        assert_eq!(wake.observation(), Some(failed_conn_server_observation()));
        assert!(
            wake.conn_servers
                .observations(|_, _| Ok(Some("run-2".into())))
                .is_empty()
        );
    }

    #[test]
    fn wake_conn_server_reconcile_environment_error_fails_closed() {
        let wake = ConnServerWake {
            environment_error: Some("conn.unready: the server answered 503".into()),
            ..ConnServerWake::default()
        };
        let error = wake
            .run(Ok(Some(OLD_EXE)), || {
                Ok(ConnServerReconcileOutcome::NoHostConnServer)
            })
            .unwrap_err();
        assert_eq!(error, "conn.unready: the server answered 503");
        assert_eq!(*wake.events.borrow(), ["reconcile", "environment"]);
    }

    #[test]
    fn ensure_ready_rolls_back_active_socket_before_deleting_unit_files_and_reloading() {
        use std::cell::RefCell;

        // 1. Sleeping socket-activated container wakes after host rolled back to legacy binary:
        //    systemd already started `conn-server.socket`, so we MUST stop/disable the socket
        //    before deleting its unit files and reloading systemd.
        let events = RefCell::new(Vec::new());
        converge_inactive_before_start(
            false,
            true,
            true,
            |enabled| {
                events.borrow_mut().push(format!("migrate:{enabled}"));
                Ok(true)
            },
            |_, argv| {
                if argv.len() >= 3 && argv[0] == "sh" && argv[2] == DISABLE_SOCKET_ACTIVATION_SCRIPT
                {
                    events.borrow_mut().push("disable-socket-script".into());
                } else {
                    events.borrow_mut().push(argv.join(" "));
                }
                Ok(String::new())
            },
        );
        assert_eq!(
            events.into_inner(),
            [
                "disable-socket-script",
                "migrate:false",
                "systemctl daemon-reload",
            ]
        );

        // 2. Legacy container waking on a legacy host: no socket active or present, no changes.
        let legacy_events = RefCell::new(Vec::new());
        converge_inactive_before_start(
            false,
            false,
            false,
            |enabled| {
                legacy_events
                    .borrow_mut()
                    .push(format!("migrate:{enabled}"));
                Ok(false)
            },
            |_, argv| {
                legacy_events.borrow_mut().push(argv.join(" "));
                Ok(String::new())
            },
        );
        assert_eq!(legacy_events.into_inner(), ["migrate:false"]);

        // 3. Container waking on a socket-activation-capable host: migrates, reloads, enables socket.
        let upgrade_events = RefCell::new(Vec::new());
        converge_inactive_before_start(
            true,
            false,
            false,
            |enabled| {
                upgrade_events
                    .borrow_mut()
                    .push(format!("migrate:{enabled}"));
                Ok(true)
            },
            |_, argv| {
                upgrade_events.borrow_mut().push(argv.join(" "));
                Ok(String::new())
            },
        );
        assert_eq!(
            upgrade_events.into_inner(),
            [
                "migrate:true",
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.socket",
            ]
        );
    }

    #[test]
    fn start_script_handles_socket_activation_cutover_zero_downtime_restart_and_legacy_rollback() {
        let pinned = "/opt/orbit-runtime/conn-server/new/conn-server";

        // 1. Fresh container with socket-activation-capable binary.
        let fresh = run_start_script(&StartCase {
            changed: true,
            pinned,
            load_state: "loaded",
            active_state: "inactive",
            main_pid: "0",
            exe_target: "",
            linger_exists: false,
            wants_exists: false,
            socket_activation: true,
            socket_load_state: "loaded",
            socket_active_state: "inactive",
            socket_wants_exists: false,
        });
        assert_eq!(
            fresh,
            [
                "loginctl enable-linger agent",
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.socket",
                "systemctl enable --no-reload --quiet -- conn-server.service",
                "systemctl start -- conn-server.socket",
                "systemctl start -- conn-server.service",
            ]
        );

        // 2. First-time migration of a running non-socket-activated service stops the service
        //    first so `conn-server.socket` can bind 127.0.0.1:3773 cleanly without EADDRINUSE.
        let cutover = run_start_script(&StartCase {
            changed: true,
            pinned,
            load_state: "loaded",
            active_state: "active",
            main_pid: "456",
            exe_target: "/opt/orbit-runtime/conn-server/old/conn-server",
            linger_exists: true,
            wants_exists: true,
            socket_activation: true,
            socket_load_state: "loaded",
            socket_active_state: "inactive",
            socket_wants_exists: false,
        });
        assert_eq!(
            cutover,
            [
                "systemctl daemon-reload",
                "systemctl enable --no-reload --quiet -- conn-server.socket",
                "systemctl stop -- conn-server.service",
                "systemctl start -- conn-server.socket",
                "systemctl start -- conn-server.service",
            ]
        );

        // 3. Subsequent upgrade while socket is active performs a pure zero-downtime restart
        //    without stopping or restarting `conn-server.socket`.
        let zero_downtime = run_start_script(&StartCase {
            changed: false,
            pinned,
            load_state: "loaded",
            active_state: "active",
            main_pid: "456",
            exe_target: "/opt/orbit-runtime/conn-server/prev/conn-server",
            linger_exists: true,
            wants_exists: true,
            socket_activation: true,
            socket_load_state: "loaded",
            socket_active_state: "active",
            socket_wants_exists: true,
        });
        assert_eq!(zero_downtime, ["systemctl restart -- conn-server.service"]);

        // 4. Already socket-activated and on pinned binary -> complete no-op.
        let noop = run_start_script(&StartCase {
            changed: false,
            pinned,
            load_state: "loaded",
            active_state: "active",
            main_pid: "456",
            exe_target: pinned,
            linger_exists: true,
            wants_exists: true,
            socket_activation: true,
            socket_load_state: "loaded",
            socket_active_state: "active",
            socket_wants_exists: true,
        });
        assert!(
            noop.is_empty(),
            "converged socket-activated server: {noop:?}"
        );

        let fallback = format!(
            "/opt/orbit-runtime/conn-server/{}/conn-server",
            LEGACY_SEMVER_CONN_SERVER
        );
        // 5. Rollback to an older Conn Server binary (without LISTEN_FDS) stops & disables
        //    `conn-server.socket` before starting `conn-server.service` so port 3773 is free.
        let rollback = run_start_script(&StartCase {
            changed: true,
            pinned: &fallback,
            load_state: "loaded",
            active_state: "active",
            main_pid: "456",
            exe_target: pinned,
            linger_exists: true,
            wants_exists: true,
            socket_activation: false,
            socket_load_state: "loaded",
            socket_active_state: "active",
            socket_wants_exists: true,
        });
        assert_eq!(
            rollback,
            [
                "systemctl stop -- conn-server.service conn-server.socket",
                "systemctl disable --no-reload --quiet -- conn-server.socket",
                "systemctl daemon-reload",
                "systemctl start -- conn-server.service",
            ]
        );
    }

    #[test]
    fn reconcile_defers_first_socket_migration_when_busy_or_probe_fails() {
        let exe =
            "/opt/orbit-runtime/conn-server/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/conn-server";

        // Same binary, already socket-converged -> UpToDate, never probes.
        let (decision, _) = decide_conn_server_reconcile_with_socket(Some(exe), exe, true, || {
            panic!("must not probe when binary and socket activation are converged")
        });
        assert_eq!(decision, ReconcileDecision::UpToDate);

        // Same binary, NOT yet socket-migrated, busy turn -> MUST defer (never migrate mid-turn).
        let (decision, _) = decide_conn_server_reconcile_with_socket(Some(exe), exe, false, || {
            Ok(TurnActivity::Active(1))
        });
        assert_eq!(decision, ReconcileDecision::DeferBusy(1));

        // Same binary, NOT yet socket-migrated, probe failed -> fail-closed defer.
        let (decision, err) =
            decide_conn_server_reconcile_with_socket(Some(exe), exe, false, || {
                Err("timeout".into())
            });
        assert_eq!(decision, ReconcileDecision::DeferProbeFailed);
        assert_eq!(err.as_deref(), Some("timeout"));

        // Same binary, NOT yet socket-migrated, confirmed idle -> safe to migrate now.
        let (decision, _) = decide_conn_server_reconcile_with_socket(Some(exe), exe, false, || {
            Ok(TurnActivity::Idle)
        });
        assert_eq!(decision, ReconcileDecision::RestartNow);
    }

    #[test]
    fn migrate_unit_for_mode_enables_and_rolls_back_socket_unit_via_incus_file_api() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        let s = roles::tests::settings("orbit");
        let legacy = unit_for_mode(&s, 7, &conn(), 2, false);
        let activated = unit_for_mode(&s, 7, &conn(), 2, true);
        let sock = socket_unit();

        let svc_url = "/1.0/instances/instance-7/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service HTTP/1.0";
        let sock_url = "/1.0/instances/instance-7/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.socket HTTP/1.0";
        let wants_url = "/1.0/instances/instance-7/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Fsockets.target.wants%2Fconn-server.socket HTTP/1.0";

        limit(&fake, "8GiB", "4");
        // 1. Enable socket activation on a stopped container.
        let legacy_reply = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0644\r\nContent-Length: {}\r\n\r\n{legacy}",
            legacy.len()
        );
        fake.file_exchange(&format!("GET {svc_url}"), &[], b"", legacy_reply.as_bytes());
        fake.file_exchange(
            &format!("GET {sock_url}"),
            &[],
            b"",
            b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        );
        fake.file_exchange(
            &format!("POST {sock_url}"),
            &["X-Incus-uid: 0", "X-Incus-gid: 0", "X-Incus-mode: 0644"],
            sock.as_bytes(),
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        fake.file_exchange(
            &format!("POST {svc_url}"),
            &["X-Incus-uid: 0", "X-Incus-gid: 0", "X-Incus-mode: 0644"],
            activated.as_bytes(),
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(
            migrate_unit_for_mode(&client, &s, "orbit-instances", "instance-7", Some(true)),
            Ok(true)
        );

        // 2. Roll back socket activation for a legacy binary: strips Requires/After and deletes socket files.
        let activated_reply = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0644\r\nContent-Length: {}\r\n\r\n{activated}",
            activated.len()
        );
        fake.file_exchange(
            &format!("GET {svc_url}"),
            &[],
            b"",
            activated_reply.as_bytes(),
        );
        fake.file_exchange(
            &format!("DELETE {wants_url}"),
            &[],
            b"",
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        fake.file_exchange(
            &format!("DELETE {sock_url}"),
            &[],
            b"",
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        fake.file_exchange(
            &format!("POST {svc_url}"),
            &["X-Incus-uid: 0", "X-Incus-gid: 0", "X-Incus-mode: 0644"],
            legacy.as_bytes(),
            b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(
            migrate_unit_for_mode(&client, &s, "orbit-instances", "instance-7", Some(false)),
            Ok(true)
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn deferred_instance_lock_skips_when_busy_and_preserves_idle_activity() {
        let busy_id = 908_101;
        let held = instance_lock::hold(busy_id);
        let mut ran = false;
        let step = with_deferred_instance_lock(busy_id, || {
            ran = true;
            DeferredSweepStep::Restarted
        });
        assert_eq!(step, DeferredSweepStep::KeepDeferred);
        assert!(
            !ran,
            "must skip without blocking while another order holds the instance"
        );
        drop(held);

        let idle_id = 908_102;
        assert_eq!(instance_lock::finished_at(idle_id), None);
        let step = with_deferred_instance_lock(idle_id, || DeferredSweepStep::Restarted);
        assert_eq!(step, DeferredSweepStep::Restarted);
        assert_eq!(
            instance_lock::finished_at(idle_id),
            None,
            "background deferred swap must not advance idle hibernation activity"
        );
    }
}
