//! Bridge sessions and the control messages between Commander (the shell) and the service.
//!
//! A bridge session is one web panel's loopback HTTP bridge: a `127.0.0.1` port, a bearer token
//! and the panel's configuration. It belongs to the service, not to the shell that created it,
//! so it outlives a Commander restart: the next shell attaches to it by id and finds the same
//! port and token.

use crate::relay::{
    ApiResponse, ForwardKind, ForwardOutcome, ForwardedRequestId, OrbitTasksStatus, SseEvent,
};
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
    /// Whether the panel's thread has a Conn server connection now (`connection` events).
    #[serde(default)]
    pub upstream_connected: bool,
    /// The Orbit Tasks feed's state now (`orbit.tasks.status` events).
    #[serde(default)]
    pub orbit_tasks_status: OrbitTasksStatus,
    /// Whether `/api/send` responses are reported to the shell (`ApiResponseObserved`).
    #[serde(default)]
    pub observe_api_responses: bool,
    /// Whether the shell gave this panel a saved-requests store (only for a trusted
    /// registration; a manifest never sets it).
    #[serde(default)]
    pub requests_store_trusted: bool,
    /// The directory of the saved-requests stores: `api-requests.json` for the bundled API
    /// Client, `panel-requests/<registration>.json` for any other registration.
    #[serde(default)]
    pub requests_store_root: Option<PathBuf>,
    /// The page origin allowed to call `/api/requests`; `None` means the bridge's own origin.
    #[serde(default)]
    pub requests_origin: Option<String>,
    /// The project whose saved requests the panel reaches now.
    #[serde(default)]
    pub requests_scope: Option<RequestsScopeConfig>,
}

/// The project whose saved requests a panel reaches: its raw project id, as the page sees it,
/// and the environment the store keys it under.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestsScopeConfig {
    /// The environment the project belongs to.
    pub environment: String,
    /// The raw project id the page reads and writes under.
    pub project: String,
    /// Whether this is the primary environment, which may claim requests saved before stores
    /// were keyed by environment.
    #[serde(default)]
    pub primary: bool,
}

/// What kind of failure an `Error` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// No such session.
    UnknownSession,
    /// The session must be attached first.
    NotAttached,
    /// The configuration was refused.
    InvalidConfig,
    /// The bridge could not start.
    BridgeFailed,
    /// The session already holds the scope's project id under another environment: open a new
    /// session (a new bearer) for the new environment.
    RequestsScopeAmbiguous,
    /// A code this build does not know.
    #[serde(other)]
    Other,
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
    /// `SessionAttached` or `Error`. Only this stops its disconnect grace. A `config` replaces
    /// the session's configuration first, exactly as `UpdateSession` does; then the session's
    /// event streams get a recovery snapshot and its grace queue is dispatched.
    AttachSession {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
        /// The configuration the attaching shell holds, if it changed.
        #[serde(default)]
        config: Option<SessionConfig>,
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
    /// Sets the project whose saved requests the session reaches; answered with
    /// `SessionAttached` or `Error` (`RequestsScopeAmbiguous` when the session holds the same
    /// project id under another environment).
    UpdateRequestsScope {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
        /// The scope; `None` for no project.
        scope: Option<RequestsScopeConfig>,
    },
    /// The panel's tab is closing: pages opened on the same store wait (bounded) for its last
    /// save. Answered with `RequestsCloseBegun` once the wait is registered.
    BeginRequestsClose {
        /// Echoed in the answer.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
    },
    /// An event for one session's `/conn/events` streams.
    PushSseEvent {
        /// The session.
        session_id: BridgeSessionId,
        /// The event.
        event: SseEvent,
    },
    /// An event for the streams of every attached session relaying to `upstream_key`.
    BroadcastSseEvent {
        /// The upstream.
        upstream_key: String,
        /// The event.
        event: SseEvent,
    },
    /// The answer to a `ForwardRequest`.
    ForwardReply {
        /// The forwarded request.
        forward_id: ForwardedRequestId,
        /// Its outcome.
        outcome: ForwardOutcome,
    },
}

/// The service to Commander.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
        /// What kind of failure.
        #[serde(default)]
        code: Option<ErrorCode>,
        /// What failed.
        message: String,
    },
    /// The close wait of `BeginRequestsClose` is registered (when `used`); flush the page now.
    RequestsCloseBegun {
        /// The request.
        request_id: RequestId,
        /// The session.
        session_id: BridgeSessionId,
        /// Whether the page used its saved requests: only then does a wait exist.
        used: bool,
    },
    /// A page's Conn call or host action for the shell to perform; answer with
    /// `ForwardReply`. Never sent twice.
    ForwardRequest {
        /// Echo it in the reply.
        forward_id: ForwardedRequestId,
        /// The session.
        session_id: BridgeSessionId,
        /// The session's upstream key when the page asked.
        #[serde(default)]
        upstream_key: Option<String>,
        /// The session's context key when the page asked.
        #[serde(default)]
        context_key: Option<String>,
        /// What to do.
        request: ForwardKind,
    },
    /// An `/api/send` response of a session that observes them. The response body travels as
    /// the message's raw body ([`ServiceToShell::take_body`]).
    ApiResponseObserved {
        /// The session.
        session_id: BridgeSessionId,
        /// The request's method.
        method: String,
        /// The request's URL.
        url: String,
        /// The response.
        response: ApiResponse,
    },
}

impl ServiceToShell {
    /// Moves the bytes that travel beside the metadata out of the message (the response body of
    /// `ApiResponseObserved`; nothing for any other message).
    pub fn take_body(&mut self) -> Vec<u8> {
        match self {
            Self::ApiResponseObserved { response, .. } => {
                std::mem::take(&mut response.body).into_bytes()
            }
            _ => Vec::new(),
        }
    }

    /// Puts the raw body a message arrived with back in place: the inverse of
    /// [`ServiceToShell::take_body`]. Invalid UTF-8 is replaced, as the sender's text was.
    pub fn put_body(&mut self, body: Vec<u8>) {
        if let Self::ApiResponseObserved { response, .. } = self {
            response.body = String::from_utf8(body)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        }
    }
}
