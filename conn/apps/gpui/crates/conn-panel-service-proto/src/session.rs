//! Bridge sessions and the control messages between Commander (the shell) and the service.
//!
//! A bridge session is one web panel's loopback HTTP bridge: a `127.0.0.1` port, a bearer token
//! and the panel's configuration. It belongs to the service, not to the shell that created it,
//! so it outlives a Commander restart: the next shell attaches to it by id and finds the same
//! port and token.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// A bridge session, unique for the life of one service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BridgeSessionId(pub u64);

/// A shell's request, echoed in the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// What a session's page may reach beyond its static files and `/health`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    /// The bridge switch (`api.send`): `/api/send`, the allowed Conn calls and streams under
    /// `/conn/*`, host actions and `/mcp`.
    #[serde(default)]
    pub api_send: bool,
}

/// One panel's bridge, as the shell configures it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfig {
    /// The panel's add-on id: its static files are served under `/panels/<panel_id>/`.
    pub panel_id: String,
    /// The registration the panel was mounted from, when it has one.
    #[serde(default)]
    pub registration_id: Option<String>,
    /// Whether the page runs at a remote (non-loopback) origin. A remote panel gets no static
    /// root: its origin must not read the add-on directory through the bridge.
    pub is_remote: bool,
    /// The registered origin the page is mounted at; `None` means the bridge's own loopback
    /// origin. It is the only `Origin` the bridge serves.
    #[serde(default)]
    pub mounted_origin: Option<String>,
    /// The add-on directory static files come from.
    #[serde(default)]
    pub static_root: Option<PathBuf>,
    /// The entry file, relative to `static_root` (such as `dist/index.html`).
    #[serde(default)]
    pub entry_rel_path: Option<String>,
    /// What the page may reach.
    #[serde(default)]
    pub capabilities: SessionCapabilities,
    /// The shell's key for the context the panel acts in (thread, project), opaque here.
    #[serde(default)]
    pub context_key: Option<String>,
    /// The shell's key for the upstream the panel relays to, opaque here.
    #[serde(default)]
    pub upstream_key: Option<String>,
}

/// A session as the service holds it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// The session.
    pub session_id: BridgeSessionId,
    /// The bridge's port on `127.0.0.1`.
    pub port: u16,
    /// The 256-bit bearer token, 64 lowercase hex digits.
    pub bearer_token: String,
    /// The configuration it serves.
    pub config: SessionConfig,
}

impl fmt::Debug for SessionSnapshot {
    // The bearer token never reaches a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSnapshot")
            .field("session_id", &self.session_id)
            .field("port", &self.port)
            .field("bearer_token", &"<redacted>")
            .field("config", &self.config)
            .finish()
    }
}

impl SessionSnapshot {
    /// The bridge's own origin, `http://127.0.0.1:<port>`.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

/// Why a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// The shell closed it.
    Requested,
    /// No shell attached it within the disconnect grace.
    Expired,
    /// The service is exiting.
    ServiceExiting,
}

/// Commander to the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellToService {
    /// Starts a bridge for a panel; answered with `SessionCreated` or `Error`.
    CreateSession {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The bridge's configuration.
        config: SessionConfig,
    },
    /// Takes over a session another shell created or detached from; answered with
    /// `SessionAttached` or `Error`. Only this stops its disconnect grace.
    AttachSession {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
    },
    /// Replaces a session's configuration, keeping its port and token; answered with
    /// `SessionAttached` or `Error`.
    UpdateSession {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
        /// The new configuration.
        config: SessionConfig,
    },
    /// Ends a session; answered with `SessionClosed` or `Error`.
    CloseSession {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
    },
    /// Ends every session and the service; answered with `ServiceExiting`.
    ShutdownService,
}

/// The service to Commander.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServiceToShell {
    /// A new session.
    SessionCreated {
        /// The request.
        request_id: RequestId,
        /// The session.
        session: SessionSnapshot,
    },
    /// A session this shell now holds.
    SessionAttached {
        /// The request.
        request_id: RequestId,
        /// The session.
        session: SessionSnapshot,
    },
    /// A session ended.
    SessionClosed {
        /// The request that closed it; `None` when the service closed it.
        #[serde(default)]
        request_id: Option<RequestId>,
        /// The session.
        session_id: BridgeSessionId,
        /// Why.
        reason: CloseReason,
    },
    /// The service is exiting; nothing follows.
    ServiceExiting,
    /// A request failed.
    Error {
        /// The request; `None` for a failure of none in particular.
        #[serde(default)]
        request_id: Option<RequestId>,
        /// What failed.
        message: String,
    },
}
