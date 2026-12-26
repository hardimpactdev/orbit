//! The client of Orbit's message bus.
//!
//! - [`client`]: [`Client`] keeps one QUIC connection to the bus. It connects again on its own and then opens again what
//!   was open.
//! - [`link`]: one connection with its streams. The server uses it too.
//! - [`tls`]: who is at the other end. Only a certificate the Fleet Root CA signed itself counts.
//!
//! Nothing here logs or shows a payload: it may hold passwords. What holds one shows its length.

pub mod client;
pub mod link;
pub mod tls;

pub use client::{Client, Config, Credentials};
pub use orbit_bus_proto as proto;

use orbit_bus_proto::{FrameError, Id, Refusal};

/// Why something on the bus did not work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The bus, or the client that serves the subject, said no.
    Refused(Refusal),
    /// The connection or the stream ended.
    Lost(String),
    /// A frame could not be read or written.
    Frame(FrameError),
}

impl Error {
    /// The refusal's code, when this is one.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused(refusal) => Some(&refusal.code),
            _ => None,
        }
    }

    pub(crate) fn lost(why: impl std::fmt::Display) -> Self {
        Self::Lost(why.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Lost(why) => write!(f, "bus.lost: {why}"),
            Self::Frame(error) => write!(f, "bus.protocol: {error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<FrameError> for Error {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

/// A new random id.
///
/// # Errors
/// The OS has no randomness.
pub fn new_id() -> Result<Id, Error> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(Error::lost)?;
    Ok(Id(id))
}
