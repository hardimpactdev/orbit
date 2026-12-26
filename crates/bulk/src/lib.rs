//! Orbit's bulk lane: artifacts such as Instance exports, database archives and signed apps move between two principals
//! over TCP with mutual TLS under the Fleet Root CA, never through NATS.
//!
//! - [`ticket`]: what the Hub signs. A [`ticket::Verified`] ticket names the artifact, its two ends, the direction, the
//!   size cap and the digest. Every end checks it before it reads or writes a byte.
//! - [`identity`]: the certificate that proves which node, Hub or relay is at the other end.
//! - [`rendezvous`]: how both ends of a transfer meet at a relay when neither reaches the other directly.
//! - `session`, `staging`, `lane` (feature `transfer`): the block protocol with BLAKE3 checkpoints, the durable staged
//!   and partial files behind it, and the client that picks a path and resumes.

pub mod identity;
pub mod net;
pub mod rendezvous;
pub mod ticket;

#[cfg(feature = "transfer")]
pub mod lane;
#[cfg(feature = "transfer")]
pub mod session;
#[cfg(feature = "transfer")]
pub mod staging;

#[cfg(feature = "transfer")]
pub use lane::runtime;

/// The port a node's agent serves its staged artifacts to peers on.
pub const PEER_PORT: u16 = 4460;
/// The port the Hub serves and takes artifacts on.
pub const HUB_PORT: u16 = 4461;
/// The port a relay listens on.
pub const RELAY_PORT: u16 = 4462;

/// An artifact's name: 1 to 128 letters, digits, `-`, `_` or `.`, never starting with a dot. It names a folder.
#[must_use]
pub fn valid_artifact(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether `text` is a SHA-256 in lowercase hexadecimal.
#[must_use]
pub fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The current Unix time in seconds.
#[must_use]
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Why a transfer stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The other end, or this end's own check, refused it. Trying again changes nothing.
    Refused { code: String, message: String },
    /// The connection failed or ended early. A new connection resumes at the last checkpoint.
    Transport(String),
    /// This end could not read or write its own file.
    Local(String),
}

impl Error {
    pub fn refused(code: &str, message: impl std::fmt::Display) -> Self {
        Self::Refused {
            code: code.to_owned(),
            message: message.to_string(),
        }
    }

    /// The refusal's code, when this is one.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { code, message } => write!(f, "{code}: {message}"),
            Self::Transport(message) => write!(f, "bulk.connection_failed: {message}"),
            Self::Local(message) => write!(f, "bulk.local_file: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// The codes of [`Error::Refused`].
pub mod code {
    pub const TICKET_INVALID: &str = "bulk.ticket_invalid";
    pub const TICKET_EXPIRED: &str = "bulk.ticket_expired";
    /// The ticket names another principal than the one at this end or the other.
    pub const WRONG_PEER: &str = "bulk.wrong_peer";
    /// The ticket allows another direction.
    pub const WRONG_DIRECTION: &str = "bulk.wrong_direction";
    /// The ticket is for other content than the artifact holds.
    pub const WRONG_ARTIFACT: &str = "bulk.wrong_artifact";
    pub const MISSING: &str = "bulk.artifact_missing";
    pub const TOO_LARGE: &str = "bulk.too_large";
    pub const DIGEST_MISMATCH: &str = "bulk.digest_mismatch";
    /// The artifact is stored, or its write-once name was used before.
    pub const WRITE_ONCE: &str = "bulk.write_once";
    /// Every transfer slot, or the artifact itself, is in use. The one refusal worth trying again.
    pub const BUSY: &str = "bulk.busy";
}
