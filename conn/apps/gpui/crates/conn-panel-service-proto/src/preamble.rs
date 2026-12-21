//! The frozen cross-version preamble: `HELLO`, `SHUTDOWN` and the service's `HELLO` reply.
//!
//! Never change these types or their encoding. Every Commander and every service, of any
//! protocol version, must decode them, so that a mismatch ends in a clear refusal rather than a
//! decode error. `tests/schema_fingerprint.rs` pins their source separately from the versioned
//! schema.

use serde::{Deserialize, Serialize};

/// A client's first frame on a new connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Preamble {
    /// The sender's exact protocol identity; the service answers with a [`HelloReply`].
    Hello(Hello),
    /// The sender asks the service to exit (`replaced`), or the service is closing the
    /// connection (`service_exiting`).
    Shutdown {
        /// Why.
        reason: ShutdownReason,
    },
}

/// The identity both peers must share exactly before any control message flows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The sender's control-message schema version (`PANEL_SERVICE_PROTOCOL_VERSION`).
    pub protocol_version: u32,
    /// The sender's build channel: `release` or `dev`.
    pub channel: String,
}

/// The service's answer to a client's `HELLO`: its own identity, and why it refused, if it did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloReply {
    /// The service's control-message schema version.
    pub protocol_version: u32,
    /// The service's build channel.
    pub channel: String,
    /// `None` when the connection is accepted; otherwise why it is refused (the service closes it
    /// then).
    #[serde(default)]
    pub refused: Option<ShutdownReason>,
}

/// Why a peer refused or closed a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    /// The peers' `protocol_version` differ.
    ProtocolMismatch,
    /// The peers' `channel` differ.
    ChannelMismatch,
    /// The first frame was not a well-formed preamble.
    MalformedHello,
    /// The service is exiting.
    ServiceExiting,
    /// A newer service replaces this one.
    Replaced,
    /// A reason this build does not know.
    #[serde(other)]
    Other,
}

impl Hello {
    /// A `HELLO` at the current
    /// [`PANEL_SERVICE_PROTOCOL_VERSION`](crate::PANEL_SERVICE_PROTOCOL_VERSION).
    #[must_use]
    pub fn new(channel: impl Into<String>) -> Self {
        Self {
            protocol_version: crate::PANEL_SERVICE_PROTOCOL_VERSION,
            channel: channel.into(),
        }
    }
}

/// Checks that `remote` matches `local` exactly. The error is the refusal reason.
///
/// # Errors
///
/// [`ShutdownReason::ProtocolMismatch`] or [`ShutdownReason::ChannelMismatch`].
pub fn negotiate(local: &Hello, remote: &Hello) -> Result<(), ShutdownReason> {
    if local.protocol_version != remote.protocol_version {
        return Err(ShutdownReason::ProtocolMismatch);
    }
    if local.channel != remote.channel {
        return Err(ShutdownReason::ChannelMismatch);
    }
    Ok(())
}
