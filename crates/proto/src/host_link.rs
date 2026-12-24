//! The Mac's local Remote Control link. No host messages travel on VM vsock.

use crate::state::NodeRemoteControlStatus;
use serde::{Deserialize, Serialize};
use std::{io, net::Ipv4Addr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The Technician owns this socket in a root-only writable directory.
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

/// The Technician replays outstanding refusals before authorizing a connection.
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
