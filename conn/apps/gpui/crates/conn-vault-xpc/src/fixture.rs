//! An in-process stand-in for Vault's Connected Apps service, for tests (feature `fixture`).
//!
//! [`Fixture::start`] runs two anonymous `XPCListener`s in this process: a discovery directory
//! like Vault's LaunchAgent, and an endpoint listener that behaves like Vault's
//! `ConnectedAppsXPC.Call` in the chosen [`Mode`]. [`Fixture::client`] returns a
//! [`ConnectedApps`] that goes through the very same Swift client code as production, except
//! that it pins this test executable instead of Vault.

use std::ffi::{CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use crate::{ConnectedApps, PeerPin, Target};

unsafe extern "C" {
    fn conn_vault_xpc_fixture_start(mode: i32, delay_ms: i32) -> *mut c_void;
    fn conn_vault_xpc_fixture_stats(fixture: *const c_void, out: *mut i64, count: usize);
    fn conn_vault_xpc_fixture_stop(fixture: *mut c_void);
    fn conn_vault_xpc_fixture_is_release_signed(path: *const c_char) -> bool;
}

/// Whether the code at `path` counts as a release build under the rule
/// [`crate::trusts_development_vault`] applies to this process: Hardened Runtime plus a valid
/// Developer ID or App Store signature.
#[must_use]
pub fn is_release_signed(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    unsafe { conn_vault_xpc_fixture_is_release_signed(path.as_ptr()) }
}

/// How the stand-in Vault answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Challenge, then reply with the request's own payload after the delay.
    Echo(Duration),
    /// Challenge, then never reply.
    Hang,
    /// End the session on the request, before any challenge.
    Refuse,
    /// Challenge, then end the session.
    DropAfterChallenge,
    /// Challenge, then reply with one byte more than 64 KiB.
    Oversized,
    /// Discovery answers without an endpoint.
    NoEndpoint,
    /// Reply without sending the challenge first.
    SkipChallenge,
}

impl Mode {
    fn code(self) -> (i32, i32) {
        match self {
            Self::Echo(delay) => (0, i32::try_from(delay.as_millis()).unwrap_or(i32::MAX)),
            Self::Hang => (1, 0),
            Self::Refuse => (2, 0),
            Self::DropAfterChallenge => (3, 0),
            Self::Oversized => (4, 0),
            Self::NoEndpoint => (5, 0),
            Self::SkipChallenge => (6, 0),
        }
    }
}

/// Which side of a call pins Vault's real identity, which this test executable never has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pinned {
    /// Neither: both sessions pin this executable.
    Neither,
    /// The discovery session pins Vault.
    Discovery,
    /// The endpoint session pins Vault.
    Endpoint,
}

/// Counters the stand-in keeps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Discovery queries answered.
    pub discoveries: i64,
    /// Request frames received.
    pub frames: i64,
    /// Audit challenges the client answered.
    pub challenges_answered: i64,
    /// Requests received and not yet answered or ended.
    pub active: i64,
    /// Most requests active at once.
    pub max_active: i64,
    /// Endpoint sessions that ended.
    pub sessions_ended: i64,
    /// Client calls through this fixture that have started and not yet settled.
    pub unsettled_calls: i64,
    /// Client calls through this fixture that settled.
    pub settled_calls: i64,
}

/// The live Swift fixture. Stops its listeners when the last reference goes.
#[derive(Debug)]
pub(crate) struct Listener(NonNull<c_void>);

// SAFETY: the Swift fixture keeps its counters behind an unfair lock and its listeners on
// dispatch queues; it may be used and released from any thread.
unsafe impl Send for Listener {}
// SAFETY: as above; every entry point is safe to call concurrently.
unsafe impl Sync for Listener {}

impl Listener {
    pub(crate) fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: the pointer is the retained fixture from `conn_vault_xpc_fixture_start`,
        // released only here.
        unsafe { conn_vault_xpc_fixture_stop(self.0.as_ptr()) }
    }
}

/// A running stand-in for Vault's service.
#[derive(Debug, Clone)]
pub struct Fixture {
    listener: Arc<Listener>,
}

impl Fixture {
    /// Starts the listeners. Returns `None` if XPC refused to create them.
    #[must_use]
    pub fn start(mode: Mode) -> Option<Self> {
        let (mode, delay) = mode.code();
        // SAFETY: plain values in, a retained pointer (or null) out.
        let raw = unsafe { conn_vault_xpc_fixture_start(mode, delay) };
        NonNull::new(raw).map(|raw| Self {
            listener: Arc::new(Listener(raw)),
        })
    }

    /// A client that discovers this fixture and pins this executable on both sessions.
    #[must_use]
    pub fn client(&self) -> ConnectedApps {
        self.client_pinning(Pinned::Neither)
    }

    /// A client whose `pinned` session pins Vault's real identity, which the fixture lacks.
    #[must_use]
    pub fn client_pinning(&self, pinned: Pinned) -> ConnectedApps {
        let pin = |side| {
            if pinned == side {
                PeerPin::Vault
            } else {
                PeerPin::Current
            }
        };
        ConnectedApps {
            target: Target::Fixture {
                fixture: Arc::clone(&self.listener),
                discovery: pin(Pinned::Discovery),
                endpoint: pin(Pinned::Endpoint),
            },
        }
    }

    /// The counters right now.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let mut values = [0i64; 8];
        // SAFETY: the fixture is live (held by `self`), and `values` has room for `len` counters.
        unsafe {
            conn_vault_xpc_fixture_stats(self.listener.as_ptr(), values.as_mut_ptr(), values.len());
        }
        let [
            discoveries,
            frames,
            challenges_answered,
            active,
            max_active,
            sessions_ended,
            unsettled_calls,
            settled_calls,
        ] = values;
        Stats {
            discoveries,
            frames,
            challenges_answered,
            active,
            max_active,
            sessions_ended,
            unsettled_calls,
            settled_calls,
        }
    }
}
