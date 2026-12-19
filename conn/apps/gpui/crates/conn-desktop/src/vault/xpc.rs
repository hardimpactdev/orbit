//! The production transport: Vault's Connected Apps XPC version 1 service.
//!
//! Each exchange discovers Vault through its per-user Mach service, opens one fresh session to
//! Vault's endpoint, answers Vault's audit challenge and brings back the one result frame (see
//! `conn-vault-xpc`). Both sessions pin Vault's signing identity. There is no other transport and
//! no fallback: off macOS, or when Vault is missing, untrusted or not answering, the exchange
//! fails and [`super::VaultClient`] reports Vault as unavailable.

use conn_vault_xpc::{ConnectedApps, Error};

use super::transport::{ExchangeFuture, TransportError, VaultRequestFrame, VaultTransport};

#[derive(Debug, Clone)]
pub(super) struct ConnectedAppsTransport {
    client: ConnectedApps,
}

impl ConnectedAppsTransport {
    /// The transport to the signed-in user's Vault.
    pub(super) fn vault() -> Self {
        Self::new(ConnectedApps::vault())
    }

    /// The transport through `client` (tests pass a fixture's client).
    pub(super) fn new(client: ConnectedApps) -> Self {
        Self { client }
    }
}

impl VaultTransport for ConnectedAppsTransport {
    /// Dropping the future drops the XPC exchange, which cancels its sessions.
    fn exchange(&self, request: VaultRequestFrame) -> ExchangeFuture {
        let exchange = self.client.exchange(request.payload());
        Box::pin(async move { exchange.await.map_err(transport_error) })
    }
}

fn transport_error(error: Error) -> TransportError {
    match error {
        Error::Unavailable => TransportError::Unavailable,
        Error::Refused => TransportError::Refused,
        _ => TransportError::Interrupted,
    }
}
