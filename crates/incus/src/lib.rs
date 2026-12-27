//! Incus primitives: each acts on one Incus resource through the Incus REST API over its unix socket. No primitive here
//! runs the `incus` command.
//!
//! - [`instance_ensure`]: one Incus instance, copied from a snapshot, running, stopped or absent; with `unshift`, a copy's
//!   root shifted back by its source's id map before its first start.
//! - [`instance_read`]: the state, configuration and snapshots of one Incus instance, and with `expanded` its type,
//!   `ephemeral` and expanded disk devices, read only.
//! - [`network_ensure`]: one managed bridge in one project, or its absence.
//! - [`acl_ensure`]: one network ACL in one project, with exactly the given rules, or its absence.
//! - [`instance_create`]: one container made from a local image alias, stopped.
//! - [`config_ensure`]: selected configuration keys of one instance, merged without clearing omitted keys.
//! - [`device_ensure`]: one device key of one instance with exactly the given configuration, or absent.
//! - [`pool_read`]: the driver and configuration of one storage pool, read only; [`pool_ensure`]: one pool that copies by
//!   clone, made with `btrfs` in a folder when missing.
//! - [`profile_ensure`], [`profile_read`]: one profile's description and admitted keys, or its absence.
//! - [`project_ensure`]: selected configuration of one project, or its absence.
//! - [`snapshot_ensure`]: one snapshot of one instance, or its absence.
//! - [`Local::image_alias`], [`Local::point_image_alias`], [`Local::launch`], [`Local::power`], [`Local::publish_image`]:
//!   local images, their aliases, and the containers that build them.
//! - [`Local`]: the node's own Incus, for reads and for one command run in a container with its output held in memory only.
//! - [`Inner`]: one command run inside one instance through the exec API, with its folder, user, group and environment
//!   ([`Session`]); an instance's address and a network's address, read only.
//!
//! The caller sends every project, instance, snapshot and profile name. The socket is the Incus default unless the input
//! names another one. `instance_ensure` and `instance_read` also take `socket_root`: the socket is then resolved inside
//! that folder, so no link under it reaches a socket outside it.

// Keep malformed-wire fixtures in the tests while calling the same typed operations as the agent.
#[cfg(test)]
macro_rules! incus_fixture {
    ($run:path, $input:expr $(,)?) => {
        $crate::input($input).and_then(|input| $run(&input))
    };
}

mod acl;
mod api;
mod backup;
mod config;
mod create;
mod device;
mod exec;
#[cfg(test)]
mod exec_tests;
#[cfg(any(test, feature = "test-util"))]
pub mod fake;
mod files;
mod image;
mod instance;
mod instance_profiles;
mod local;
mod network;
mod pool;
mod profile;
mod project;
mod read;
mod shift;
mod snapshot;
mod trust;
mod volume;

#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod import_tests;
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
#[cfg(test)]
use serde::de::DeserializeOwned;
#[cfg(test)]
use serde_json::Value;

pub use acl::{acl_ensure, acl_read, AclRead};
pub use acl::{Input as AclRequest, ReadInput as AclQuery, Rule as AclRule};
pub use api::NodeSystem;
pub use backup::BackupTarget;
pub use config::Input as ConfigRequest;
pub use config::{admitted as config_admitted, config_ensure};
pub use create::instance_create;
pub use create::{Input as CreateRequest, Root as RootDisk};
pub use device::device_ensure;
pub use device::Input as DeviceRequest;
pub use exec::{encoded, plain_path, Executed, Inner, Session};
pub use files::{FileInfo, FileKind, FileOwner, FilePath, FILE_NOT_REGULAR};
pub use image::{AliasTarget, Builder, Power, RemoteImage};
pub use instance::instance_ensure;
pub use instance::{
    Input as InstanceRequest, Socket, Source as SnapshotSource, State as InstanceState,
    Unshift as UnshiftSource,
};
pub use instance_profiles::instance_profiles_ensure;
pub use instance_profiles::Input as ProfilesRequest;
pub use local::{Local, LocalCommand, OutputCancel};
pub use network::network_ensure;
pub use network::Input as NetworkRequest;
pub use pool::{
    format_pool_size, parse_pool_size, pool_ensure, pool_read, pool_resize, PoolRead, PoolSpace,
};
pub use pool::{EnsureInput as PoolRequest, Input as PoolQuery, ResizeInput as PoolResizeRequest};
pub use profile::{profile_ensure, profile_read, ProfileRead};
pub use profile::{EnsureInput as ProfileRequest, ReadInput as ProfileQuery};
pub use project::project_ensure;
pub use project::EnsureInput as ProjectRequest;
pub use read::{
    instance_read, root_disk_usage, Devices, Disk, Expanded, InstanceRead, Origin, Snapshot,
};
pub use read::{Input as InstanceQuery, Readiness};
pub use snapshot::snapshot_ensure;
pub use snapshot::Input as SnapshotRequest;
pub use trust::{certificate_fingerprint_pem, ServerInfo};
pub use volume::{parse_size_bytes, volume_ensure};
pub use volume::{
    Input as VolumeRequest, PeerTls, VolumeCopyScope, VolumePushRefresh,
    TLS_PIN_MISMATCH as VOLUME_TLS_PIN_MISMATCH,
};

/// Why a primitive failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs, such as Incus's own error. Never sent to the Hub.
    pub detail: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for Failure {}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// The code for a wait on an operation Incus no longer holds: it answered 404, as it does a few seconds after the operation
/// ended. The operation's outcome is then unknown.
pub const OPERATION_GONE: &str = "incus.operation_gone";

/// The Incus daemon's own socket when the input names none.
pub const DEFAULT_SOCKET: &str = "/var/lib/incus/unix.socket";

/// The code of a call or command that did not end by its deadline.
pub const OPERATION_TIMEOUT: &str = api::TIMEOUT;

/// A project, pool, instance, volume, snapshot, ACL or device name: one URL path part, never `.`, `..` or a separator.
pub(crate) static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$").expect("a valid pattern"));

/// A pool, project, volume or snapshot name as Incus admits it for that resource: one path part that is not empty, `.` or
/// `..`, without a separator, white space or a control character, at most 255 bytes. So a 64-character image fingerprint, a
/// `#` or a `:` passes; the caller percent-encodes it wherever it goes into a path or query.
pub(crate) fn resource(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name.chars().any(|character| {
            character == '/' || character.is_whitespace() || character.is_control()
        })
}

/// Refuses the first name that is not a [`resource`] name, before any request.
pub(crate) fn resources(names: &[&str]) -> Result<(), Failure> {
    match names.iter().find(|name| !resource(name)) {
        Some(name) => Err(Failure::new(
            "incus.input_invalid",
            format!("{name:?} is not an Incus resource name"),
        )),
        None => Ok(()),
    }
}

/// Whether the resource must exist or be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum State {
    /// Keep the resource present.
    #[default]
    Present,
    /// Remove the resource.
    Absent,
}

/// Parses an input into its typed shape; an unknown field or a wrong type refuses before any request.
#[cfg(test)]
fn input<T: DeserializeOwned>(input: &Value) -> Result<T, Failure> {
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
    Ok(NodeSystem::new(
        socket,
        Instant::now() + Duration::from_millis(timeout_ms),
    ))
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
