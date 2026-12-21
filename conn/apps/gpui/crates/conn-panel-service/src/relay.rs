//! What the bridges share with each other and with the daemon core: the `/api/send` client and
//! Hub identity, the saved-requests stores, and the channel that carries forwarded requests and
//! observed responses to the core.

use crate::requests::Stores;
use conn_orbit::panels::bridge_guard::HubIdentity;
use conn_panel_service_proto::{ApiResponse, BridgeSessionId, ForwardKind, ForwardOutcome};
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// How long a forwarded request waits for a shell to attach its session (`--rpc-grace-ms`).
pub const DEFAULT_RPC_GRACE: Duration = Duration::from_millis(1500);
/// How many forwarded requests one detached session queues (`--rpc-grace-capacity`).
pub const DEFAULT_RPC_GRACE_CAPACITY: usize = 32;
/// How long a connected shell may take to answer a forwarded request (`--rpc-reply-timeout-ms`).
pub const DEFAULT_RPC_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// How many forwarded requests the active shell holds unanswered (`--max-in-flight`).
pub const DEFAULT_MAX_IN_FLIGHT: usize = 64;
/// Relay events waiting for the core.
const RELAY_QUEUE: usize = 1024;

/// The forwarding limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayLimits {
    /// `--rpc-grace-ms`.
    pub grace: Duration,
    /// `--rpc-grace-capacity`.
    pub grace_capacity: usize,
    /// `--rpc-reply-timeout-ms`.
    pub reply_timeout: Duration,
    /// `--max-in-flight`.
    pub max_in_flight: usize,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            grace: DEFAULT_RPC_GRACE,
            grace_capacity: DEFAULT_RPC_GRACE_CAPACITY,
            reply_timeout: DEFAULT_RPC_REPLY_TIMEOUT,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
        }
    }
}

/// Who asked for an `/api/send`, as it was when the request started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Capture {
    pub(crate) upstream_key: Option<String>,
    pub(crate) context_key: Option<String>,
    pub(crate) registration_id: Option<String>,
    /// The request's `Origin` header.
    pub(crate) request_origin: Option<String>,
}

/// A forwarded request that failed in the service, never reaching (or never hearing back from)
/// a shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForwardFailure {
    /// `403`: the session lost the bridge switch, or the page's origin, while it waited.
    Forbidden,
    /// `409`: the session's upstream or context changed while it waited.
    ContextChanged,
    /// `503`: the session's grace queue is full.
    GraceQueueFull,
    /// `503`: no shell attached the session in time.
    GraceTimeout,
    /// `503`: the session closed.
    SessionClosed,
    /// `503`: the shell holds too many requests.
    TooManyInFlight,
    /// `503`: the shell went away with the request; it is never sent again.
    ShellDetachedInFlight,
    /// `504`: the connected shell did not answer in time.
    ShellReplyTimeout,
}

impl ForwardFailure {
    /// The HTTP status, the envelope's `kind` and its `error`.
    pub(crate) fn describe(self) -> (u16, &'static str, &'static str) {
        match self {
            Self::Forbidden => (403, "forbidden", "Missing capability: api.send"),
            Self::ContextChanged => (
                409,
                "context_changed",
                "The panel's context changed before the request ran",
            ),
            Self::GraceQueueFull => (503, "grace_queue_full", "Too many requests are waiting"),
            Self::GraceTimeout => (
                503,
                "grace_timeout",
                "Conn was not available to run the request",
            ),
            Self::SessionClosed => (503, "session_closed", "The panel closed"),
            Self::TooManyInFlight => (503, "too_many_in_flight", "Too many requests are running"),
            Self::ShellDetachedInFlight => (
                503,
                "shell_detached_in_flight",
                "Conn restarted while the request ran; it was not repeated",
            ),
            Self::ShellReplyTimeout => (504, "shell_reply_timeout", "Conn did not answer in time"),
        }
    }
}

/// How a forwarded request ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ForwardResult {
    /// The shell answered.
    Outcome(ForwardOutcome),
    /// The service ended it.
    Failed(ForwardFailure),
}

/// What a bridge tells the core.
#[derive(Debug)]
pub(crate) enum RelayEvent {
    /// A validated `/conn/*` request for the shell.
    Forward {
        session_id: BridgeSessionId,
        upstream_key: Option<String>,
        context_key: Option<String>,
        /// The request's `Origin`, re-checked if it waits for a shell.
        origin: Option<String>,
        request: ForwardKind,
        reply: oneshot::Sender<ForwardResult>,
    },
    /// An `/api/send` response, for the shell if the session still observes them.
    ApiObserved {
        session_id: BridgeSessionId,
        capture: Capture,
        method: String,
        url: String,
        response: ApiResponse,
    },
}

/// What every bridge of one service shares.
pub(crate) struct RelayShared {
    pub(crate) events: mpsc::Sender<RelayEvent>,
    pub(crate) hub: Arc<HubIdentity>,
    client: OnceLock<Result<conn_api_client::ApiClient, String>>,
    pub(crate) stores: Stores,
}

impl fmt::Debug for RelayShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayShared")
            .field("hub", &self.hub)
            .finish_non_exhaustive()
    }
}

impl RelayShared {
    /// The shared state and the receiving end of its relay events.
    pub(crate) fn new(hub: Arc<HubIdentity>) -> (Arc<Self>, mpsc::Receiver<RelayEvent>) {
        let (events, receiver) = mpsc::channel(RELAY_QUEUE);
        (
            Arc::new(Self {
                events,
                hub,
                client: OnceLock::new(),
                stores: Stores::default(),
            }),
            receiver,
        )
    }

    /// The `/api/send` client: never follows a redirect, and refuses any host name other than
    /// the Hub's that resolves to a Hub address.
    pub(crate) fn api_client(&self) -> Result<&conn_api_client::ApiClient, &str> {
        self.client
            .get_or_init(|| {
                conn_api_client::ApiClient::without_redirects_guarded(self.hub.address_guard())
                    .map_err(|err| err.to_string())
            })
            .as_ref()
            .map_err(String::as_str)
    }
}
