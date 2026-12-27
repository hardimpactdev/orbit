//! The Mac's local Remote Control link. No host messages travel on VM vsock.

use crate::{RoleSettings, state::NodeRemoteControlStatus};
use serde::{Deserialize, Serialize};
use std::{io, net::Ipv4Addr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The Orbit Agent owns this socket in a root-only writable directory.
pub const SOCKET: &str = "/var/run/orbit-remote-control.sock";

/// The console user's node.json.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub node: String,
    pub wireguard_ip: Ipv4Addr,
    pub wireguard_network: String,
}

/// Hub supplies the public identity with the macOS converge order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub target: Node,
    pub hub_key: [u8; 32],
}

impl Identity {
    /// Whether it names `node`, at a usable address.
    fn is_for(&self, node: &str) -> bool {
        self.target.node == node && !self.target.wireguard_ip.is_unspecified()
    }
}

/// The screen a `node.converge` order sets up on the Mac `node`: `Some` identity to serve it, `None` to remove it. The
/// order must turn Screen on with an identity for this node, or explicitly off without one. A Mac refuses anything else,
/// so the Hub sends this order only once `remote_control` was set.
///
/// # Errors
///
/// Returns why the Mac refuses the order.
pub fn screen_order(
    node: &str,
    settings: &RoleSettings,
    identity: Option<Identity>,
) -> Result<Option<Identity>, &'static str> {
    match (settings.remote_control, identity) {
        (Some(true), Some(identity)) if identity.is_for(node) => Ok(Some(identity)),
        (Some(false), None) => Ok(None),
        _ => Err("missing or inconsistent Remote Control identity"),
    }
}

/// What a Mac's device relay should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSettings {
    /// Serve devices.
    pub enabled: bool,
    /// Admit `agent` connections. Turning it off ends those connections alone.
    pub allow_agents: bool,
}

/// The params of [`crate::action::DEVICES_CONVERGE`]. Applying it never touches the Mac's screen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicesOrder {
    pub settings: DeviceSettings,
    /// Where to serve and whose tokens to accept: present exactly while enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
}

impl DevicesOrder {
    /// Whether the Mac `node` may apply this order.
    #[must_use]
    pub fn is_for(&self, node: &str) -> bool {
        match &self.identity {
            Some(identity) => self.settings.enabled && identity.is_for(node),
            None => !self.settings.enabled,
        }
    }

    /// What a Mac that applied this order reports as [`crate::state::NodeState::device_settings`]: the SHA-256 hex of the
    /// whole order. The identity counts, so a relay on an earlier address or Hub key never passes for current.
    #[must_use]
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(self).expect("a devices order serializes");
        format!("{:x}", Sha256::digest(bytes))
    }
}

/// The helper's current macOS privacy grants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub screen_capture: bool,
    pub accessibility: bool,
    pub post_events: bool,
}

/// Only readiness is published to Hub. The remaining fields stay on the Mac.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub status: NodeRemoteControlStatus,
    pub enabled: bool,
    pub permissions: Option<Permissions>,
    pub viewer: Option<String>,
}

/// The agent can update before the signed Remote Control bundle.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StatusFrame {
    Report(Report),
    Legacy(NodeRemoteControlStatus),
}

/// The Orbit Agent replays outstanding refusals before authorizing a connection.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Activate {
        identity: Identity,
    },
    DropPeer {
        peer_ip: Ipv4Addr,
        remaining_ms: u64,
    },
}

/// Read a bounded JSON frame. Keep the read future alive until the frame completes.
pub async fn read<T: serde::de::DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let len = reader.read_u16().await?;
    let mut body = vec![0; usize::from(len)];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body).map_err(io::Error::other)
}

/// Write one frame to the local socket.
pub async fn write(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> io::Result<()> {
    let body = serde_json::to_vec(message).map_err(io::Error::other)?;
    writer
        .write_u16(u16::try_from(body.len()).map_err(io::Error::other)?)
        .await?;
    writer.write_all(&body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_link_report_decodes_bare_and_structured_frames() {
        assert_eq!(
            serde_json::from_str::<StatusFrame>(r#""needs_permissions""#).unwrap(),
            StatusFrame::Legacy(NodeRemoteControlStatus::NeedsPermissions)
        );
        let report = Report {
            status: NodeRemoteControlStatus::NotRunning,
            enabled: false,
            permissions: Some(Permissions {
                screen_capture: true,
                ..Default::default()
            }),
            viewer: None,
        };
        let bytes = serde_json::to_vec(&report).unwrap();
        assert_eq!(
            serde_json::from_slice::<StatusFrame>(&bytes).unwrap(),
            StatusFrame::Report(report)
        );
    }
}
