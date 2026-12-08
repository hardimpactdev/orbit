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
//! - [`project_ensure`], [`project_read`]: selected configuration of one project, or its absence.
//! - [`snapshot_ensure`]: one snapshot of one instance, or its absence; [`snapshot_rename`]: one snapshot renamed.
//! - [`image_read`]: one local image by fingerprint or alias, read only.
//! - [`Local`]: the node's own Incus, for reads and for one command run in a container with its output held in memory only.
//! - [`Inner`]: one command run inside one instance through the exec API, with its folder, user, group and environment
//!   ([`Session`]); an instance's address and a network's address, read only.
//!
//! The caller sends every project, instance, snapshot and profile name. The socket is the Incus default unless the input
//! names another one. `instance_ensure` and `instance_read` also take `socket_root`: the socket is then resolved inside
//! that folder, so no link under it reaches a socket outside it.

mod acl;
mod api;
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
mod local;
mod network;
mod pool;
mod profile;
mod project;
mod read;
mod shift;
mod snapshot;
mod volume;
mod volume_read;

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
pub use api::NodeSystem;
pub use config::config_ensure;
pub use create::instance_create;
pub use device::{device_bind_guarded, device_ensure};
pub use exec::{plain_path, Executed, Inner, Session};
pub use files::{FileOwner, FilePath};
pub use image::{image_read, Image};
pub use instance::instance_ensure;
pub use local::{Local, LocalCommand};
pub use network::network_ensure;
pub use pool::{pool_ensure, pool_read, PoolRead};
pub use profile::{profile_ensure, profile_read, ProfileRead};
pub use project::{project_ensure, project_read, ProjectRead};
pub use read::{instance_read, Devices, Disk, Expanded, InstanceRead, Origin, Snapshot};
pub use snapshot::{snapshot_ensure, snapshot_rename};
pub use volume::volume_ensure;
pub use volume_read::{volume_read, VolumeRead};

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
