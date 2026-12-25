//! Safe client for Vault's Connected Apps XPC version 1 service.
//!
//! [`ConnectedApps::exchange`] carries one version-1 Vault JSON request to the per-user Mach
//! service [`SERVICE`] and brings back Vault's one reply. Each call discovers Vault's endpoint,
//! opens a fresh session to it, answers Vault's audit challenge and closes the session. Both
//! sessions pin Vault's signing identity (team `9SVJ4SYB9B`, signing identifier
//! `com.nckrtl.vault.mac`) before they activate: Developer ID or App Store with Hardened Runtime.
//! Unless Conn itself is such a release build (see [`trusts_development_vault`]), they also accept
//! a development-signed (Debug) Vault.
//!
//! On macOS a small Swift shim (`swift/Shim.swift`, built by `build.rs`) talks to Apple's `XPC`
//! framework; this crate's only `unsafe` code is the FFI in `mac.rs`. On every other platform
//! [`ConnectedApps::exchange`] resolves at once with [`Error::Unavailable`].
//!
//! There is no other transport and no fallback: an error is the call's outcome. The crate never
//! logs a frame.
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

#[cfg(all(target_os = "macos", feature = "fixture"))]
pub mod fixture;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(not(target_os = "macos"))]
mod stub;

#[cfg(target_os = "macos")]
use mac as imp;
#[cfg(not(target_os = "macos"))]
use stub as imp;

/// Vault's per-user Connected Apps Mach service.
pub const SERVICE: &str = "group.com.nckrtl.vault.connected-apps";

/// Largest request or reply payload, in bytes.
pub const MAX_FRAME: usize = 64 * 1024;

/// Why an exchange brought back no reply. Carries no frame contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Vault's service is missing, has no endpoint, or is not the Vault Conn trusts. Also the
    /// outcome on every platform other than macOS.
    #[error("Vault is unavailable")]
    Unavailable,
    /// Vault ended the session before its audit challenge: it turned this caller away.
    #[error("Vault refused the request")]
    Refused,
    /// The session broke after the challenge, the reply was malformed or too large, or the
    /// request was empty or larger than [`MAX_FRAME`].
    #[error("Vault stopped answering")]
    Interrupted,
}

/// Whether this process also trusts a development-signed (Debug) Vault.
///
/// It reads this process's own code signature, never the Cargo profile: `false` only for a
/// Hardened Runtime build with a valid Developer ID or App Store signature (the notarized
/// `dev.hardimpact.conn` release), which pins production Vault alone. Every other build (`dev`,
/// `dev-daily`, `dx`, a locally signed `bundle-app.sh release`, tests) returns `true`, matching
/// Vault, where only a Debug Vault answers such callers. Always `false` off macOS.
#[must_use]
pub fn trusts_development_vault() -> bool {
    imp::trusts_development_vault()
}

/// Whose signature a session's peer must carry.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerPin {
    /// Vault's signing identity.
    Vault,
    /// This executable's own code-directory hash (test fixture only).
    #[cfg_attr(
        not(feature = "fixture"),
        expect(dead_code, reason = "only the fixture pins itself")
    )]
    Current,
}

/// Where a call starts: Vault's Mach service, or a test fixture.
#[derive(Debug, Clone)]
pub(crate) enum Target {
    Service,
    #[cfg(all(target_os = "macos", feature = "fixture"))]
    Fixture {
        fixture: std::sync::Arc<fixture::Listener>,
        discovery: PeerPin,
        endpoint: PeerPin,
    },
}

/// A client for Vault's Connected Apps service. Cheap to clone.
#[derive(Debug, Clone)]
pub struct ConnectedApps {
    target: Target,
}

impl ConnectedApps {
    /// The client for the Vault app of the signed-in user.
    #[must_use]
    pub fn vault() -> Self {
        Self {
            target: Target::Service,
        }
    }

    /// Sends one request payload (UTF-8 JSON, at most [`MAX_FRAME`] bytes) and resolves with
    /// Vault's reply payload.
    ///
    /// The returned future settles exactly once. Dropping it before then cancels the exchange
    /// and closes its sessions, which Vault reads as the caller going away.
    #[must_use = "an exchange does nothing unless polled, and dropping it cancels it"]
    pub fn exchange(&self, payload: &[u8]) -> Exchange {
        Exchange {
            inner: imp::start(payload, &self.target),
        }
    }
}

/// One exchange in flight. Dropping it cancels the exchange.
#[derive(Debug)]
#[must_use = "an exchange does nothing unless polled, and dropping it cancels it"]
pub struct Exchange {
    inner: imp::Exchange,
}

impl Future for Exchange {
    type Output = Result<Vec<u8>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner).poll(cx)
    }
}
