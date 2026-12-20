//! The frozen cross-version preamble: `HELLO` and `SHUTDOWN`.
//!
//! Never change these types or their encoding. Every Commander and every host, of any protocol
//! version, must decode them, so that a mismatch ends in a clear `SHUTDOWN` rather than a decode
//! error. `tests/schema_fingerprint.rs` pins their source separately from the versioned schema.

use serde::{Deserialize, Serialize};

/// The first message each peer sends on a new connection, and the only other one the preamble has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Preamble {
    /// The sender's exact protocol identity.
    Hello(Hello),
    /// The sender is closing the connection.
    Shutdown {
        /// Why it is closing.
        reason: ShutdownReason,
    },
}

/// The identity both peers must share exactly before any control message flows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The sender's control-message schema version (`HOST_PROTOCOL_VERSION`).
    pub protocol_version: u32,
    /// Lowercase hex SHA-256 of the CEF archive the sender is built against.
    pub cef_archive_sha256: String,
    /// The sender's build channel, such as `release` or `dev`.
    pub channel: String,
}

/// Why a peer sent `SHUTDOWN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    /// The peers' `protocol_version` differ.
    ProtocolMismatch,
    /// The peers' `cef_archive_sha256` differ.
    ArchiveMismatch,
    /// The peers' `channel` differ.
    ChannelMismatch,
    /// The first message was not a well-formed `HELLO`.
    MalformedHello,
    /// The host is exiting.
    HostExiting,
    /// A newer host replaced this one.
    Replaced,
    /// A reason this build does not know.
    #[serde(other)]
    Other,
}

impl Hello {
    /// A `HELLO` at the current [`HOST_PROTOCOL_VERSION`](crate::HOST_PROTOCOL_VERSION).
    #[must_use]
    pub fn new(cef_archive_sha256: impl Into<String>, channel: impl Into<String>) -> Self {
        Self {
            protocol_version: crate::HOST_PROTOCOL_VERSION,
            cef_archive_sha256: cef_archive_sha256.into(),
            channel: channel.into(),
        }
    }
}

/// Checks that `remote` matches `local` exactly. The error is the `SHUTDOWN` reason to send.
pub fn negotiate(local: &Hello, remote: &Hello) -> Result<(), ShutdownReason> {
    if local.protocol_version != remote.protocol_version {
        return Err(ShutdownReason::ProtocolMismatch);
    }
    if local.cef_archive_sha256 != remote.cef_archive_sha256 {
        return Err(ShutdownReason::ArchiveMismatch);
    }
    if local.channel != remote.channel {
        return Err(ShutdownReason::ChannelMismatch);
    }
    Ok(())
}
