//! The state link between a macOS VM's Remote Control and the host Orbit Agent.
//!
//! Remote Control runs inside each VMPal clone and holds one connection to the host over vsock port [`VSOCK_PORT`].
//! VMPal forwards that port `to-mac` into a per-Instance Unix socket the Orbit Agent listens on
//! (`--vsock-forward 5780:<socket>:to-mac`). The link carries state only, never video:
//!
//! - an open link means the VM runs, a closed one that it stopped;
//! - the VM's IPv4 address and whether Remote Control is ready travel over it as [`Message::Status`].
//!
//! # Framing
//!
//! Each message is one frame: a 4-byte big-endian length, then that many bytes of JSON ([`Message`]). A frame longer
//! than [`MAX_FRAME_LEN`] is a protocol error and closes the link.
//!
//! # Exchange
//!
//! 1. The guest opens the link and sends [`Message::Hello`] with its Instance ID and [`VERSION`]. The host closes a link
//!    whose first message is not a hello for the Instance the socket belongs to, or names another version.
//! 2. The guest sends [`Message::Status`] whenever its address or readiness changes; the latest one counts.
//! 3. Either side may send [`Message::Ping`]; the other answers [`Message::Pong`]. The host pings every
//!    [`PING_INTERVAL`]. A side that receives no ping or pong for [`LIVENESS_TIMEOUT`] counts the link as closed. This is
//!    a liveness deadline, not a periodic report: nothing is published while the state stays the same.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The guest vsock port Remote Control connects to. VMPal forwards it into the Instance's host socket.
pub const VSOCK_PORT: u32 = 5780;

/// The only link version this host speaks.
pub const VERSION: u32 = 1;

/// How long a link stays open without a ping or a pong.
pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(15);

/// How often the host pings, well inside [`LIVENESS_TIMEOUT`].
pub const PING_INTERVAL: Duration = Duration::from_secs(5);

/// The largest JSON body a frame may carry.
pub const MAX_FRAME_LEN: u32 = 16 * 1024;

/// One message on the link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// The guest's first message: the Instance it belongs to and the link version it speaks.
    Hello { instance_id: u64, version: u32 },
    /// The guest's current IPv4 address, when it has one, and whether Remote Control accepts viewers.
    Status {
        ip: Option<Ipv4Addr>,
        remote_control_ready: bool,
    },
    /// Asks the other side to answer [`Message::Pong`].
    Ping,
    /// The answer to [`Message::Ping`].
    Pong,
}

/// Why a frame could not be read or written.
#[derive(Debug)]
pub enum FrameError {
    /// The stream failed or ended.
    Io(std::io::Error),
    /// The frame announced more than [`MAX_FRAME_LEN`] bytes.
    TooLong(u32),
    /// The body is not a [`Message`].
    Malformed(serde_json::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "link i/o: {error}"),
            Self::TooLong(len) => write!(f, "frame of {len} bytes exceeds {MAX_FRAME_LEN}"),
            Self::Malformed(error) => write!(f, "malformed link message: {error}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<std::io::Error> for FrameError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// The bytes of one frame carrying `message`.
#[must_use]
pub fn encode(message: &Message) -> Vec<u8> {
    let body = serde_json::to_vec(message).expect("a link message serializes");
    let len = u32::try_from(body.len()).expect("a link message fits a frame");
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    frame
}

/// The message a frame's body carries.
///
/// # Errors
/// The body is not a [`Message`].
pub fn decode(body: &[u8]) -> Result<Message, serde_json::Error> {
    serde_json::from_slice(body)
}

/// Reads one frame from `reader`.
///
/// # Errors
/// The stream fails or ends, the frame is longer than [`MAX_FRAME_LEN`], or its body is not a [`Message`].
pub async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Message, FrameError> {
    let len = reader.read_u32().await?;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::TooLong(len));
    }
    let mut body = vec![0; len as usize];
    reader.read_exact(&mut body).await?;
    decode(&body).map_err(FrameError::Malformed)
}

/// Writes `message` as one frame to `writer` and flushes it.
///
/// # Errors
/// The stream fails.
pub async fn write<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Message,
) -> Result<(), FrameError> {
    writer.write_all(&encode(message)).await?;
    writer.flush().await?;
    Ok(())
}

/// What the host last learned about one VM over its link, as the node state reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmObservation {
    /// Whether a link is open: the VM runs.
    pub running: bool,
    /// The VM's IPv4 address from its latest status; none before the first status and after the link closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<Ipv4Addr>,
    /// Whether Remote Control accepts viewers.
    pub remote_control: RemoteControlStatus,
}

/// Whether the VM's Remote Control accepts viewers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteControlStatus {
    /// It accepts viewers.
    Ready,
    /// It runs but does not accept viewers yet, or the VM stopped.
    NotReady,
}

impl RemoteControlStatus {
    /// The status a [`Message::Status`] reports.
    #[must_use]
    pub const fn from_ready(ready: bool) -> Self {
        if ready { Self::Ready } else { Self::NotReady }
    }

    /// The name the Hub stores and shows.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotReady => "not_ready",
        }
    }
}

impl VmObservation {
    /// A VM whose link just opened, before its first status.
    #[must_use]
    pub const fn opened() -> Self {
        Self {
            running: true,
            ip: None,
            remote_control: RemoteControlStatus::NotReady,
        }
    }

    /// A VM whose link closed.
    #[must_use]
    pub const fn stopped() -> Self {
        Self {
            running: false,
            ip: None,
            remote_control: RemoteControlStatus::NotReady,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_have_the_documented_wire_shape() {
        let cases = [
            (
                Message::Hello {
                    instance_id: 7,
                    version: VERSION,
                },
                json!({"type": "hello", "instance_id": 7, "version": 1}),
            ),
            (
                Message::Status {
                    ip: Some(Ipv4Addr::new(192, 168, 64, 5)),
                    remote_control_ready: true,
                },
                json!({"type": "status", "ip": "192.168.64.5", "remote_control_ready": true}),
            ),
            (
                Message::Status {
                    ip: None,
                    remote_control_ready: false,
                },
                json!({"type": "status", "ip": null, "remote_control_ready": false}),
            ),
            (Message::Ping, json!({"type": "ping"})),
            (Message::Pong, json!({"type": "pong"})),
        ];
        for (message, wire) in cases {
            assert_eq!(serde_json::to_value(&message).unwrap(), wire);
            assert_eq!(serde_json::from_value::<Message>(wire).unwrap(), message);
        }
    }

    #[tokio::test]
    async fn a_frame_is_a_big_endian_length_and_json() {
        let frame = encode(&Message::Ping);
        assert_eq!(&frame[..4], &[0, 0, 0, 15]);
        assert_eq!(&frame[4..], br#"{"type":"ping"}"#);

        let mut buffer = Vec::new();
        write(&mut buffer, &Message::Pong).await.unwrap();
        write(
            &mut buffer,
            &Message::Hello {
                instance_id: 9,
                version: 1,
            },
        )
        .await
        .unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(read(&mut reader).await.unwrap(), Message::Pong);
        assert_eq!(
            read(&mut reader).await.unwrap(),
            Message::Hello {
                instance_id: 9,
                version: 1
            }
        );
        assert!(matches!(read(&mut reader).await, Err(FrameError::Io(_))));
    }

    #[tokio::test]
    async fn an_oversized_or_malformed_frame_is_refused() {
        let mut long = (MAX_FRAME_LEN + 1).to_be_bytes().to_vec();
        long.extend_from_slice(b"{}");
        assert!(matches!(
            read(&mut long.as_slice()).await,
            Err(FrameError::TooLong(len)) if len == MAX_FRAME_LEN + 1
        ));
        let mut bad = 2u32.to_be_bytes().to_vec();
        bad.extend_from_slice(b"{}");
        assert!(matches!(
            read(&mut bad.as_slice()).await,
            Err(FrameError::Malformed(_))
        ));
    }

    #[test]
    fn an_observation_names_its_remote_control_status() {
        let observed = VmObservation {
            running: true,
            ip: Some(Ipv4Addr::new(192, 168, 64, 9)),
            remote_control: RemoteControlStatus::Ready,
        };
        let wire = json!({"running": true, "ip": "192.168.64.9", "remote_control": "ready"});
        assert_eq!(serde_json::to_value(&observed).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<VmObservation>(wire).unwrap(),
            observed
        );
        assert_eq!(
            serde_json::to_value(VmObservation::stopped()).unwrap(),
            json!({"running": false, "remote_control": "not_ready"})
        );
    }
}
