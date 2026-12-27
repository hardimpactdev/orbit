//! The wire format of Orbit's message bus, which `orbit-bus` serves over QUIC.
//!
//! A connection carries many two-way streams. A stream carries frames. A [`Frame`] is a head, one of the `serde` types
//! here in postcard, followed by the payload's own bytes to the frame's end. The bus never looks into a payload.
//!
//! The client opens every stream but one kind:
//!
//! - The first stream is the control stream ([`control`]). The client says [`control::Hello`] and the bus answers
//!   [`control::Welcome`]. Afterwards the client publishes on it, and the bus tells whether the Hub is connected.
//! - Every other stream starts with one [`stream::Open`]: a subscription, a call, a log, a presence watch, a directory
//!   update or an inspection. Ending the stream ends what it opened, except the work of a call, which only a
//!   cancellation ends ([`stream::Open::Call`]).
//! - The bus opens a stream to a client that serves a subject, for each call or log ([`stream::Incoming`]).
//!
//! What may be said is decided by the directory the Hub gives the bus ([`directory`]). A person's app proves itself with
//! a ticket the Hub signed ([`ticket`]). A node acts only on orders the Hub signed ([`order`]).

use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub mod control;
pub mod directory;
pub mod endpoint;
pub mod fleet;
pub mod inspect;
pub mod order;
pub mod principal;
pub mod stream;
pub mod subject;
pub mod ticket;

pub use directory::{Acl, Directory, Stamp};
pub use endpoint::Endpoint;
pub use principal::Principal;

/// The version both ends must speak. It is also in the TLS protocol name ([`ALPN`]).
pub const VERSION: u16 = 1;
/// The TLS application protocol.
pub const ALPN: &[u8] = b"orbit-bus/1";
/// The UDP port the bus listens on.
pub const PORT: u16 = 4470;

/// The most payload bytes in one frame. A node's whole settings or state fit in one, and so does the largest lockfile the
/// Hub reads from a node (8 MiB), also when JSON escapes it.
pub const MAX_PAYLOAD: usize = 16 << 20;
/// The most bytes in one frame, its head included.
pub const MAX_FRAME: usize = MAX_PAYLOAD + 16 * 1024;

/// An id of 128 random bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Id(pub [u8; 16]);

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl std::fmt::Debug for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Why a frame could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The frame or its payload is larger than allowed.
    TooLarge,
    /// The head is not of the expected type.
    Malformed,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "the frame is too large",
            Self::Malformed => "the frame is malformed",
        })
    }
}

impl std::error::Error for FrameError {}

/// One message on a stream.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame<H> {
    /// What the frame says.
    pub head: H,
    /// The sender's own bytes, as they are.
    pub payload: Bytes,
}

/// Shows how long the payload is, never what it says: it may hold passwords.
impl<H: std::fmt::Debug> std::fmt::Debug for Frame<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("head", &self.head)
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

impl<H> Frame<H> {
    /// A frame with a payload.
    pub const fn new(head: H, payload: Bytes) -> Self {
        Self { head, payload }
    }
}

impl<H> From<H> for Frame<H> {
    fn from(head: H) -> Self {
        Self::new(head, Bytes::new())
    }
}

impl<H: Serialize> Frame<H> {
    /// The frame's bytes.
    ///
    /// # Errors
    /// [`FrameError::TooLarge`].
    pub fn encode(&self) -> Result<Bytes, FrameError> {
        let head = postcard::to_allocvec(&self.head).map_err(|_| FrameError::Malformed)?;
        if self.payload.len() > MAX_PAYLOAD || head.len() + self.payload.len() > MAX_FRAME {
            return Err(FrameError::TooLarge);
        }
        if self.payload.is_empty() {
            return Ok(head.into());
        }
        let mut frame = BytesMut::with_capacity(head.len() + self.payload.len());
        frame.extend_from_slice(&head);
        frame.extend_from_slice(&self.payload);
        Ok(frame.freeze())
    }
}

impl<H: DeserializeOwned> Frame<H> {
    /// Reads a frame. Its payload shares the memory of `frame`.
    ///
    /// # Errors
    /// [`FrameError`].
    pub fn decode(frame: &Bytes) -> Result<Self, FrameError> {
        if frame.len() > MAX_FRAME {
            return Err(FrameError::TooLarge);
        }
        let (head, payload) =
            postcard::take_from_bytes(frame).map_err(|_| FrameError::Malformed)?;
        if payload.len() > MAX_PAYLOAD {
            return Err(FrameError::TooLarge);
        }
        let payload = frame.slice(frame.len() - payload.len()..);
        Ok(Self { head, payload })
    }
}

/// Why the bus, or the end behind it, said no.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// One of [`code`], or the code of the end that serves the subject.
    pub code: String,
    /// The reason in words.
    pub message: String,
}

impl Refusal {
    /// A refusal.
    pub fn new(code: &str, message: impl std::fmt::Display) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_string(),
        }
    }
}

impl std::str::FromStr for Refusal {
    type Err = std::convert::Infallible;

    /// Reads what [`Display`](std::fmt::Display) wrote. A text without a code is a [`code::PROTOCOL`] refusal.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (code, message) = text.split_once(": ").unwrap_or((code::PROTOCOL, text));
        Ok(Self::new(code, message))
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Refusal {}

/// The codes the bus itself refuses with.
pub mod code {
    /// The peer speaks another version or broke the protocol.
    pub const PROTOCOL: &str = "bus.protocol";
    /// No certificate and no ticket proves who the peer is.
    pub const UNAUTHENTICATED: &str = "bus.unauthenticated";
    /// The directory does not name the principal, or revoked its certificate.
    pub const UNKNOWN_PRINCIPAL: &str = "bus.unknown_principal";
    /// The principal was connected when the directory dropped it.
    pub const REVOKED: &str = "bus.revoked";
    /// The ticket's signature, shape or user is wrong.
    pub const TICKET_INVALID: &str = "bus.ticket_invalid";
    /// The ticket's time is over, or has not come.
    pub const TICKET_EXPIRED: &str = "bus.ticket_expired";
    /// The Hub is away for too long to let another person's app in, or did not give the bus its directory yet.
    pub const HUB_OFFLINE: &str = "bus.hub_offline";
    /// The principal's rights do not cover the subject.
    pub const FORBIDDEN: &str = "bus.forbidden";
    /// The subject or pattern is not a valid one.
    pub const SUBJECT_INVALID: &str = "bus.subject_invalid";
    /// The principal reached one of its limits.
    pub const QUOTA: &str = "bus.quota";
    /// No connected client serves the subject.
    pub const NO_SERVICE: &str = "bus.no_service";
    /// The client that served the call went away before it answered.
    pub const SERVICE_LOST: &str = "bus.service_lost";
    /// The call took longer than the caller allowed.
    pub const TIMEOUT: &str = "bus.timeout";
    /// The caller cancelled the call.
    pub const CANCELLED: &str = "bus.cancelled";
    /// A newer connection of the same session took this one's place.
    pub const REPLACED: &str = "bus.replaced";
    /// Another Hub took this one's place. It is final: no later connection of this Hub's session is let in either.
    pub const HUB_SUPERSEDED: &str = "bus.hub_superseded";
    /// The bus stops.
    pub const SHUTDOWN: &str = "bus.shutdown";
    /// The directory is older than the one the bus holds from the same Hub, or a newer connection of the Hub owns it.
    pub const DIRECTORY_STALE: &str = "bus.directory_stale";
    /// The directory has the version the bus holds and another content, or not the content its stamp names.
    pub const DIRECTORY_CONFLICT: &str = "bus.directory_conflict";
    /// The order is not one the Hub signed as such.
    pub const ORDER_INVALID: &str = "order.invalid";
    /// The order is for another node.
    pub const ORDER_WRONG_NODE: &str = "order.wrong_node";
    /// The order's time is over.
    pub const ORDER_EXPIRED: &str = "order.expired";
    /// The bus could not do its own work.
    pub const INTERNAL: &str = "bus.internal";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::Open;

    #[test]
    fn a_frame_keeps_its_payload_byte_for_byte_and_shares_its_memory() {
        let head = Open::Log {
            subject: "node.mini.log".into(),
        };
        let sent = Frame::new(head, Bytes::from_static(b"\0opaque\xff"));
        let shown = format!("{sent:?}");
        assert!(shown.contains("node.mini.log") && !shown.contains("opaque"));
        let bytes = sent.encode().unwrap();
        let read = Frame::<Open>::decode(&bytes).unwrap();
        assert_eq!(read, sent);
        assert_eq!(
            read.payload.as_ptr(),
            bytes[bytes.len() - read.payload.len()..].as_ptr()
        );
    }

    #[test]
    fn a_frame_has_a_largest_size_and_a_type() {
        let open = |len| Frame::new(Open::Inspect, Bytes::from(vec![0; len]));
        assert!(open(MAX_PAYLOAD).encode().is_ok());
        assert_eq!(open(MAX_PAYLOAD + 1).encode(), Err(FrameError::TooLarge));
        let large = Bytes::from(vec![0; MAX_FRAME + 1]);
        assert_eq!(Frame::<Open>::decode(&large), Err(FrameError::TooLarge));
        for bytes in [&b""[..], &[0xff; 9]] {
            let read = Frame::<Open>::decode(&Bytes::copy_from_slice(bytes));
            assert_eq!(read, Err(FrameError::Malformed));
        }
    }
}
