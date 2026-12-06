//! The incus family of the executor (ADR 0271 N3; docs/reference/executor.md#primitives): primitives on one Incus resource,
//! through the Incus REST API over its unix socket. Remote push uses the Incus client's migration protocol.
//!
//! - [`instance_ensure`] (`incus.instance.ensure`): one Incus instance, copied from a snapshot, running, stopped or absent;
//!   with `unshift`, a copy's root shifted back by its source's id map before its first start.
//! - [`network_ensure`] (`incus.network.ensure`): one managed bridge in one project, or its absence.
//! - [`instance_read`] (`incus.instance.read`): the state, configuration and snapshots of one Incus instance, and with
//!   `expanded` its type, `ephemeral` and expanded disk devices, read only.
//! - [`acl_ensure`] (`incus.acl.ensure`): one network ACL in one project, or its absence.
//! - [`acl_read`] (`incus.acl.read`): one network ACL's project, description, configuration, rules, users and `ETag`, or its absence, read only.
//! - [`config_ensure`] (`incus.config.ensure`): set the given configuration keys of one existing instance and do not clear omitted keys.
//! - [`device_ensure`] (`incus.device.ensure`): one device key of one instance, or its absence.
//! - [`volume_ensure`] (`incus.volume.ensure`): one custom storage volume copied from a source volume or snapshot, or its absence.
//! - [`volume_list`] (`incus.volume.list`): the type and name of each storage volume of one pool in one project, read only.
//! - [`pool_read`] (`incus.pool.read`): the driver and configuration of one storage pool, read only.
//! - [`profile_ensure`] (`incus.profile.ensure`): one profile's description and admitted keys, or its absence.
//! - [`profile_read`] (`incus.profile.read`): one profile's description, configuration, devices and users, or its absence, read only.
//! - [`project_ensure`] (`incus.project.ensure`): selected configuration of one project, or its absence.
//! - [`project_read`] (`incus.project.read`): one project's description, configuration and users, or its absence, read only.
//! - [`snapshot_ensure`] (`incus.snapshot.ensure`): one snapshot of one instance, or its absence.
//! - [`snapshot_rename`] (`incus.snapshot.rename`): rename one instance snapshot.
//! - [`volume_snapshot_ensure`] (`incus.volume.snapshot.ensure`): one snapshot of one custom storage volume, or its absence.
//! - [`volume_snapshot_rename`] (`incus.volume.snapshot.rename`): rename one custom volume snapshot.
//! - [`volume_read`] (`incus.volume.read`): the state, description, configuration, users and snapshots of one storage volume,
//!   read only.
//!
//! The Gateway sends every project, instance, snapshot and profile name. The socket is the Incus default unless the input
//! names another one. `incus.instance.ensure` and `incus.instance.read` also take `socket_root`: the socket is then resolved
//! inside that folder, so no link under it reaches a socket outside it.

mod acl;
mod acl_read;
mod api;
mod config;
mod device;
mod exec;
mod image;
#[cfg(test)]
mod exec_tests;
#[cfg(test)]
mod fake;
mod instance;
mod launch;
mod local;
mod listener;
mod list;
mod network;
mod pool;
mod profile;
mod project;
mod push;
mod read;
mod shift;
mod snapshot;
mod volume;
mod volume_read;
mod volume_snapshot;

#[cfg(test)]
mod local_tests;
#[cfg(test)]
mod read_tests;
#[cfg(test)]
mod resource_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod unshift_tests;

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub use acl::acl_ensure;
pub use acl_read::{acl_read, AclRead, AclRule};
pub use api::NodeSystem;
pub use config::config_ensure;
pub use device::{device_bind_guarded, device_ensure};
pub use exec::{plain_path, Executed, Inner};
pub use image::{image_read, Image};
pub use instance::instance_ensure;
pub use launch::instance_launch;
pub use local::{Local, LocalCommand};
pub use listener::{listener_ensure, listener_read, Listener};
pub use list::{volume_list, Volume, VolumeList};
pub use network::network_ensure;
pub use pool::{pool_read, PoolRead};
pub use profile::{profile_ensure, profile_read, ProfileRead};
pub use project::{project_ensure, project_read, ProjectRead};
pub use push::{instance_push, remote_read, volume_push, RemoteIdentity};
pub use read::{instance_read, Devices, Disk, Expanded, InstanceRead, Origin, Snapshot};
pub use snapshot::{snapshot_ensure, snapshot_rename};
pub use volume::volume_ensure;
pub use volume_read::{volume_read, VolumeRead};
pub use volume_snapshot::{volume_snapshot_ensure, volume_snapshot_rename};

/// Why a primitive failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs, such as Incus's own error. Never sent to the Gateway.
    pub detail: String,
}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// The Incus daemon's own socket when the input names none.
pub const DEFAULT_SOCKET: &str = "/var/lib/incus/unix.socket";

/// A project, pool, instance, volume, snapshot, ACL or device name: one URL path part, never `.`, `..` or a separator.
pub(crate) static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$").expect("a valid pattern"));

/// A pool, project, volume or snapshot name as Incus admits it for that resource: one path part that is not empty, `.` or
/// `..`, without a separator, white space or a control character, at most 255 bytes. So a 64-character image fingerprint, a
/// `#` or a `:` passes; the caller percent-encodes it wherever it goes into a path or query.
pub(crate) fn resource(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name.chars().any(|character| character == '/' || character.is_whitespace() || character.is_control())
}

/// Refuses the first name that is not a [`resource`] name, before any request.
pub(crate) fn resources(names: &[&str]) -> Result<(), Failure> {
    match names.iter().find(|name| !resource(name)) {
        Some(name) => Err(Failure::new("incus.input_invalid", format!("{name:?} is not an Incus resource name"))),
        None => Ok(()),
    }
}

/// Whether the resource must exist or be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Present,
    Absent,
}

/// Parses an input into its typed shape; an unknown field or a wrong type refuses before any request.
pub(crate) fn input<T: DeserializeOwned>(input: &Value) -> Result<T, Failure> {
    serde_json::from_value(input.clone())
        .map_err(|error| Failure::new("incus.input_invalid", error.to_string()))
}

/// Checks each name, the socket and the time limit, and opens the client.
pub(crate) fn connect(
    socket: Option<&str>,
    timeout_ms: u64,
    names: &[&str],
) -> Result<NodeSystem, Failure> {
    if let Some(name) = names.iter().find(|name| !NAME.is_match(name)) {
        return Err(Failure::new(
            "incus.input_invalid",
            format!("{name:?} is not an Incus name"),
        ));
    }
    if !(1_000..=600_000).contains(&timeout_ms) {
        return Err(Failure::new(
            "incus.input_invalid",
            "timeout_ms is outside 1000..=600000",
        ));
    }
    let socket = socket.unwrap_or(DEFAULT_SOCKET);
    if !socket.starts_with('/')
        || socket
            .split('/')
            .skip(1)
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "socket is not a plain absolute path",
        ));
    }
    Ok(NodeSystem::new(socket, Instant::now() + Duration::from_millis(timeout_ms)))
}

/// A value Incus stores as given: not empty, which Incus reads as unset, and not padded, which it trims.
pub(crate) fn plain(value: &str) -> bool {
    !value.is_empty() && value.trim() == value
}

/// The read-back after a change found the resource other than asked.
pub(crate) fn not_converged(what: &str) -> Failure {
    Failure::new(
        "incus.not_converged",
        format!("{what} reads back other than asked"),
    )
}

/// The optional inputs that this family's actions take, each with its block of the capability report and the wire name of the action that takes
/// it: the report (`features`) names those of the enabled actions, block by block, and the Gateway sends an input only to a
/// Node that names it.
#[must_use]
pub fn features() -> &'static [(u8, &'static str, &'static [&'static str])] {
    &[
        // The incus writes are receipt-fenced: an expiry before the target lock settles nothing, and the answer goes back only
        // after its `done` record.
        (9, "incus.acl.ensure", &["incus.acl.ensure_fenced"]),
        (9, "incus.device.ensure", &["incus.device.ensure_fenced", "incus.device.grow_only"]),
        (9, "incus.volume.ensure", &["incus.volume.ensure_fenced"]),
        // `incus.instance.read` takes `expanded: true`: the type, `ephemeral` and the expanded disk devices.
        (9, "incus.instance.read", &["incus.instance.read_expanded"]),
        // `incus.instance.ensure` `stopped` with `force` also stops a `Frozen` instance.
        (9, "incus.instance.ensure", &["incus.instance.stop_frozen"]),
        // `incus.volume.ensure` takes `with_snapshots` on `absent`: the delete takes the volume's snapshots and backups with it.
        (9, "incus.volume.ensure", &["incus.volume.absent_snapshots"]),
        // `incus.instance.read` takes `ready: true`: it waits for `GET /internal/ready` before it reads.
        (9, "incus.instance.read", &["incus.instance.read_ready"]),
        // `incus.instance.read` and `incus.instance.ensure` take `socket_root`: the socket resolved inside that folder. One family
        // enables both actions, so the feature is registered once.
        (9, "incus.instance.read", &["incus.socket_root"]),
        // `incus.instance.ensure` takes `unshift`: a stopped copy's root is shifted back by its source's recorded id map
        // before its start, on a btrfs pool.
        (9, "incus.instance.ensure", &["incus.instance.unshift"]),
        // `incus.instance.ensure` takes `config` with `source`: keys set in the copy's create, converged on an existing copy.
        (9, "incus.instance.ensure", &["incus.instance.ensure_config", "incus.instance.inherit_snapshot_settings"]),
        // `incus.instance.read` takes `devices: true`: the expanded configuration and every expanded device.
        (9, "incus.instance.read", &["incus.instance.read_devices", "incus.instance.read_ipv4"]),
        (9, "incus.instance.read", &["incus.instance.read_last_used_at"]),
        (9, "incus.snapshot.ensure", &["incus.snapshot.ensure_created_at"]),
        // `incus.volume.ensure` takes `take_from` on `present`: a missing volume is first renamed from that one of the same source.
        (9, "incus.volume.ensure", &["incus.volume.ensure_take"]),
        // `incus.acl.ensure` takes `etag` on `present`: the `PUT`'s `If-Match`. A delete takes none.
        (9, "incus.acl.ensure", &["incus.acl.ensure_etag"]),
        // `systemd.guest_service.start` takes `environment`: the service's variables, set as they are.
        (9, "systemd.guest_service.start", &["systemd.guest_service.environment"]),
    ]
}
