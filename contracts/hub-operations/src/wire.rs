//! The Hub's answers' wire types, with the conventions of `orbit_hub_shared_operations::wire`: a
//! required field that may be `null` is an `Option` that is always written and must be present to
//! read; an optional field is skipped when absent. Unknown fields are ignored on read.
//!
//! With the `schema` feature each type also derives its JSON Schema, which
//! `orbit-hub-openapi` publishes as the document's component of the same shape. The doc
//! comments are the published descriptions.

use orbit_hub_shared_operations::wire::nullable;
use serde::{Deserialize, Serialize};

/// The Instance that serves an exact host name, as `instance:resolve` answers it: its ID and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InstanceResolution {
    /// Numeric ID of the active Instance whose published Route binds the host name.
    pub instance_id: i64,
}

/// Last host Remote Control report from a macOS node. Check the node's online status separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum NodeRemoteControlStatus {
    /// The app can accept connections.
    Ready,
    /// macOS permissions are missing.
    NeedsPermissions,
    /// The host app is stopped.
    NotRunning,
}

/// Last Remote Control Terminal report from a Linux or macOS node. Check the node's online status separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum NodeRemoteControlTerminalStatus {
    /// The node was not told to serve a Terminal.
    Off,
    /// The Terminal is on, and its software is not on the node.
    NotInstalled,
    /// The node is starting it.
    Starting,
    /// The node serves it.
    Ready,
    /// The node could not start it.
    Failed,
}

/// Whether one device platform of a Mac can serve devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum DevicePlatformStatus {
    /// The Mac is setting the platform up.
    Starting,
    /// The platform can serve devices.
    Ready,
    /// Xcode is not installed or not usable.
    XcodeMissing,
    /// The Android SDK is not installed or not usable.
    AndroidSdkMissing,
    /// The platform cannot be reached. The Hub answers this for every platform of a Mac that is not online.
    Offline,
}

/// Each device platform's status on a Mac with Simulators on. A platform the Mac has not reported is absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodeDevices {
    /// iOS Simulator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios: Option<DevicePlatformStatus>,
    /// Android emulator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android: Option<DevicePlatformStatus>,
}

impl NodeDevices {
    /// Every platform unreachable: what a Mac without presence offers, whatever it reported last.
    pub const OFFLINE: Self = Self {
        ios: Some(DevicePlatformStatus::Offline),
        android: Some(DevicePlatformStatus::Offline),
    };
}

/// A Mac whose devices an Instance's agents may use. It carries no address: the Instance's host connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AgentDeviceNode {
    /// The Mac's node name.
    pub name: String,
    /// Each device platform's status. Empty until the Mac reports one.
    pub platforms: NodeDevices,
}

/// The Macs whose devices an Instance's agents may use now, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AgentDeviceNodes {
    /// The Macs.
    pub nodes: Vec<AgentDeviceNode>,
}

/// A connect token for a Mac's device relay. The token's format and claims are `orbit_proto::remote_control`'s; the
/// relay's port, path and operations are `orbit_hub_shared_operations::device_relay`'s.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeviceToken {
    /// The signed connect token: `base64url(claims JSON).base64url(ed25519 signature)`, unpadded. Single use.
    pub token: String,
    /// When the token expires, Unix seconds: 60 seconds after it was issued.
    pub expires_at: i64,
    /// The device relay on the Mac's WireGuard address: `http://<node wireguard_ip>:3790`.
    pub url: String,
}

impl std::fmt::Debug for DeviceToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("url", &self.url)
            .finish()
    }
}

/// A Remote Control connect token for a node or Instance. The token's format and claims are
/// `orbit_proto::remote_control`'s.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RemoteControlToken {
    /// The signed connect token: `base64url(claims JSON).base64url(ed25519 signature)`, unpadded. Single use.
    pub token: String,
    /// When the token expires, Unix seconds: 60 seconds after it was issued.
    pub expires_at: i64,
    /// Where the viewer connects. A host uses port 3780 on its WireGuard address. An Instance uses its reserved private route.
    pub url: String,
}

impl std::fmt::Debug for RemoteControlToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteControlToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("url", &self.url)
            .finish()
    }
}

/// The Project and Instance that own a path in an Orbit Instance's Conn environment, as `project:destination:resolve`
/// answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProjectDestination {
    /// Numeric ID of the Instance's Project.
    pub project_id: i64,
    /// The Project's slug.
    pub project_slug: String,
    /// Numeric ID of the active Instance that holds the Conn environment.
    pub instance_id: i64,
    /// The Instance's root, else the Project's root: a path relative to `/srv/workspace`, or null when neither sets one.
    #[serde(deserialize_with = "nullable")]
    pub effective_root: Option<String>,
}
