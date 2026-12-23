//! The Mac's local Remote Control link. No host messages travel on VM vsock.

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
