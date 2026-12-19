//! The seam between [`super::VaultClient`] and the channel that carries its frames to Vault.
//!
//! A transport moves exactly one version-1 JSON request to Vault and returns Vault's one reply
//! payload. It knows nothing about the request's meaning. [`super::VaultClient`] owns everything
//! around it: the 64 KiB request and reply bounds, the shared limit of
//! [`MAX_IN_FLIGHT`] calls, the deadlines, and matching the reply to the request.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

/// Largest request or reply payload, in bytes (64 KiB, Vault's frame limit).
pub const MAX_FRAME: usize = 64 * 1024;

/// Most Vault calls in flight at once, across every [`super::VaultClient`] in the process.
pub const MAX_IN_FLIGHT: usize = 8;

/// One request on its way to Vault: its `id` and its UTF-8 JSON payload.
///
/// `Debug` never prints the payload, so a logged frame cannot leak a request's contents.
#[derive(Clone, PartialEq, Eq)]
pub struct VaultRequestFrame {
    id: String,
    payload: Vec<u8>,
}

impl VaultRequestFrame {
    pub(super) fn new(id: String, payload: Vec<u8>) -> Self {
        Self { id, payload }
    }

    /// The request's `id`, which Vault echoes in its reply.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The JSON payload, at most [`MAX_FRAME`] bytes.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }
}

impl fmt::Debug for VaultRequestFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultRequestFrame")
            .field("id", &self.id)
            .field("payload", &format_args!("<{} bytes>", self.payload.len()))
            .finish()
    }
}

/// Why a transport could not bring back Vault's reply. Carries no frame contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    /// Vault cannot be reached: it is not installed, not running, or not the Vault Conn trusts.
    #[error("Vault is unavailable")]
    Unavailable,
    /// Vault ended the exchange without a reply, as an older Vault or a refused caller does.
    #[error("Vault refused the request")]
    Refused,
    /// The connection broke, or Vault's reply could not be read.
    #[error("Vault stopped answering")]
    Interrupted,
}

/// The future of one exchange. Dropping it cancels the exchange.
pub type ExchangeFuture = Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send>>;

/// Carries one framed request to Vault and brings back its reply.
///
/// Implementations must:
///
/// - resolve at most once, with the raw reply payload or a [`TransportError`];
/// - release every resource (session, process, pipe) when the future is dropped, which is how
///   [`super::VaultClient`] cancels a call on timeout or when its caller goes away;
/// - never log the request or reply payloads.
///
/// Deadlines, size bounds and the concurrency limit are enforced by the client, not here.
pub trait VaultTransport: fmt::Debug + Send + Sync + 'static {
    /// Sends `request` and resolves with the payload of Vault's reply to it.
    fn exchange(&self, request: VaultRequestFrame) -> ExchangeFuture;
}
