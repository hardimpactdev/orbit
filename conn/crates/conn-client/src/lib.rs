#![forbid(unsafe_code)]

//! Effect RPC WebSocket and HTTP client for `conn-server`.
//!
//! Uses `conn-ws` for frame codecs and `conn-contract` for typed RPC payloads/responses.
//! Runs on its own Tokio runtime (GPUI's main thread has no Tokio) and bridges events to
//! `conn-app` via bounded channels.
//!
//! API contract (`conn-app` builds against these names; keep them stable):
//! - [`ServerConfig`]: where and how to connect.
//! - [`Connection::start`]: spawns the connection on a Tokio runtime handle and returns a
//!   cloneable [`Connection`] plus a receiver of [`ClientEvent`]s.
//! - [`Connection::subscribe_shell`], [`Connection::subscribe_thread`]: streams whose items
//!   arrive as [`ClientEvent::Shell`] / [`ClientEvent::Thread`].
//! - [`Connection::call`] / [`Connection::call_json`]: unary RPCs.

mod auth;
pub mod commands;
pub mod device_hub;
mod driver;
pub mod environments;
pub mod history;
pub mod perf;
pub mod preview;
pub mod quic;
pub mod screen;
pub mod uploads;
pub mod voice_calls;
mod wire;
mod wire_v3;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

pub use crate::driver::AUTH_REJECTED_MESSAGE;
pub use crate::history::{build_thread_history_url, is_invalid_history_cursor};
pub use conn_proto::TransportKind;

use conn_contract::{
    AttachmentCreateUploadUrlInput, AttachmentCreateUploadUrlInputFile,
    AttachmentCreateUploadUrlInputImage, AttachmentCreateUploadUrlInputImageMimeType,
    ChatAttachment, ChatFileAttachment, ChatImageAttachment, lit,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};

use crate::driver::Command;

/// Capacity of the bounded [`ClientEvent`] channel returned by [`Connection::start`].
const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Capacity of the bounded per-stream item channel returned by [`Connection::stream_json`].
const STREAM_CHANNEL_CAPACITY: usize = 256;

const TAG_DISPATCH_COMMAND: &str = "orchestration.dispatchCommand";

/// Errors returned by the `conn-server` transport layer.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid server url: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("connection failed: {0}")]
    Connection(String),
    #[error("wire codec error: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("auth failed: {0}")]
    Auth(String),
    /// The server ended the request with a failure exit (typed error or defect), as JSON.
    #[error("rpc failed: {0}")]
    Rpc(serde_json::Value),
    #[error("connection closed")]
    Closed,
}

/// How long [`Connection::fetch_attachment_bytes_within`] waits for each step.
#[derive(Clone, Copy, Debug)]
pub struct FetchDeadlines {
    /// The `assets.createUrl` call.
    pub rpc: std::time::Duration,
    /// The signed `GET`, from connecting until the whole body arrived.
    pub download: std::time::Duration,
}

/// Returns `true` for a full SHA-1 (40) or SHA-256 (64) hex commit hash.
#[must_use]
pub fn is_full_commit_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A request refused before it leaves the client, shaped like a Conn Server failure exit so
/// callers decode one form.
fn pull_request_refusal(operation: &str, detail: &str) -> ClientError {
    ClientError::Rpc(serde_json::json!([{
        "_tag": "Fail",
        "error": {
            "_tag": "PullRequestOperationError",
            "operation": operation,
            "detail": detail,
        },
    }]))
}

/// A thread write names the provider account the caller saw and the thread it acts on.
fn check_thread_write(
    operation: &str,
    expected_account_id: Option<&str>,
    thread_id: &str,
) -> Result<(), ClientError> {
    if expected_account_id.is_none_or(|id| id.trim().is_empty()) {
        return Err(pull_request_refusal(
            operation,
            "A review thread change needs the provider account the pull request was read with.",
        ));
    }
    if thread_id.trim().is_empty() {
        return Err(pull_request_refusal(
            operation,
            "A review thread change needs the thread.",
        ));
    }
    Ok(())
}

/// `fut`, or a [`ClientError::Connection`] timeout once `deadline` passes. Needs a Tokio
/// runtime.
async fn within<T>(
    deadline: std::time::Duration,
    label: &str,
    fut: impl std::future::Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    tokio::time::timeout(deadline, fut).await.map_err(|_| {
        ClientError::Connection(format!("{label} timed out after {}s", deadline.as_secs()))
    })?
}

/// How long `attachments.createUploadUrl` may take before the upload fails.
const UPLOAD_URL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// How long an upload `POST` of `len` bytes may take, from connecting to the answer: a minute,
/// and the time the bytes need at 128 KiB/s, so a slow link still gets a large file through.
fn upload_post_deadline(len: usize) -> std::time::Duration {
    std::time::Duration::from_secs(60 + len as u64 / (128 * 1024))
}

/// `GET`s `url` and reads the whole body, within `deadline` when given. Needs a Tokio runtime.
async fn download_bytes(
    http: reqwest::Client,
    url: url::Url,
    limit: Option<usize>,
    deadline: Option<std::time::Duration>,
) -> Result<Vec<u8>, ClientError> {
    let failed = |err: reqwest::Error| {
        if err.is_timeout() {
            ClientError::Connection("attachment download timed out".to_owned())
        } else {
            ClientError::Connection(err.without_url().to_string())
        }
    };
    let mut req = http.get(url);
    if let Some(deadline) = deadline {
        req = req.timeout(deadline);
    }
    let mut resp = req.send().await.map_err(failed)?;
    if !resp.status().is_success() {
        return Err(ClientError::Connection(format!(
            "attachment download failed ({})",
            resp.status()
        )));
    }
    if let Some(limit) = limit {
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(failed)? {
            if chunk.len() > limit - bytes.len() {
                return Err(ClientError::Connection(
                    "attachment exceeds expected size".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(bytes);
    }
    resp.bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(failed)
}

/// How to reach and authenticate with a `conn-server`.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// `http://127.0.0.1:3773`
    pub http_base_url: url::Url,
    pub credential: Credential,
}

/// What the client presents to the server.
#[derive(Clone)]
pub enum Credential {
    /// A single-use pairing code (the `#token=` part of the server's `pairingUrl`). Exchanged
    /// once at `POST /oauth/token` for a bearer token.
    PairingCode(String),
    /// A bearer access token from an earlier exchange.
    Bearer(String),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PairingCode(_) => f.write_str("PairingCode(<redacted>)"),
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
        }
    }
}

/// Connection lifecycle as the UI shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    /// Lost; retrying after a backoff.
    Reconnecting {
        attempt: u32,
    },
    Failed(String),
}

/// Everything the connection reports to the UI.
#[derive(Clone, Debug)]
pub enum ClientEvent {
    Status(ConnectionStatus),
    /// The bearer token after a pairing-code exchange, so the app can persist it.
    BearerIssued(String),
    Shell(conn_contract::OrchestrationV2ShellStreamItem),
    /// One `subscribeServerConfig` event: the config snapshot, then provider, settings and
    /// keybinding changes. Auto-resubscribed on WebSocket reconnect, which sends a new snapshot.
    ServerConfig(Box<conn_contract::ServerConfigStreamEvent>),
    Thread {
        thread_id: String,
        item: conn_contract::OrchestrationV2ThreadStreamItem,
        /// Subscription generation for a store-owned stream (`subscribe_thread_from`), or `None`
        /// for a plain `subscribe_thread` stream.
        generation: Option<u64>,
    },
    /// A store-owned thread stream sent an item this client cannot decode: the store must
    /// keep its cursor where it is, so the next catch-up sends the change again.
    ThreadStale {
        thread_id: String,
        generation: Option<u64>,
    },
    /// Server→desktop agent panel request (`panels.requests`: `panel_open`, `database_query`,
    /// `mcp_connect`, `mcp_call`). Auto-resubscribed on WebSocket reconnect.
    PanelRequest(conn_contract::source::PanelRequestFrame),
    /// Live project annotation queue snapshot (`annotations.subscribe`). Auto-resubscribed on
    /// WebSocket reconnect.
    Annotations {
        project_id: String,
        annotations: Vec<conn_contract::AnnotationRecord>,
    },
    /// A stream ended or failed; the UI may resubscribe.
    StreamEnded {
        tag: String,
        key: String,
        error: Option<String>,
        /// Subscription generation for a store-owned thread stream, or `None` for other streams.
        generation: Option<u64>,
    },
}

/// Opaque identifier for a generic RPC stream created by [`Connection::stream_json`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamId(u64);

/// A stream bound to one session ([`Connection::session_stream`]). Dropping it ends it: a
/// start that still waits in the driver's queue is not sent, and its payload is gone.
struct SessionStream {
    connection: Connection,
    /// `None`: there was no session to start it on, or the stream has ended.
    session: Option<u64>,
    stream_id: StreamId,
    /// Until the driver sends it.
    payload: driver::SharedPayload,
    items: mpsc::Receiver<Value>,
    /// How the server ended the stream; nothing when the session was lost first.
    exit: Option<oneshot::Receiver<Result<(), ClientError>>>,
}

impl SessionStream {
    /// The next item, then how the stream ended, in place of an item. The loss of the session
    /// ends it at once, whatever the driver does meanwhile.
    async fn next(&mut self) -> Result<Value, Result<(), ClientError>> {
        let lost = || Err(ClientError::Connection("connection closed".to_owned()));
        let Some(session) = self.session else {
            return Err(lost());
        };
        // What the server sent before the session ended comes first.
        tokio::select! {
            biased;
            item = self.items.recv() => if let Some(item) = item {
                return Ok(item);
            },
            () = self.connection.session_over(session) => {
                self.session = None;
                return Err(lost());
            }
        }
        self.session = None;
        Err(match self.exit.take() {
            Some(exit) => exit.await.unwrap_or_else(|_| lost()),
            None => lost(),
        })
    }

    /// The server said that it ends the stream: there is nothing to cancel.
    fn ended(mut self) {
        self.session = None;
    }

    /// A unary call about the stream, on its own session. `null` at once when that is over or
    /// the stream has ended.
    async fn call(&self, tag: &str, payload: Value) -> Result<Value, ClientError> {
        let over = Ok(Value::Null);
        let Some(session) = self.session else {
            return over;
        };
        if self.connection.current_session() != Some(session) {
            return over;
        }
        let (reply, answer) = oneshot::channel();
        let command = Command::CallOnStream {
            stream_id: self.stream_id,
            tag: tag.to_owned(),
            payload,
            reply,
        };
        if self.connection.cmd_tx.send(command).is_err() {
            return over;
        }
        tokio::select! {
            biased;
            answer = answer => answer.unwrap_or(over),
            () = self.connection.session_over(session) => over,
        }
    }
}

impl Drop for SessionStream {
    fn drop(&mut self) {
        let unsent = driver::take_payload(&self.payload).is_some();
        if self.session.is_some() && !unsent {
            self.connection.cancel_stream(self.stream_id);
        }
    }
}

/// Transport protocol preference for [`StartOptions::protocol`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProtocolPreference {
    /// Automatic negotiation: respects `CONN_PROTO_V3` / `CONN_QUIC` overrides, uses
    /// `/.well-known/conn/environment` capability discovery when checked, and falls back
    /// automatically (`QUIC -> Binary WS v3 -> JSON WS v2`).
    #[default]
    Auto,
    /// Force legacy JSON WebSocket v2 (`orchestrationProtocol=2`).
    JsonWsV2,
    /// Prefer binary `conn-proto` WebSocket v3 (`orchestrationProtocol=3`), automatically
    /// falling back to JSON WS v2 if the server responds `426 Upgrade Required`.
    BinaryWsV3,
    /// Prefer cert-pinned QUIC (`quinn`) if advertised in environment discovery, falling back
    /// to binary WS v3 and then JSON WS v2.
    QuicThenBinaryWsV3,
}

/// Optional behaviour for [`Connection::start_with_options`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartOptions {
    /// When the server refuses the WebSocket handshake with 401 or 403, report
    /// [`ConnectionStatus::Failed`] and stop instead of retrying the same bearer.
    pub stop_on_auth_rejection: bool,
    /// Before every handshake, read the server's descriptor and send the bearer only when it
    /// names this environment. Another environment stops the connection with
    /// [`ConnectionStatus::Failed`]; see [`Connection::identity_mismatch`]. Can be set later
    /// with [`Connection::set_expected_environment`].
    pub expected_environment: Option<String>,
    /// Wire protocol / transport preference (defaults to [`ProtocolPreference::Auto`]).
    pub protocol: ProtocolPreference,
}

/// Encodes [`TransportKind`] into a compact `u8` for lock-free [`AtomicU8`] storage.
pub(crate) const fn transport_to_u8(kind: TransportKind) -> u8 {
    match kind {
        TransportKind::WebSocketJsonV2 => 0,
        TransportKind::WebSocketBinaryV3 => 1,
        TransportKind::QuicV3 => 2,
    }
}

/// Decodes [`TransportKind`] from [`AtomicU8`].
pub(crate) const fn transport_from_u8(raw: u8) -> TransportKind {
    match raw {
        1 => TransportKind::WebSocketBinaryV3,
        2 => TransportKind::QuicV3,
        _ => TransportKind::WebSocketJsonV2,
    }
}

/// Handle to a running connection. Cheap to clone; every method is non-blocking.
#[derive(Clone)]
pub struct Connection {
    cmd_tx: mpsc::UnboundedSender<Command>,
    next_stream_id: Arc<AtomicU64>,
    http_base_url: url::Url,
    bearer: Arc<RwLock<Option<String>>>,
    http: reqwest::Client,
    no_redirect_http: Arc<std::sync::OnceLock<Result<reqwest::Client, String>>>,
    rt: tokio::runtime::Handle,
    auth_rejected: Arc<AtomicBool>,
    trust_rejected: Arc<AtomicBool>,
    identity_mismatch: Arc<std::sync::Mutex<Option<String>>>,
    expected_environment: Arc<std::sync::Mutex<Option<String>>>,
    active_transport: Arc<AtomicU8>,
    /// The session that is up ([`driver::Guards::session`]).
    session: watch::Receiver<u64>,
    panels: Arc<std::sync::Mutex<PanelSubscriptionState>>,
}

/// What this connection's `panels.requests` subscription says, kept so a change of
/// [`Connection::set_hosts_agent_tabs`] or [`Connection::set_hosts_panel_groups`] can subscribe
/// again with the same input.
#[derive(Debug)]
struct PanelSubscriptionState {
    hosts_agent_tabs: bool,
    hosts_panel_groups: bool,
    current: Option<conn_contract::source::PanelSubscriptionFrame>,
}

impl Default for PanelSubscriptionState {
    fn default() -> Self {
        Self {
            hosts_agent_tabs: true,
            hosts_panel_groups: false,
            current: None,
        }
    }
}

impl PanelSubscriptionState {
    /// Puts what this client hosts into the current subscription, if there is one. Returns it
    /// when that changed it. A subscription for Files alone hosts nothing.
    fn renewed(&mut self) -> Option<conn_contract::source::PanelSubscriptionFrame> {
        let current = self.current.as_mut()?;
        let before = current.clone();
        let hosts = !current.subscription.files_only;
        current.subscription.hosts_agent_tabs = hosts && self.hosts_agent_tabs;
        current.hosts_panel_groups = hosts && self.hosts_panel_groups;
        (*current != before).then(|| current.clone())
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("http_base_url", &self.http_base_url.as_str())
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// The environment this connection only sends its bearer to, if one was set.
    #[must_use]
    pub fn expected_environment(&self) -> Option<String> {
        self.expected_environment
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// The server's HTTP base URL.
    #[must_use]
    pub fn http_base_url(&self) -> &url::Url {
        &self.http_base_url
    }

    /// Whether `other` is a handle to this same connection, not just one to the same URL.
    #[must_use]
    pub fn is_same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.bearer, &other.bearer)
    }

    /// Spawns the connection task on `rt` and returns a cloneable [`Connection`] handle plus a
    /// bounded receiver of [`ClientEvent`]s.
    #[must_use]
    pub fn start(
        config: ServerConfig,
        rt: &tokio::runtime::Handle,
    ) -> (Self, mpsc::Receiver<ClientEvent>) {
        Self::start_with_options(config, rt, StartOptions::default())
    }

    /// [`Connection::start`] with [`StartOptions`].
    #[must_use]
    pub fn start_with_options(
        config: ServerConfig,
        rt: &tokio::runtime::Handle,
        options: StartOptions,
    ) -> (Self, mpsc::Receiver<ClientEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let http_base_url = config.http_base_url.clone();
        let initial_bearer = match &config.credential {
            Credential::Bearer(token) => Some(token.clone()),
            Credential::PairingCode(_) => None,
        };
        let bearer = Arc::new(RwLock::new(initial_bearer));
        let http = reqwest::Client::new();
        let auth_rejected = Arc::new(AtomicBool::new(false));
        let trust_rejected = Arc::new(AtomicBool::new(false));
        let identity_mismatch = Arc::new(std::sync::Mutex::new(None));
        let expected_environment = Arc::new(std::sync::Mutex::new(options.expected_environment));
        let active_transport = Arc::new(AtomicU8::new(transport_to_u8(
            TransportKind::WebSocketJsonV2,
        )));
        let (session_tx, session) = watch::channel(0);
        rt.spawn(driver::run(
            config,
            Arc::clone(&bearer),
            http.clone(),
            cmd_rx,
            events_tx,
            driver::Guards {
                stop_on_auth_rejection: options.stop_on_auth_rejection,
                auth_seen: Arc::clone(&auth_rejected),
                trust_rejected: Arc::clone(&trust_rejected),
                expected_environment: Arc::clone(&expected_environment),
                mismatch: Arc::clone(&identity_mismatch),
                protocol: options.protocol,
                active_transport: Arc::clone(&active_transport),
                session: session_tx,
            },
        ));
        let conn = Self {
            cmd_tx,
            next_stream_id: Arc::new(AtomicU64::new(1)),
            http_base_url,
            bearer,
            http,
            no_redirect_http: Default::default(),
            rt: rt.clone(),
            auth_rejected,
            trust_rejected,
            identity_mismatch,
            expected_environment,
            active_transport,
            session,
            panels: Arc::default(),
        };
        (conn, events_rx)
    }

    /// The transport currently active for this connection (`ws-v2-json`, `ws-v3-binary`, or
    /// `quic-v3`).
    #[must_use]
    pub fn active_transport(&self) -> TransportKind {
        transport_from_u8(self.active_transport.load(Ordering::Acquire))
    }

    /// True once the server refused the WebSocket handshake with 401 or 403.
    #[must_use]
    pub fn auth_rejected(&self) -> bool {
        self.auth_rejected.load(Ordering::Acquire)
    }

    /// True once a QUIC handshake failed certificate-pin verification (never silently downgraded
    /// to unpinned WebSocket).
    #[must_use]
    pub fn trust_rejected(&self) -> bool {
        self.trust_rejected.load(Ordering::Acquire)
    }

    /// From the next handshake on, send the bearer only to a server whose descriptor names
    /// `environment` (`None`: no check, the default).
    pub fn set_expected_environment(&self, environment: Option<String>) {
        if let Ok(mut slot) = self.expected_environment.lock() {
            *slot = environment;
        }
    }

    /// The environment that answered instead of [`StartOptions::expected_environment`], if one
    /// did. The bearer was not sent to it.
    #[must_use]
    pub fn identity_mismatch(&self) -> Option<String> {
        self.identity_mismatch
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// Runs a Tokio-dependent future (such as `reqwest` I/O) directly when the caller is already
    /// inside a Tokio runtime, or dispatches it onto the connection's dedicated Tokio runtime when
    /// awaited from a non-Tokio executor (such as GPUI's main thread).
    pub(crate) async fn run_on_tokio<F, T>(
        &self,
        fut: F,
        task_label: &str,
    ) -> Result<T, ClientError>
    where
        F: std::future::Future<Output = Result<T, ClientError>> + Send + 'static,
        T: Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            fut.await
        } else {
            self.rt.spawn(fut).await.map_err(|err| {
                ClientError::Connection(format!("{task_label} task failed: {err}"))
            })?
        }
    }

    /// Looks up a Laravel definition on the server that owns this thread.
    ///
    /// When `query.expected_head_sha` is set, targets come back only when Conn Server attests
    /// that exact checkout `HEAD` in its answer (`verifiedHeadSha`). An older Conn Server ignores
    /// the field and attests nothing, so its answer gives no targets: the check fails closed.
    pub async fn source_definition(
        &self,
        query: conn_contract::source::DefinitionRequest,
    ) -> Result<Vec<conn_contract::source::DefinitionTarget>, ClientError> {
        self.definition_targets("api/files/definition", query).await
    }

    /// [`Self::source_definition`] for the first target only, or for hover (`mode=hover`).
    /// `expected_head_sha` is enforced the same way.
    pub async fn first_source_definition(
        &self,
        query: conn_contract::source::DefinitionRequest,
        hover: bool,
    ) -> Result<Vec<conn_contract::source::DefinitionTarget>, ClientError> {
        let endpoint = if hover {
            "api/files/definition?mode=hover"
        } else {
            "api/files/definition?mode=first"
        };
        self.definition_targets(endpoint, query).await
    }

    async fn definition_targets(
        &self,
        endpoint: &str,
        query: conn_contract::source::DefinitionRequest,
    ) -> Result<Vec<conn_contract::source::DefinitionTarget>, ClientError> {
        let expected = query.expected_head_sha.clone();
        let answer: conn_contract::source::DefinitionResponse =
            self.post_json(endpoint, query).await?;
        Ok(answer.into_targets(expected.as_deref()))
    }

    pub async fn prepare_php_navigation(
        &self,
        doc: conn_contract::source::PreparePhpNavigation,
    ) -> Result<(), ClientError> {
        self.post_json("api/files/prepare-php", doc).await
    }

    pub async fn pull_request_diff(&self, input: Value) -> Result<Value, ClientError> {
        self.post_json("api/pull-requests/diff", input).await
    }

    /// Fetches one page of the host diff and preserves structured PR errors for the desktop.
    pub async fn pull_request_diff_page(
        &self,
        input: conn_contract::PullRequestDiffInput,
    ) -> Result<conn_contract::PullRequestDiffResult, ClientError> {
        self.post_json_with_error("api/pull-requests/diff", input, |status, message| {
            serde_json::from_str(&message).map_or_else(
                |_| ClientError::Connection(format!("Pull request diff failed ({status})")),
                ClientError::Rpc,
            )
        })
        .await
    }

    /// Reads the full old and new contents of one pull request file at an exact revision
    /// (`pullRequests.diffFileContents`).
    ///
    /// The read is always revision-bound: `base_sha` and `head_sha` must both be full 40- or
    /// 64-character hex commit hashes. Conn Server then answers for that pair or reports that the
    /// pull request changed; it never substitutes the current revision.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with a `PullRequestOperationError` before any request when
    /// the pair is missing, partial or abbreviated, and otherwise any transport, codec or typed
    /// RPC error (`PullRequestsActivityError`) from [`Self::call`].
    pub async fn pull_request_diff_file_contents(
        &self,
        input: conn_contract::PullRequestDiffFileContentsInput,
    ) -> Result<conn_contract::ReviewDiffFileContentsResult, ClientError> {
        const TAG: &str = "pullRequests.diffFileContents";
        let pinned = input.base_sha.as_deref().is_some_and(is_full_commit_sha)
            && input.head_sha.as_deref().is_some_and(is_full_commit_sha);
        if !pinned {
            return Err(pull_request_refusal(
                TAG,
                "A pull request diff needs the full 40- or 64-character baseSha and headSha.",
            ));
        }
        self.call(TAG, &input).await
    }

    /// Reads a pull request's header, including the `baseSha`/`headSha` it compares now
    /// (`pullRequests.detail`, `orchestration:read`).
    ///
    /// Activity and thread writes are not bound to a revision on the wire, so callers compare
    /// this pair with the revision they show before and after each of them.
    ///
    /// # Errors
    ///
    /// Returns any transport, codec or typed RPC error (`PullRequestsActivityError`) from
    /// [`Self::call`].
    pub async fn pull_request_detail(
        &self,
        input: conn_contract::PullRequestRef,
    ) -> Result<conn_contract::PullRequestDetail, ClientError> {
        self.call("pullRequests.detail", &input).await
    }

    /// Reads a pull request's conversation and inline review threads
    /// (`pullRequests.activity`, `orchestration:read`).
    ///
    /// Each [`conn_contract::PullRequestReviewThread`] carries its first page of comments and,
    /// when more exist, a `nextCommentsCursor` for [`Self::pull_request_thread_comments`]. A
    /// thread names no commit: whether its `line` still applies to a pinned diff is for the
    /// caller to decide from `isOutdated` and the diff it holds.
    ///
    /// # Errors
    ///
    /// Returns any transport, codec or typed RPC error (`PullRequestsActivityError`) from
    /// [`Self::call`].
    pub async fn pull_request_activity(
        &self,
        input: conn_contract::PullRequestRef,
    ) -> Result<conn_contract::PullRequestActivity, ClientError> {
        self.call("pullRequests.activity", &input).await
    }

    /// Reads the next page of one review thread's comments (`pullRequests.threadComments`,
    /// `orchestration:read`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with a `PullRequestOperationError` before any request when
    /// the thread ID or cursor is blank, and otherwise any error from [`Self::call`].
    pub async fn pull_request_thread_comments(
        &self,
        input: conn_contract::PullRequestThreadCommentsInput,
    ) -> Result<conn_contract::PullRequestThreadCommentsResult, ClientError> {
        const TAG: &str = "pullRequests.threadComments";
        if input.thread_id.trim().is_empty() || input.cursor.trim().is_empty() {
            return Err(pull_request_refusal(
                TAG,
                "A thread comments page needs the thread and the cursor of the previous page.",
            ));
        }
        self.call(TAG, &input).await
    }

    /// Replies to one review thread (`pullRequests.replyToThread`, `source-control:write`).
    ///
    /// The write is bound to the provider account the caller saw and never answered from a
    /// stale cache: `allowStale` is always sent as `false`, whatever the input holds.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with a `PullRequestOperationError` before any request when
    /// the account, thread or body is blank, and otherwise any error from [`Self::call`].
    pub async fn pull_request_reply_to_thread(
        &self,
        mut input: conn_contract::PullRequestThreadReplyInput,
    ) -> Result<(), ClientError> {
        const TAG: &str = "pullRequests.replyToThread";
        check_thread_write(TAG, input.expected_account_id.as_deref(), &input.thread_id)?;
        if input.body.trim().is_empty() {
            return Err(pull_request_refusal(TAG, "A reply needs a body."));
        }
        input.allow_stale = Some(false);
        self.call(TAG, &input).await
    }

    /// Resolves or reopens one review thread (`pullRequests.setThreadResolution`,
    /// `source-control:write`).
    ///
    /// Like [`Self::pull_request_reply_to_thread`], the write is bound to the expected provider
    /// account and always sends `allowStale: false`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with a `PullRequestOperationError` before any request when
    /// the account or thread is blank, and otherwise any error from [`Self::call`].
    pub async fn pull_request_set_thread_resolution(
        &self,
        mut input: conn_contract::PullRequestThreadResolutionInput,
    ) -> Result<(), ClientError> {
        const TAG: &str = "pullRequests.setThreadResolution";
        check_thread_write(TAG, input.expected_account_id.as_deref(), &input.thread_id)?;
        input.allow_stale = Some(false);
        self.call(TAG, &input).await
    }

    async fn post_json<
        Q: Serialize + Send + Sync + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &self,
        endpoint: &str,
        query: Q,
    ) -> Result<R, ClientError> {
        self.post_json_with_error(endpoint, query, |status, message| {
            ClientError::Connection(format!("Request failed ({status}): {message}"))
        })
        .await
    }

    async fn post_json_with_error<
        Q: Serialize + Send + Sync + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &self,
        endpoint: &str,
        query: Q,
        http_error: impl FnOnce(reqwest::StatusCode, String) -> ClientError + Send + 'static,
    ) -> Result<R, ClientError> {
        let url = self.http_base_url.join(endpoint)?;
        let token = self
            .bearer
            .read()
            .ok()
            .and_then(|t| t.clone())
            .ok_or_else(|| ClientError::Auth("No active connection.".into()))?;
        // The bearer goes to this one URL: a redirect is an error, never a second request.
        let http = self.no_redirect_http()?;
        self.run_on_tokio(
            async move {
                let res = http
                    .post(url)
                    .bearer_auth(token)
                    .json(&query)
                    .send()
                    .await
                    .map_err(|e| ClientError::Connection(e.to_string()))?;
                if !res.status().is_success() {
                    let status = res.status();
                    let message = res.text().await.unwrap_or_default();
                    return Err(http_error(status, message));
                }
                res.json()
                    .await
                    .map_err(|e| ClientError::Connection(e.to_string()))
            },
            "source definition",
        )
        .await
    }

    /// Shared HTTP client for auxiliary requests against the connected server.
    /// The Tokio runtime this connection runs on.
    #[must_use]
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    #[must_use]
    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    /// Allocates a signed upload URL via `attachments.createUploadUrl`, uploads `bytes` via HTTP
    /// POST, and returns the ready [`ChatAttachment`] descriptor for `message.dispatch` or
    /// `orchestration.launchThread`.
    ///
    /// Safe to await from any async executor (including GPUI's main executor).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the RPC fails, URL resolution fails, or the HTTP upload returns
    /// a non-success status.
    pub async fn upload_chat_attachment(
        &self,
        name: String,
        mime_type: String,
        bytes: Vec<u8>,
    ) -> Result<ChatAttachment, ClientError> {
        self.upload_chat_attachment_with_progress(name, mime_type, bytes, Arc::new(|_| {}))
            .await
    }

    /// [`Connection::upload_chat_attachment`], reporting the share of bytes sent (0 to 1).
    ///
    /// The `attachments.createUploadUrl` call and the `POST` each fail with a timeout once their
    /// deadline passes. Neither error shows the signed upload URL.
    ///
    /// # Errors
    ///
    /// As [`Connection::upload_chat_attachment`].
    pub async fn upload_chat_attachment_with_progress(
        &self,
        name: String,
        mime_type: String,
        bytes: Vec<u8>,
        progress: Arc<dyn Fn(f32) + Send + Sync>,
    ) -> Result<ChatAttachment, ClientError> {
        let size_bytes = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
        let image_mime = match mime_type.to_ascii_lowercase().as_str() {
            "image/png" => Some(AttachmentCreateUploadUrlInputImageMimeType::ImagePng),
            "image/jpeg" | "image/jpg" => {
                Some(AttachmentCreateUploadUrlInputImageMimeType::ImageJpeg)
            }
            "image/gif" => Some(AttachmentCreateUploadUrlInputImageMimeType::ImageGif),
            "image/webp" => Some(AttachmentCreateUploadUrlInputImageMimeType::ImageWebp),
            _ => None,
        };
        let payload = match image_mime {
            Some(img_mime) => {
                AttachmentCreateUploadUrlInput::Image(AttachmentCreateUploadUrlInputImage {
                    r#type: Some(lit::Image),
                    name: name.clone(),
                    mime_type: img_mime,
                    size_bytes,
                })
            }
            None => AttachmentCreateUploadUrlInput::File(AttachmentCreateUploadUrlInputFile {
                r#type: lit::File,
                name: name.clone(),
                mime_type: mime_type.clone(),
                size_bytes,
            }),
        };

        let this = self.clone();
        let upload_mime = mime_type.clone();
        let attachment_id = self
            .run_on_tokio(
                async move {
                    let prepared: conn_contract::rpc::attachments::create_upload_url::Success =
                        within(
                            UPLOAD_URL_DEADLINE,
                            "attachment upload url",
                            this.call("attachments.createUploadUrl", &payload),
                        )
                        .await?;
                    let upload_url = this.http_base_url.join(&prepared.relative_url)?;
                    if upload_url.origin() != this.http_base_url.origin() {
                        return Err(ClientError::Connection(
                            "Unexpected attachment upload origin".into(),
                        ));
                    }
                    within(
                        upload_post_deadline(bytes.len()),
                        "attachment upload",
                        this.post_upload(upload_url, &upload_mime, bytes, progress),
                    )
                    .await?;
                    Ok(prepared.attachment_id)
                },
                "attachment upload",
            )
            .await?;

        if image_mime.is_some() {
            Ok(ChatAttachment::Image(ChatImageAttachment {
                r#type: lit::Image,
                id: attachment_id,
                name,
                mime_type,
                size_bytes,
                source: None,
            }))
        } else {
            Ok(ChatAttachment::File(ChatFileAttachment {
                r#type: lit::File,
                id: attachment_id,
                name,
                mime_type,
                size_bytes,
                source: None,
            }))
        }
    }

    /// `POST`s an upload's bytes to its signed URL. An error names neither the URL nor the
    /// answer's body, which may quote it.
    async fn post_upload(
        &self,
        url: url::Url,
        mime_type: &str,
        bytes: Vec<u8>,
        progress: Arc<dyn Fn(f32) + Send + Sync>,
    ) -> Result<(), ClientError> {
        let mut req = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, mime_type)
            .header(reqwest::header::CONTENT_LENGTH, bytes.len())
            .body(reqwest::Body::wrap(uploads::ProgressBody::new(
                bytes, progress,
            )));
        if let Some(token) = self.bearer.read().ok().and_then(|g| g.clone()) {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| ClientError::Connection(err.without_url().to_string()))?;
        if !resp.status().is_success() {
            return Err(ClientError::Connection(format!(
                "attachment upload failed ({})",
                resp.status()
            )));
        }
        Ok(())
    }

    /// Downloads a stored chat attachment (`assets.createUrl` for an `attachment` resource,
    /// then `GET` of the signed URL), as the web client does for message thumbnails.
    ///
    /// # Errors
    /// Returns [`ClientError`] if the RPC, URL resolution or the download fails.
    pub async fn fetch_attachment_bytes(
        &self,
        attachment_id: &str,
    ) -> Result<Vec<u8>, ClientError> {
        let created = self.create_attachment_url(attachment_id).await?;
        let url = self.signed_asset_url(&created.relative_url)?;
        let http = self.no_redirect_http()?;
        self.run_on_tokio(download_bytes(http, url, None, None), "attachment download")
            .await
    }

    /// [`Self::fetch_attachment_bytes`] that gives up after `deadlines`: the `assets.createUrl`
    /// call and the `GET` (connect to last body byte) each fail with a timeout once theirs
    /// passes. Both run on the client's runtime, so the work has ended when this returns.
    ///
    /// # Errors
    /// Returns [`ClientError`] if the RPC, URL resolution or the download fails or times out.
    pub async fn fetch_attachment_bytes_within(
        &self,
        attachment_id: &str,
        deadlines: FetchDeadlines,
    ) -> Result<Vec<u8>, ClientError> {
        self.fetch_attachment_bytes_limited(attachment_id, deadlines, None)
            .await
    }

    fn signed_asset_url(&self, relative: &str) -> Result<url::Url, ClientError> {
        let url = self.http_base_url.join(relative)?;
        if url.origin() != self.http_base_url.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(ClientError::Connection("invalid attachment origin".into()));
        }
        Ok(url)
    }

    /// A client that sends no `Referer` and never follows a redirect: a 3xx answer comes back as
    /// is, so neither a signed asset URL nor the bearer leaves the server the request was for.
    fn no_redirect_http(&self) -> Result<reqwest::Client, ClientError> {
        self.no_redirect_http
            .get_or_init(|| {
                reqwest::Client::builder()
                    .referer(false)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|error| error.to_string())
            })
            .clone()
            .map_err(ClientError::Connection)
    }

    pub async fn fetch_attachment_bytes_limited(
        &self,
        attachment_id: &str,
        deadlines: FetchDeadlines,
        limit: Option<usize>,
    ) -> Result<Vec<u8>, ClientError> {
        let this = self.clone();
        let attachment_id = attachment_id.to_owned();
        self.run_on_tokio(
            async move {
                let created = within(
                    deadlines.rpc,
                    "attachment url",
                    this.create_attachment_url(&attachment_id),
                )
                .await?;
                let url = this.signed_asset_url(&created.relative_url)?;
                download_bytes(
                    this.no_redirect_http()?,
                    url,
                    limit,
                    Some(deadlines.download),
                )
                .await
            },
            "attachment download",
        )
        .await
    }

    async fn create_attachment_url(
        &self,
        attachment_id: &str,
    ) -> Result<conn_contract::rpc::assets::create_url::Success, ClientError> {
        let payload = conn_contract::AssetCreateUrlInput {
            resource: conn_contract::AssetResource::Attachment(
                conn_contract::AssetResourceAttachment {
                    tag: lit::Attachment,
                    attachment_id: attachment_id.to_owned(),
                    file_name: None,
                    mime_type: None,
                    disposition: None,
                    render_intent: None,
                },
            ),
        };
        self.call::<conn_contract::rpc::assets::create_url::Payload, conn_contract::rpc::assets::create_url::Success>(
            "assets.createUrl",
            &payload,
        )
        .await
    }

    /// Mints an inline HTML attachment URL with the server's matching sandbox policy.
    pub async fn attachment_document_url(
        &self,
        attachment_id: &str,
        is_mcp: bool,
    ) -> Result<url::Url, ClientError> {
        self.inline_attachment_url(attachment_id, "document.html", "text/html", is_mcp)
            .await
    }

    /// Mints the signed media URL used by a sent video's inline player.
    pub async fn attachment_video_url(
        &self,
        attachment_id: &str,
        name: &str,
        mime: &str,
    ) -> Result<url::Url, ClientError> {
        self.inline_attachment_url(attachment_id, name, mime, false)
            .await
    }

    async fn inline_attachment_url(
        &self,
        attachment_id: &str,
        name: &str,
        mime: &str,
        is_mcp: bool,
    ) -> Result<url::Url, ClientError> {
        let payload = conn_contract::AssetCreateUrlInput {
            resource: conn_contract::AssetResource::Attachment(
                conn_contract::AssetResourceAttachment {
                    tag: lit::Attachment,
                    attachment_id: attachment_id.to_owned(),
                    file_name: Some(name.to_owned()),
                    mime_type: Some(mime.to_owned()),
                    disposition: Some(conn_contract::AssetResourceAttachmentDisposition::Inline),
                    render_intent: is_mcp.then_some(lit::McpApp),
                },
            ),
        };
        let created = self
            .call::<_, conn_contract::rpc::assets::create_url::Success>(
                "assets.createUrl",
                &payload,
            )
            .await?;
        Ok(self.http_base_url.join(&created.relative_url)?)
    }

    /// Asks the server for a signed URL to the workspace file `path` of thread `thread_id`
    /// (`assets.createUrl`, `workspace-file`), as web Conn's file previews do.
    ///
    /// # Errors
    /// Returns [`ClientError`] if the RPC or URL resolution fails.
    pub async fn workspace_file_url(
        &self,
        thread_id: &str,
        path: &str,
    ) -> Result<url::Url, ClientError> {
        let payload = conn_contract::AssetCreateUrlInput {
            resource: conn_contract::AssetResource::WorkspaceFile(
                conn_contract::AssetResourceWorkspaceFile {
                    tag: lit::WorkspaceFile,
                    thread_id: thread_id.to_owned(),
                    path: path.to_owned(),
                },
            ),
        };
        let created = self
            .call::<conn_contract::rpc::assets::create_url::Payload, conn_contract::rpc::assets::create_url::Success>(
                "assets.createUrl",
                &payload,
            )
            .await?;
        Ok(self.http_base_url.join(&created.relative_url)?)
    }

    /// Downloads the workspace file `path` of thread `thread_id` as bytes (an image, say), through
    /// a signed asset URL.
    ///
    /// # Errors
    /// Returns [`ClientError`] if the RPC, URL resolution or the download fails.
    pub async fn fetch_workspace_file_bytes(
        &self,
        thread_id: &str,
        path: &str,
    ) -> Result<Vec<u8>, ClientError> {
        let url = self.workspace_file_url(thread_id, path).await?;
        let http = self.http.clone();
        let bearer = self.bearer.read().ok().and_then(|g| g.clone());
        self.run_on_tokio(
            async move {
                let mut req = http.get(url);
                if let Some(token) = bearer {
                    req = req.bearer_auth(token);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|err| ClientError::Connection(err.to_string()))?;
                if !resp.status().is_success() {
                    return Err(ClientError::Connection(format!(
                        "file download failed ({})",
                        resp.status()
                    )));
                }
                resp.bytes()
                    .await
                    .map(|bytes| bytes.to_vec())
                    .map_err(|err| ClientError::Connection(err.to_string()))
            },
            "workspace file download",
        )
        .await
    }

    /// Subscribes to `orchestration.subscribeShell`.
    ///
    /// Items arrive as [`ClientEvent::Shell`]. Automatically resubscribes after reconnect using
    /// the last observed sequence as `afterSequence`.
    pub fn subscribe_shell(&self) {
        let _ = self.cmd_tx.send(Command::SubscribeShell {
            include_idle_subagents: false,
        });
    }

    /// Includes idle children so an unsettled subagent can be cached before it is opened.
    pub fn subscribe_shell_with_idle_subagents(&self) {
        let _ = self.cmd_tx.send(Command::SubscribeShell {
            include_idle_subagents: true,
        });
    }

    /// Subscribes to `subscribeServerConfig`, which sends the server config and then every
    /// provider status change.
    ///
    /// Items arrive as [`ClientEvent::ServerConfig`]. Automatically resubscribes after reconnect;
    /// the server then sends a fresh snapshot.
    pub fn subscribe_server_config(&self) {
        let _ = self.cmd_tx.send(Command::SubscribeServerConfig);
    }

    /// Subscribes to `orchestration.subscribeThread` for `thread_id`.
    ///
    /// Items arrive as [`ClientEvent::Thread`]. Automatically resubscribes after reconnect using
    /// the last observed sequence as `afterSequence`.
    pub fn subscribe_thread(&self, thread_id: &str) {
        let _ = self
            .cmd_tx
            .send(Command::SubscribeThread(thread_id.to_owned()));
    }

    /// Replaces `thread_id`'s subscription with a fresh `orchestration.subscribeThread` request
    /// omitting `afterSequence` so the server returns an authoritative snapshot.
    pub fn refresh_thread(&self, thread_id: &str) {
        let _ = self
            .cmd_tx
            .send(Command::RefreshThread(thread_id.to_owned()));
    }

    /// Subscribes `thread_id` for a local store that owns its cursor: the stream opens with the
    /// rows changed after `after` (`changesAfterSequence`), or a bounded snapshot when `after` is
    /// `None` or the server cannot patch. The cursor moves only through
    /// [`Self::set_thread_cursor`]. Subscribing again re-ranks it: lower `priority` resubscribes
    /// first after a reconnect.
    pub fn subscribe_thread_from(
        &self,
        thread_id: &str,
        after: Option<i64>,
        priority: u32,
        generation: u64,
    ) {
        let _ = self.cmd_tx.send(Command::SubscribeThreadFrom {
            thread_id: thread_id.to_owned(),
            after,
            priority,
            generation,
        });
    }

    /// Re-ranks a thread [`Self::subscribe_thread_from`] asked for, without asking for its
    /// stream again: one the server ended or refused stays down.
    pub fn rank_thread(&self, thread_id: &str, priority: u32) {
        let _ = self.cmd_tx.send(Command::RankThread {
            thread_id: thread_id.to_owned(),
            priority,
        });
    }

    /// The store committed `thread_id` through `after`; a reconnect resumes from there.
    pub fn set_thread_cursor(&self, thread_id: &str, after: i64) {
        let _ = self.cmd_tx.send(Command::SetThreadCursor {
            thread_id: thread_id.to_owned(),
            after,
        });
    }

    /// Interrupts and removes the thread subscription for `thread_id`.
    pub fn unsubscribe_thread(&self, thread_id: &str) {
        let _ = self
            .cmd_tx
            .send(Command::UnsubscribeThread(thread_id.to_owned()));
    }

    /// Subscribes to `panels.requests` as a first-class auto-resubscribed stream so agent panel
    /// calls (`panel_open`, `database_query`, `mcp_connect`, `mcp_call`) resume immediately on
    /// WebSocket reconnect with zero retry gap.
    pub fn subscribe_panel_requests(&self, device_name: Option<String>) {
        self.subscribe_files_thread(device_name, None, false);
    }

    pub fn subscribe_files_thread(
        &self,
        device_name: Option<String>,
        files_thread: Option<String>,
        files_only: bool,
    ) {
        let mut panels = self
            .panels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let subscription = conn_contract::source::DesktopPanelSubscription {
            panel: conn_contract::AgentPanelSubscribeInput { device_name },
            files_thread,
            files_only,
            // This client's app hosts agent browser tabs (`preview::host`), so the server may
            // ask it to open its Browser panel for an agent that has no tab yet. The Electron
            // desktop sends no such flag, and the server never asks it. An app whose browser
            // cannot run says so with [`Self::set_hosts_agent_tabs`].
            hosts_agent_tabs: !files_only && panels.hosts_agent_tabs,
        };
        let input = conn_contract::source::PanelSubscriptionFrame {
            subscription,
            hosts_panel_groups: !files_only && panels.hosts_panel_groups,
        };
        panels.current = Some(input.clone());
        let _ = self.cmd_tx.send(Command::SubscribePanelRequests(input));
    }

    /// Whether this client hosts agent browser tabs. An app whose browser cannot run (another
    /// process holds its profile, or it failed to start) says false, so the server stops asking
    /// it to open Browser tabs for agents. A live `panels.requests` subscription is renewed with
    /// the new value.
    pub fn set_hosts_agent_tabs(&self, hosts: bool) {
        self.change_panels(|panels| panels.hosts_agent_tabs = hosts);
    }

    /// Whether this client answers the actions on open panels and their windows
    /// ([`conn_contract::source::PanelGroupAction`]). A server sends none before it says so. A
    /// live `panels.requests` subscription is renewed with the new value.
    pub fn set_hosts_panel_groups(&self, hosts: bool) {
        self.change_panels(|panels| panels.hosts_panel_groups = hosts);
    }

    fn change_panels(&self, change: impl FnOnce(&mut PanelSubscriptionState)) {
        let mut panels = self
            .panels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut panels);
        if let Some(input) = panels.renewed() {
            let _ = self.cmd_tx.send(Command::SubscribePanelRequests(input));
        }
    }

    /// What this connection subscribes to `panels.requests` with, now and after each reconnect.
    /// `None` while it listens to none.
    #[must_use]
    pub fn panel_subscription(&self) -> Option<conn_contract::source::PanelSubscriptionFrame> {
        let panels = self.panels.lock();
        let panels = panels.unwrap_or_else(std::sync::PoisonError::into_inner);
        panels.current.clone()
    }

    pub fn same_connection(&self, other: &Self) -> bool {
        self.cmd_tx.same_channel(&other.cmd_tx)
    }

    /// Stops listening to `panels.requests`.
    pub fn unsubscribe_panel_requests(&self) {
        self.panels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current = None;
        let _ = self.cmd_tx.send(Command::UnsubscribePanelRequests);
    }

    /// Subscribes to `annotations.subscribe` for `project_id`, auto-resubscribing on reconnect.
    pub fn subscribe_annotations(&self, project_id: &str) {
        let _ = self
            .cmd_tx
            .send(Command::SubscribeAnnotations(project_id.to_owned()));
    }

    /// Stops listening to `annotations.subscribe` for `project_id`.
    pub fn unsubscribe_annotations(&self, project_id: &str) {
        let _ = self
            .cmd_tx
            .send(Command::UnsubscribeAnnotations(project_id.to_owned()));
    }

    /// Calls a unary RPC method with raw JSON payload and response.
    ///
    /// Safe to await from any async executor (including GPUI's main executor).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] if the server ends the request with a failure exit,
    /// [`ClientError::Connection`] if the socket disconnects mid-call, or [`ClientError::Closed`]
    /// if the connection task has shut down.
    pub async fn call_json(&self, tag: &str, payload: Value) -> Result<Value, ClientError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Call {
                tag: tag.to_owned(),
                payload,
                reply: reply_tx,
            })
            .map_err(|_| ClientError::Closed)?;
        reply_rx.await.map_err(|_| ClientError::Closed)?
    }

    /// Calls a typed unary RPC method.
    ///
    /// Safe to await from any async executor (including GPUI's main executor).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Codec`] if serialization or deserialization fails, or any transport
    /// or RPC error from [`Self::call_json`].
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        tag: &str,
        payload: &P,
    ) -> Result<R, ClientError> {
        let payload_json = serde_json::to_value(payload)?;
        let response_json = self.call_json(tag, payload_json).await?;
        Ok(serde_json::from_value(response_json)?)
    }

    /// Dispatches an orchestration v2 command via `orchestration.dispatchCommand`.
    ///
    /// Safe to await from any async executor (including GPUI's main executor).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Codec`] if serialization fails, or any transport or RPC error from
    /// [`Self::call_json`].
    pub async fn dispatch_command(
        &self,
        command: conn_contract::OrchestrationV2Command,
    ) -> Result<Value, ClientError> {
        let payload = serde_json::to_value(&command)?;
        self.call_json(TAG_DISPATCH_COMMAND, payload).await
    }

    /// Lists test logins stored on the connected environment (`testLogins.list`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] on transport, codec, or server RPC failure.
    pub async fn list_test_logins(&self) -> Result<conn_contract::TestLoginList, ClientError> {
        self.call("testLogins.list", &conn_contract::ServerProbePayload {})
            .await
    }

    /// Saves a new test login on the connected environment (`testLogins.save`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] on transport, codec, or server RPC failure.
    pub async fn save_test_login(
        &self,
        input: &conn_contract::SaveTestLoginInput,
    ) -> Result<conn_contract::TestLoginSummary, ClientError> {
        self.call("testLogins.save", input).await
    }

    /// Updates an existing test login on the connected environment (`testLogins.update`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] on transport, codec, or server RPC failure.
    pub async fn update_test_login(
        &self,
        input: &conn_contract::UpdateTestLoginInput,
    ) -> Result<conn_contract::TestLoginSummary, ClientError> {
        self.call("testLogins.update", input).await
    }

    /// Removes a test login from the connected environment (`testLogins.remove`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] on transport, codec, or server RPC failure.
    pub async fn remove_test_login(&self, id: &str) -> Result<(), ClientError> {
        self.call_json("testLogins.remove", serde_json::json!({ "id": id }))
            .await
            .map(|_| ())
    }

    /// Reveals the stored password and optional OTP secret of one test login (`testLogins.reveal`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] on transport, codec, or server RPC failure.
    pub async fn reveal_test_login(
        &self,
        id: &str,
    ) -> Result<conn_contract::TestLoginSecrets, ClientError> {
        self.call(
            "testLogins.reveal",
            &conn_contract::AuthRevokePairingLinkInput { id: id.to_owned() },
        )
        .await
    }

    /// Starts a generic streaming RPC call, returning a [`StreamId`] and a bounded receiver of
    /// raw JSON items.
    ///
    /// Dropping the receiver or calling [`Self::cancel_stream`] sends a `FromClient::Interrupt`
    /// to the server.
    #[must_use]
    pub fn stream_json(&self, tag: &str, payload: Value) -> (StreamId, mpsc::Receiver<Value>) {
        let stream_id = StreamId(self.next_stream_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let _ = self.cmd_tx.send(Command::StartStream {
            stream_id,
            tag: tag.to_owned(),
            payload,
            tx,
        });
        (stream_id, rx)
    }

    /// The session that is up now. `None` while the driver connects, waits or has stopped.
    fn current_session(&self) -> Option<u64> {
        self.session.has_changed().ok()?;
        Some(*self.session.borrow()).filter(|session| *session != 0)
    }

    /// Resolves once `session` is no longer the one that is up.
    async fn session_over(&self, session: u64) {
        // An error means that the driver has stopped.
        let _ = self
            .session
            .clone()
            .wait_for(|current| *current != session)
            .await;
    }

    /// [`Self::stream_json`] for a stream that only means something on the session that is up
    /// now. Without one nothing is queued, and the stream has ended. It is never sent on another
    /// session.
    fn session_stream(&self, tag: &str, payload: Value) -> SessionStream {
        let stream_id = StreamId(self.next_stream_id.fetch_add(1, Ordering::Relaxed));
        let (tx, items) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let (exit, exited) = oneshot::channel();
        let session = self.current_session();
        let payload = Arc::new(std::sync::Mutex::new(session.map(|_| payload)));
        if let Some(session) = session {
            let _ = self.cmd_tx.send(Command::StartSessionStream {
                session,
                stream_id,
                tag: tag.to_owned(),
                payload: Arc::clone(&payload),
                tx,
                exit,
            });
        }
        SessionStream {
            connection: self.clone(),
            session,
            stream_id,
            payload,
            items,
            exit: Some(exited),
        }
    }

    /// Cancels an active stream started by [`Self::stream_json`].
    pub fn cancel_stream(&self, stream_id: StreamId) {
        let _ = self.cmd_tx.send(Command::CancelStream(stream_id));
    }

    /// Probes liveness of the active transport (wake, iOS foreground, or network path change)
    /// without unconditionally tearing down healthy sockets.
    ///
    /// When connected: sends one coalesced `Ping` (optionally rebinding QUIC onto a fresh
    /// ephemeral UDP socket when `rebind_quic` is true) and triggers a 0-backoff reconnect only
    /// if no server frame arrives within the bounded probe deadline (~1.5 s).
    /// When disconnected/backing off: clears any negative UDP cache and reconnects immediately.
    pub fn probe(&self, rebind_quic: bool) {
        let _ = self.cmd_tx.send(Command::Probe { rebind_quic });
    }

    /// Stop the transport, keeping desired subscriptions and safe pending calls.
    /// The receipt resolves after the driver has released the active session.
    pub fn pause(&self) -> oneshot::Receiver<()> {
        let (done, receipt) = oneshot::channel();
        let _ = self.cmd_tx.send(Command::Pause(done));
        receipt
    }

    /// Allow a backgrounded transport to reconnect immediately.
    pub fn resume(&self) {
        let _ = self.cmd_tx.send(Command::Resume);
    }

    /// Drops any current WebSocket session or reconnect backoff sleep and reconnects immediately,
    /// preserving subscriptions and stream sequence cursors.
    pub fn reconnect(&self) {
        let _ = self.cmd_tx.send(Command::Reconnect);
    }

    /// Cleanly closes the connection and stops its background task.
    pub fn close(&self) {
        let _ = self.cmd_tx.send(Command::Close);
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Connection>();
    assert_send_sync::<ClientError>();
    assert_send_sync::<ServerConfig>();
    assert_send_sync::<ClientEvent>();
    assert_send_sync::<StreamId>();
    assert_send_sync::<device_hub::DeviceHubAccess>();
    assert_send_sync::<device_hub::DeviceHubVendor>();
};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use conn_ws::{Exit, FromClient, FromServer, RequestId, encode_server_frame, frame_parts};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn sends_ack_for_split_chunks_handles_unary_and_interrupts_stream()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<FromClient>();

        let server_task = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let Ok(frames) = conn_ws::decode_client_message(&text) else {
                    continue;
                };
                for frame in frames {
                    let _ = seen_tx.send(frame.clone());
                    if let FromClient::Request(req) = frame {
                        match req.tag.as_str() {
                            "test.echo" => {
                                let reply = FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::success(json!({ "ok": true, "in": req.payload })),
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&reply).into()))
                                    .await;
                            }
                            "test.fail" => {
                                let reply = FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::fail(json!({ "_tag": "Boom" })),
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&reply).into()))
                                    .await;
                            }
                            "test.stream" => {
                                let big = "a".repeat(200);
                                let chunk = FromServer::Chunk {
                                    request_id: req.id,
                                    values: vec![json!({ "chunk": 1, "pad": big })],
                                };
                                let raw = encode_server_frame(&chunk);
                                for part in frame_parts::split(&raw, 64) {
                                    let _ = ws.send(Message::Text(part.into())).await;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("test-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );

        // Wait for Connected.
        let mut connected = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "client must reach Connected status");

        // Unary success.
        let echo = conn.call_json("test.echo", json!({ "n": 7 })).await?;
        assert_eq!(
            echo,
            json!({ "ok": true, "in": { "n": 7 } }),
            "unary call_json must return server success value"
        );

        // Unary failure.
        let err = conn.call_json("test.fail", json!({})).await;
        assert!(
            matches!(err, Err(ClientError::Rpc(_))),
            "failure exit must map to ClientError::Rpc, got {err:?}"
        );

        // Split stream chunk -> verify item arrives, Ack is sent, and cancel_stream sends Interrupt.
        let (stream_id, mut stream_rx) = conn.stream_json("test.stream", json!({}));
        let item = tokio::time::timeout(Duration::from_secs(5), stream_rx.recv())
            .await?
            .ok_or("stream closed before yielding item")?;
        assert_eq!(
            item["chunk"],
            json!(1),
            "reassembled split chunk item must reach stream receiver"
        );

        conn.cancel_stream(stream_id);

        let mut saw_ack = false;
        let mut saw_interrupt = false;
        let check_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < check_deadline && !(saw_ack && saw_interrupt) {
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(500), seen_rx.recv()).await
            {
                match frame {
                    FromClient::Ack {
                        request_id: RequestId::Number(_),
                    } => saw_ack = true,
                    FromClient::Interrupt {
                        request_id: RequestId::Number(_),
                    } => saw_interrupt = true,
                    _ => {}
                }
            }
        }
        assert!(saw_ack, "client must send Ack after receiving a Chunk");
        assert!(
            saw_interrupt,
            "client must send Interrupt when cancel_stream is called"
        );

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        Ok(())
    }

    fn file_contents_input(
        base: &str,
        head: Option<&str>,
    ) -> conn_contract::PullRequestDiffFileContentsInput {
        conn_contract::PullRequestDiffFileContentsInput {
            project_id: "p1".to_owned(),
            host: Some("github.com".to_owned()),
            expected_account_id: Some("acct-1".to_owned()),
            allow_stale: None,
            repository: "nckrtl/conn".to_owned(),
            number: 715,
            commit: None,
            change_type: conn_contract::ReviewDiffChangeType::RenameChanged,
            old_path: "src/old.rs".to_owned(),
            new_path: "src/new.rs".to_owned(),
            base_sha: Some(base.to_owned()),
            head_sha: head.map(str::to_owned),
        }
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn pull_request_diff_file_contents_binds_the_full_revision_pair()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<(String, Value)>();
        let server_task = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let Ok(frames) = conn_ws::decode_client_message(&text) else {
                    continue;
                };
                for frame in frames {
                    let FromClient::Request(req) = frame else {
                        continue;
                    };
                    let _ = seen_tx.send((req.tag.clone(), req.payload.clone()));
                    let exit = if req.payload["headSha"] == json!("b".repeat(40)) {
                        Exit::fail(json!({
                            "_tag": "PullRequestOperationError",
                            "operation": "diffFileContents",
                            "detail": "The pull request changed. Reload it first.",
                        }))
                    } else {
                        Exit::success(json!({ "oldContents": "a\n", "newContents": "b\n" }))
                    };
                    let reply = FromServer::Exit {
                        request_id: req.id,
                        exit,
                    };
                    let _ = ws
                        .send(Message::Text(encode_server_frame(&reply).into()))
                        .await;
                }
            }
        });

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("test-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                break;
            }
        }

        let base = "0123456789abcdef0123456789abcdef01234567";
        let head = "f".repeat(64);
        // Partial or abbreviated pairs never reach Conn Server.
        for input in [
            file_contents_input(base, None),
            file_contents_input("0123456", Some(&head)),
            file_contents_input(base, Some(&"f".repeat(41))),
            file_contents_input(&"g".repeat(40), Some(&head)),
        ] {
            let error = conn
                .pull_request_diff_file_contents(input)
                .await
                .expect_err("an unpinned read is refused");
            assert!(
                matches!(&error, ClientError::Rpc(v) if v[0]["error"]["_tag"] == "PullRequestOperationError"),
                "{error:?}"
            );
        }

        let contents = conn
            .pull_request_diff_file_contents(file_contents_input(base, Some(&head)))
            .await?;
        assert_eq!(contents.old_contents, "a\n");
        assert_eq!(contents.new_contents, "b\n");
        let (tag, payload) = tokio::time::timeout(Duration::from_secs(5), seen_rx.recv())
            .await?
            .ok_or("no request")?;
        assert_eq!(tag, "pullRequests.diffFileContents");
        assert_eq!(payload["baseSha"], json!(base));
        assert_eq!(payload["headSha"], json!(head));
        assert_eq!(payload["changeType"], json!("rename-changed"));
        assert_eq!(payload["oldPath"], json!("src/old.rs"));
        assert_eq!(payload["newPath"], json!("src/new.rs"));
        assert_eq!(payload["expectedAccountId"], json!("acct-1"));
        assert!(
            seen_rx.try_recv().is_err(),
            "the refused reads sent nothing"
        );

        // A moved pull request comes back as its typed error.
        let changed = conn
            .pull_request_diff_file_contents(file_contents_input(base, Some(&"b".repeat(40))))
            .await
            .expect_err("a changed revision fails");
        assert!(
            matches!(&changed, ClientError::Rpc(v) if v[0]["error"]["detail"].as_str().is_some_and(|d| d.contains("changed"))),
            "{changed:?}"
        );

        assert!(is_full_commit_sha(base) && is_full_commit_sha(&head));
        assert!(!is_full_commit_sha("abc1234") && !is_full_commit_sha(""));

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn preserves_after_sequence_across_thread_resubscribe_sets_bounded_flag_and_gets_turn_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (sub_payloads_tx, mut sub_payloads_rx) = mpsc::unbounded_channel::<Value>();
        let (turn_item_req_tx, mut turn_item_req_rx) = mpsc::unbounded_channel::<Value>();

        let server_task = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };

            let mut sub_count = 0usize;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let Ok(frames) = conn_ws::decode_client_message(&text) else {
                    continue;
                };
                for frame in frames {
                    if let FromClient::Request(req) = frame {
                        match req.tag.as_str() {
                            "orchestration.subscribeThread" => {
                                sub_count += 1;
                                let _ = sub_payloads_tx.send(req.payload.clone());
                                if sub_count == 1 {
                                    // Send a minimal event advancing sequence to 42, then synchronized.
                                    let chunk = FromServer::Chunk {
                                        request_id: req.id,
                                        values: vec![
                                            json!({
                                                "kind": "event",
                                                "sequence": 42,
                                                "event": {
                                                    "type": "custom.noop",
                                                    "payload": null
                                                }
                                            }),
                                            json!({ "kind": "synchronized" }),
                                        ],
                                    };
                                    let _ = ws
                                        .send(Message::Text(encode_server_frame(&chunk).into()))
                                        .await;
                                } else {
                                    let chunk = FromServer::Chunk {
                                        request_id: req.id,
                                        values: vec![json!({ "kind": "synchronized" })],
                                    };
                                    let _ = ws
                                        .send(Message::Text(encode_server_frame(&chunk).into()))
                                        .await;
                                }
                            }
                            "orchestration.getTurnItem" => {
                                let _ = turn_item_req_tx.send(req.payload.clone());
                                let reply = FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::success(json!({
                                        "item": {
                                            "id": "item-9",
                                            "threadId": "thread-1",
                                            "runId": "run-1",
                                            "nodeId": null,
                                            "providerThreadId": null,
                                            "providerTurnId": null,
                                            "nativeItemRef": null,
                                            "parentItemId": null,
                                            "ordinal": 1,
                                            "status": "completed",
                                            "title": null,
                                            "startedAt": "2026-11-22T10:00:00.000Z",
                                            "completedAt": "2026-11-22T10:00:01.000Z",
                                            "updatedAt": "2026-11-22T10:00:01.000Z",
                                            "type": "assistant_message",
                                            "messageId": "msg-9",
                                            "text": "Hydrated body",
                                            "streaming": false
                                        }
                                    })),
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&reply).into()))
                                    .await;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("test-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );

        // Subscribe first time -> acceptBoundedSnapshot=true, no acceptDeferredWork, no afterSequence.
        conn.subscribe_thread("thread-1");
        let first_sub = tokio::time::timeout(Duration::from_secs(5), sub_payloads_rx.recv())
            .await?
            .ok_or("missing first subscribeThread payload")?;
        assert_eq!(first_sub["threadId"], json!("thread-1"));
        assert_eq!(
            first_sub["acceptBoundedSnapshot"],
            json!(true),
            "subscribeThread must set acceptBoundedSnapshot=true"
        );
        assert!(
            first_sub.get("acceptDeferredWork").is_none(),
            "acceptDeferredWork must remain unset for now"
        );
        assert!(
            first_sub.get("afterSequence").is_none(),
            "initial subscribeThread must omit afterSequence"
        );

        // Wait until the client observes the sequence=42 event and Synchronized.
        let mut saw_sync = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Thread {
                thread_id,
                item: conn_contract::OrchestrationV2ThreadStreamItem::Synchronized(_),
                ..
            })) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await
                && thread_id == "thread-1"
            {
                saw_sync = true;
                break;
            }
        }
        assert!(saw_sync, "client must receive Synchronized for thread-1");

        // Switch away and back -> must preserve afterSequence=42!
        conn.unsubscribe_thread("thread-1");
        conn.subscribe_thread("thread-1");
        let second_sub = tokio::time::timeout(Duration::from_secs(5), sub_payloads_rx.recv())
            .await?
            .ok_or("missing second subscribeThread payload")?;
        assert_eq!(
            second_sub["afterSequence"],
            json!(42),
            "resubscribing after unsubscribe must preserve last observed afterSequence"
        );
        assert_eq!(
            second_sub["acceptBoundedSnapshot"],
            json!(true),
            "resubscribe must keep acceptBoundedSnapshot=true"
        );

        // Typed orchestration.getTurnItem RPC.
        let item = conn
            .get_turn_item("thread-1", "item-9", Some("rev-1"))
            .await?;
        let req_payload = tokio::time::timeout(Duration::from_secs(5), turn_item_req_rx.recv())
            .await?
            .ok_or("missing getTurnItem payload")?;
        assert_eq!(
            req_payload,
            json!({
                "threadId": "thread-1",
                "itemId": "item-9",
                "revision": "rev-1"
            })
        );
        assert!(
            matches!(
                item,
                Some(conn_contract::OrchestrationV2TurnItem::AssistantMessage(ref m))
                    if m.id == "item-9" && m.text == "Hydrated body"
            ),
            "get_turn_item must decode assistant item, got {item:?}"
        );

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        Ok(())
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! while propagating setup errors with ?"
    )]
    fn upload_chat_attachment_succeeds_from_non_tokio_executor()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // Mirrors GPUI: Connection runs on a dedicated Tokio runtime while the caller awaits
        // `upload_chat_attachment` from a thread with no Tokio runtime entered.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;

        let (addr, upload_rx, server_handle) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let (upload_tx, upload_rx) = oneshot::channel::<(String, Vec<u8>)>();
            let handle = tokio::spawn(async move {
                let mut upload_tx = Some(upload_tx);
                for _ in 0..4 {
                    let Ok((mut tcp, _)) = listener.accept().await else {
                        break;
                    };
                    let mut peek = [0u8; 64];
                    let Ok(n) = tcp.peek(&mut peek).await else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&peek[..n]);
                    if head.starts_with("POST /api/attachments/upload/tok-img ") {
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let header_end = loop {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&buf[..read]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                        let content_len: usize = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_len {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                break;
                            };
                            if read == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..read]);
                        }
                        let body = raw[header_end..header_end + content_len].to_vec();
                        if let Some(tx) = upload_tx.take() {
                            let _ = tx.send((headers, body));
                        }
                        let _ = tcp
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                            )
                            .await;
                        break;
                    }
                    // WebSocket upgrade for RPC (`attachments.createUploadUrl`).
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                            return;
                        };
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                                continue;
                            };
                            for frame in frames {
                                if let FromClient::Request(req) = frame
                                    && req.tag == "attachments.createUploadUrl"
                                {
                                    let reply = FromServer::Exit {
                                        request_id: req.id,
                                        exit: Exit::success(json!({
                                            "attachmentId": "att-img-1",
                                            "relativeUrl": "/api/attachments/upload/tok-img",
                                            "expiresAt": 1_900_000_000_000_i64
                                        })),
                                    };
                                    let _ = ws
                                        .send(Message::Text(encode_server_frame(&reply).into()))
                                        .await;
                                }
                            }
                        }
                    });
                }
            });
            Ok::<_, std::io::Error>((addr, upload_rx, handle))
        })?;

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("test-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start(config, rt.handle());

        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                    tokio::time::timeout(Duration::from_secs(1), events.recv()).await
                {
                    return Ok(());
                }
            }
            Err("client did not reach Connected status")
        })?;

        // Poll on a non-Tokio executor (no Tokio reactor entered on this thread!).
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must not have an entered Tokio runtime"
        );
        let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let attachment = futures::executor::block_on(conn.upload_chat_attachment(
            "screenshot.png".to_owned(),
            "image/png".to_owned(),
            png_bytes.clone(),
        ))?;

        match attachment {
            ChatAttachment::Image(img) => {
                assert_eq!(img.id, "att-img-1");
                assert_eq!(img.name, "screenshot.png");
                assert_eq!(img.mime_type, "image/png");
                assert_eq!(img.size_bytes, i64::try_from(png_bytes.len())?);
            }
            other => panic!("expected ChatAttachment::Image, got {other:?}"),
        }

        let (headers, body) = rt.block_on(async {
            Ok::<_, Box<dyn std::error::Error>>(
                tokio::time::timeout(Duration::from_secs(5), upload_rx).await??,
            )
        })?;
        assert_eq!(body, png_bytes, "uploaded image bytes must match");
        let lower_headers = headers.to_ascii_lowercase();
        assert!(
            lower_headers.contains("content-type: image/png"),
            "upload must send image/png Content-Type:\n{headers}"
        );
        assert!(
            lower_headers.contains("authorization: bearer test-bearer"),
            "upload must send bearer authorization:\n{headers}"
        );

        conn.close();
        let _ = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! while propagating setup errors with ?"
    )]
    async fn reconnect_reestablishes_session_and_restores_subscriptions()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (accept_tx, mut accept_rx) = mpsc::unbounded_channel::<usize>();

        let server = tokio::spawn(async move {
            for session_idx in 1..=2 {
                let Ok((tcp, _)) = listener.accept().await else {
                    return;
                };
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let _ = accept_tx.send(session_idx);
                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
            }
        });

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("test-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );
        conn.subscribe_shell();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), accept_rx.recv()).await?,
            Some(1),
            "first session should connect"
        );
        // Wait for Connected event from session 1.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                break;
            }
        }

        conn.reconnect();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), accept_rx.recv()).await?,
            Some(2),
            "reconnect() must establish a fresh WebSocket session immediately"
        );

        let mut reconnected = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                reconnected = true;
                break;
            }
        }
        assert!(
            reconnected,
            "reconnect() must emit Connected for the new session"
        );

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        Ok(())
    }
}

#[cfg(test)]
mod deadline_tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_stalled_url_call_fails_at_its_deadline() {
        let started = tokio::time::Instant::now();
        let result: Result<(), _> = within(
            Duration::from_secs(15),
            "attachment url",
            std::future::pending(),
        )
        .await;
        let err = result.expect_err("a call that never answers times out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert_eq!(started.elapsed(), Duration::from_secs(15));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_download_body_fails_at_its_deadline() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        // Answers with headers promising 100 bytes, sends 7, then holds the socket open.
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
                .await;
            std::future::pending::<()>().await;
        });
        let url = url::Url::parse(&format!("http://{address}/attachment")).expect("url");
        let started = tokio::time::Instant::now();
        let result = download_bytes(
            reqwest::Client::new(),
            url,
            None,
            Some(Duration::from_secs(30)),
        )
        .await;
        let err = result.expect_err("a body that never ends times out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() <= Duration::from_secs(30));
    }
}

/// The bearer-carrying JSON calls (the pull request diff among them) against a local server.
#[cfg(test)]
mod redirect_tests {
    use super::*;

    /// A tiny HTTP/1.1 server: `answer(path)` gives the status and extra headers.
    /// Returns its address and the `(path, authorization)` of every pull request call it saw.
    async fn diff_fixture(
        answer: impl Fn(&str) -> (String, Vec<(String, String)>) + Send + Sync + 'static,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                let answer = Arc::clone(&answer);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buffer).into_owned();
                    let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                    let authorization = head.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("authorization")
                            .then(|| value.trim().to_owned())
                    });
                    if path.contains("pull-requests") {
                        log.lock().expect("log").push((path.clone(), authorization));
                    }
                    let (status, headers) = answer(&path);
                    let body = if status.starts_with("200") {
                        r#"{"patch":"diff --git a/x b/x","truncated":false,"nextCursor":null}"#
                    } else {
                        ""
                    };
                    let mut reply = format!(
                        "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
                        body.len()
                    );
                    for (name, value) in headers {
                        reply.push_str(&format!("{name}: {value}\r\n"));
                    }
                    reply.push_str("\r\n");
                    reply.push_str(body);
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (address, seen)
    }

    fn diff_input() -> conn_contract::PullRequestDiffInput {
        conn_contract::PullRequestDiffInput {
            project_id: "p1".to_owned(),
            host: Some("github.com".to_owned()),
            expected_account_id: None,
            allow_stale: None,
            repository: "nckrtl/conn".to_owned(),
            number: 715,
            cursor: None,
            commit: None,
            path: None,
            base_sha: None,
            head_sha: None,
        }
    }

    fn diff_connection(base: &str) -> Connection {
        let config = ServerConfig {
            http_base_url: url::Url::parse(base).expect("base"),
            credential: Credential::Bearer("synthetic-conn-server-bearer".to_owned()),
        };
        Connection::start(config, &tokio::runtime::Handle::current()).0
    }

    #[tokio::test]
    async fn the_authenticated_diff_call_succeeds_and_never_follows_a_redirect() {
        let (target, target_seen) = diff_fixture(|_| ("200 OK".to_owned(), Vec::new())).await;
        let target_port = target.port();
        let (start, start_seen) = diff_fixture(move |path| {
            let code = path
                .split('/')
                .find_map(|segment| segment.strip_prefix("r"))
                .and_then(|code| code.parse::<u16>().ok());
            let Some(code) = code else {
                return ("200 OK".to_owned(), Vec::new());
            };
            let location = if path.contains("/same/") {
                "/api/pull-requests/diff".to_owned()
            } else if path.contains("/scheme/") {
                format!("https://127.0.0.1:{target_port}/api/pull-requests/diff")
            } else if path.contains("/host/") {
                format!("http://localhost:{target_port}/api/pull-requests/diff")
            } else {
                format!("http://127.0.0.1:{target_port}/api/pull-requests/diff")
            };
            (
                format!("{code} Redirect"),
                vec![("location".to_owned(), location)],
            )
        })
        .await;

        // A normal call carries the bearer to its server and decodes the page.
        let page = diff_connection(&format!("http://{start}/"))
            .pull_request_diff_page(diff_input())
            .await
            .expect("diff page");
        assert_eq!(page.patch, "diff --git a/x b/x");
        assert_eq!(
            start_seen.lock().expect("log").last().cloned(),
            Some((
                "/api/pull-requests/diff".to_owned(),
                Some("Bearer synthetic-conn-server-bearer".to_owned())
            ))
        );

        for code in [301, 302, 303, 307, 308] {
            for case in ["same", "port", "host", "scheme"] {
                let connection = diff_connection(&format!("http://{start}/r{code}/{case}/"));
                let error = connection
                    .pull_request_diff_page(diff_input())
                    .await
                    .expect_err("a redirect is not followed");
                assert!(
                    error.to_string().contains(&code.to_string()),
                    "{code} {case}: {error}"
                );
                let untyped = connection
                    .pull_request_diff(serde_json::json!({}))
                    .await
                    .expect_err("a redirect is not followed");
                assert!(
                    !untyped.to_string().contains("synthetic-conn-server-bearer"),
                    "{code} {case}: {untyped}"
                );
            }
        }
        assert!(
            target_seen.lock().expect("log").is_empty(),
            "no redirect target was asked"
        );
        // One call per attempt, all at the start server's redirecting paths.
        let start_calls = start_seen.lock().expect("log").len();
        assert_eq!(start_calls, 1 + 5 * 4 * 2);
    }

    /// Minimal HTTP + WebSocket test fixture serving `/.well-known/conn/environment` and upgrading
    /// `/ws` (either binary v3 or JSON v2) on an already-bound TCP listener.
    async fn spawn_discovery_and_ws_fixture_on(
        listener: tokio::net::TcpListener,
        discovery_body: String,
        binary_v3: bool,
        answer_pings: Arc<AtomicBool>,
        close_first_after_connect: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
    ) {
        use std::time::Duration;

        use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
        use futures::{SinkExt as _, StreamExt as _};
        use serde_json::json;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_tungstenite::tungstenite::Message;

        let addr = listener.local_addr().expect("addr");
        let ws_accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ping_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ws_times = Arc::new(std::sync::Mutex::new(Vec::new()));

        let ws_accepts_bg = Arc::clone(&ws_accepts);
        let ping_count_bg = Arc::clone(&ping_count);
        let ws_times_bg = Arc::clone(&ws_times);

        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let discovery_body = discovery_body.clone();
                let ws_accepts = Arc::clone(&ws_accepts_bg);
                let ping_count = Arc::clone(&ping_count_bg);
                let ws_times = Arc::clone(&ws_times_bg);
                let answer_pings = Arc::clone(&answer_pings);
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 256];
                    let Ok(n) = tcp.peek(&mut peek_buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&peek_buf[..n]);
                    if head.contains("/.well-known/conn/environment") {
                        let mut drain = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !drain.windows(4).any(|w| w == b"\r\n\r\n") {
                            match tcp.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(read) => drain.extend_from_slice(&chunk[..read]),
                            }
                        }
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            discovery_body.len(),
                            discovery_body
                        );
                        let _ = tcp.write_all(resp.as_bytes()).await;
                        let _ = tcp.shutdown().await;
                        return;
                    }

                    let accept_idx = ws_accepts.fetch_add(1, Ordering::SeqCst) + 1;
                    ws_times
                        .lock()
                        .expect("times")
                        .push(std::time::Instant::now());
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    if close_first_after_connect && accept_idx == 1 {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        let _ = ws.close(None).await;
                        return;
                    }
                    while let Some(Ok(msg)) = ws.next().await {
                        if binary_v3 {
                            if let Message::Binary(bytes) = msg
                                && let Ok(frame) = conn_proto::decode_frame_with_limit::<
                                    conn_proto::ClientFrame,
                                >(
                                    &bytes, conn_proto::MAX_WIRE_FRAME_BYTES
                                )
                            {
                                match frame {
                                    conn_proto::ClientFrame::Ping { nonce } => {
                                        ping_count.fetch_add(1, Ordering::SeqCst);
                                        if answer_pings.load(Ordering::Acquire)
                                            && let Ok(pong) = conn_proto::encode_frame(
                                                &conn_proto::ServerFrame::Pong { nonce },
                                            )
                                        {
                                            let _ = ws.send(Message::Binary(pong.into())).await;
                                        }
                                    }
                                    conn_proto::ClientFrame::Request(req)
                                        if req.tag == "test.echo" =>
                                    {
                                        let exit = conn_proto::ServerFrame::Exit {
                                            request_id: req.id,
                                            exit: conn_proto::RpcExit::Success {
                                                value_json: br#"{"ok":true}"#.to_vec(),
                                            },
                                        };
                                        if let Ok(raw) = conn_proto::encode_frame(&exit) {
                                            let _ = ws.send(Message::Binary(raw.into())).await;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        } else if let Message::Text(text) = msg
                            && let Ok(frames) = conn_ws::decode_client_message(&text)
                        {
                            for frame in frames {
                                match frame {
                                    FromClient::Ping => {
                                        ping_count.fetch_add(1, Ordering::SeqCst);
                                        if answer_pings.load(Ordering::Acquire) {
                                            let _ = ws
                                                .send(Message::Text(
                                                    encode_server_frame(&FromServer::Pong).into(),
                                                ))
                                                .await;
                                        }
                                    }
                                    FromClient::Request(req) if req.tag == "test.echo" => {
                                        let reply = FromServer::Exit {
                                            request_id: req.id,
                                            exit: Exit::success(json!({ "ok": true })),
                                        };
                                        let _ = ws
                                            .send(Message::Text(encode_server_frame(&reply).into()))
                                            .await;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                });
            }
        });

        (addr, ws_accepts, ping_count, ws_times)
    }

    async fn spawn_discovery_and_ws_fixture(
        discovery_body: String,
        binary_v3: bool,
        answer_pings: Arc<AtomicBool>,
        close_first_after_connect: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        spawn_discovery_and_ws_fixture_on(
            listener,
            discovery_body,
            binary_v3,
            answer_pings,
            close_first_after_connect,
        )
        .await
    }

    /// Binds a loopback TCP listener and UDP socket on the exact same port so tests can exercise
    /// a QUIC dial of the HTTP URL's port.
    async fn bind_matching_tcp_and_udp() -> (tokio::net::TcpListener, tokio::net::UdpSocket) {
        for _ in 0..32 {
            let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("tcp bind");
            let port = tcp.local_addr().expect("tcp addr").port();
            if let Ok(udp) = tokio::net::UdpSocket::bind(("127.0.0.1", port)).await {
                return (tcp, udp);
            }
        }
        panic!("could not bind matching loopback TCP and UDP port");
    }

    #[tokio::test]
    async fn quic_trust_rejection_never_downgrades_to_websocket() {
        use serde_json::json;
        use std::time::Duration;

        // `CONN_QUIC=0` (set in some Instance environments) turns QUIC off before any pin is checked,
        // so there is no QUIC handshake to reject and connecting over WebSocket is correct.
        if crate::quic::quic_env_override() == Some(false) {
            eprintln!(
                "skipped: {}=0 turns QUIC off in this environment",
                crate::quic::QUIC_ENV
            );
            return;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let discovery = json!({
            "environmentId": "env-pin-test",
            "binaryProtocolVersion": 3,
            "quic": {
                "port": port,
                "certSha256": "invalid-pin-must-reject",
                "alpn": "conn-v3"
            }
        })
        .to_string();
        let (addr, ws_accepts, _, _) = spawn_discovery_and_ws_fixture_on(
            listener,
            discovery,
            true,
            Arc::new(AtomicBool::new(true)),
            false,
        )
        .await;

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}")).expect("url"),
            credential: Credential::Bearer("synthetic-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::Auto,
                ..StartOptions::default()
            },
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !conn.trust_rejected() {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_millis(50), events.recv()).await
            {
                panic!("trust rejection must NEVER downgrade to WebSocket and connect");
            }
        }
        assert!(
            conn.trust_rejected(),
            "client must record trust_rejected on invalid/mismatched QUIC pin"
        );
        assert_eq!(
            ws_accepts.load(Ordering::SeqCst),
            0,
            "zero WebSocket connections may be attempted after QUIC TrustRejected"
        );
        conn.close();
    }

    #[tokio::test]
    async fn silent_udp_drop_races_ws_v3_fast_and_caches_negative_hint() {
        use serde_json::json;
        use std::time::Duration;

        // Bind a TCP listener and a silent UDP blackhole on the SAME port so QUIC is
        // genuinely attempted and raced against binary WS v3.
        let (tcp_listener, blackhole) = bind_matching_tcp_and_udp().await;
        let blackhole_port = blackhole.local_addr().expect("udp addr").port();
        let discovery = json!({
            "environmentId": "env-udp-drop",
            "binaryProtocolVersion": 3,
            "quic": {
                "port": blackhole_port,
                "certSha256": "a".repeat(64),
                "alpn": "conn-v3"
            }
        })
        .to_string();
        let (addr, ws_accepts, _, _) = spawn_discovery_and_ws_fixture_on(
            tcp_listener,
            discovery,
            true,
            Arc::new(AtomicBool::new(true)),
            true,
        )
        .await;

        let started = std::time::Instant::now();
        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}")).expect("url"),
            credential: Credential::Bearer("synthetic-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::Auto,
                ..StartOptions::default()
            },
        );

        let mut connected_count = 0usize;
        let mut first_connect_elapsed = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && connected_count < 2 {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            {
                connected_count += 1;
                if connected_count == 1 {
                    first_connect_elapsed = Some(started.elapsed());
                }
            }
        }
        let first_elapsed = first_connect_elapsed.expect("first connect succeeded");
        assert_eq!(conn.active_transport(), TransportKind::WebSocketBinaryV3);
        assert!(
            first_elapsed < Duration::from_millis(1200),
            "WS v3 race must recover from silent UDP blackhole near 250ms head start, took {first_elapsed:?}"
        );
        assert_eq!(
            connected_count, 2,
            "second connect after server close must succeed cleanly using cached negative UDP hint"
        );
        assert_eq!(ws_accepts.load(Ordering::SeqCst), 2);
        drop(blackhole);
        conn.close();
    }

    #[tokio::test]
    async fn probe_preserves_healthy_socket_and_fast_reconnects_dead_socket() {
        use serde_json::json;
        use std::time::Duration;

        let answer_pings = Arc::new(AtomicBool::new(true));
        let discovery = json!({
            "environmentId": "env-probe",
            "binaryProtocolVersion": 3
        })
        .to_string();
        let (addr, ws_accepts, ping_count, _) =
            spawn_discovery_and_ws_fixture(discovery, true, Arc::clone(&answer_pings), false).await;

        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}")).expect("url"),
            credential: Credential::Bearer("synthetic-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::BinaryWsV3,
                ..StartOptions::default()
            },
        );

        // Wait for initial Connected.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut connected = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "must connect initially");
        assert_eq!(ws_accepts.load(Ordering::SeqCst), 1);

        // Healthy probe burst: should coalesce into 1 Ping and cause 0 reconnects.
        conn.probe(false);
        conn.probe(false);
        conn.probe(false);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            ws_accepts.load(Ordering::SeqCst),
            1,
            "healthy probe must NOT tear down an alive socket"
        );
        assert_eq!(
            ping_count.load(Ordering::SeqCst),
            1,
            "concurrent probes must coalesce into one Ping"
        );
        let echo = conn.call_json("test.echo", json!({})).await.expect("rpc");
        assert_eq!(echo, json!({ "ok": true }));

        // Simulate blackholed socket (server stops replying to Pings).
        answer_pings.store(false, Ordering::Release);
        let probe_started = std::time::Instant::now();
        conn.probe(false);

        let mut reconnected = false;
        let reconnect_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < reconnect_deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_millis(100), events.recv()).await
            {
                reconnected = true;
                break;
            }
        }
        let probe_elapsed = probe_started.elapsed();
        assert!(
            reconnected,
            "dead socket must reconnect after bounded probe"
        );
        assert_eq!(ws_accepts.load(Ordering::SeqCst), 2);
        assert!(
            probe_elapsed >= Duration::from_millis(1300)
                && probe_elapsed < Duration::from_millis(3200),
            "dead-socket probe should reconnect near 1.5s deadline, took {probe_elapsed:?}"
        );
        conn.close();
    }
}

#[cfg(test)]
mod pull_request_thread_tests {
    use std::time::Duration;

    use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    /// A connected client against a socket that answers each request with `answer` and
    /// reports every `(tag, payload)` it saw.
    async fn pull_request_conn_server(
        answer: impl Fn(&str, &Value) -> Exit + Send + 'static,
    ) -> Result<
        (
            Connection,
            mpsc::UnboundedReceiver<(String, Value)>,
            tokio::task::JoinHandle<()>,
        ),
        Box<dyn std::error::Error>,
    > {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (seen_tx, seen_rx) = mpsc::unbounded_channel::<(String, Value)>();
        let server_task = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let Ok(frames) = conn_ws::decode_client_message(&text) else {
                    continue;
                };
                for frame in frames {
                    let FromClient::Request(req) = frame else {
                        continue;
                    };
                    let _ = seen_tx.send((req.tag.clone(), req.payload.clone()));
                    let reply = FromServer::Exit {
                        request_id: req.id,
                        exit: answer(&req.tag, &req.payload),
                    };
                    let _ = ws
                        .send(Message::Text(encode_server_frame(&reply).into()))
                        .await;
                }
            }
        });
        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("test-bearer".to_owned()),
        };
        let (conn, mut events) = Connection::start_with_options(
            config,
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                break;
            }
        }
        Ok((conn, seen_rx, server_task))
    }

    async fn next_seen(
        seen: &mut mpsc::UnboundedReceiver<(String, Value)>,
    ) -> Result<(String, Value), Box<dyn std::error::Error>> {
        Ok(tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await?
            .ok_or("no request")?)
    }

    fn is_refusal(error: &ClientError) -> bool {
        matches!(error, ClientError::Rpc(v) if v[0]["error"]["_tag"] == "PullRequestOperationError")
    }

    fn pr_ref() -> conn_contract::PullRequestRef {
        conn_contract::PullRequestRef {
            project_id: "p1".to_owned(),
            host: Some("github.com".to_owned()),
            expected_account_id: Some("acct-1".to_owned()),
            allow_stale: Some(false),
            repository: "nckrtl/conn".to_owned(),
            number: 715,
        }
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn pull_request_activity_decodes_threads() -> Result<(), Box<dyn std::error::Error>> {
        let (conn, mut seen, server) = pull_request_conn_server(|_, _| {
            Exit::success(json!({
                "comments": [],
                "commentCount": 0,
                "commentsTruncated": false,
                "reviewThreadsTruncated": false,
                "reviewThreads": [{
                    "id": "PRRT_1",
                    "path": "src/lib.rs",
                    "line": 12,
                    "side": "right",
                    "isResolved": false,
                    "isOutdated": false,
                    "comments": [{
                        "id": "c1",
                        "author": null,
                        "body": "Why?",
                        "createdAt": "2026-12-01T00:00:00Z",
                        "url": null,
                    }],
                    "commentCount": 3,
                    "nextCommentsCursor": "cur-1",
                    "canResolve": true,
                }, {
                    "id": "PRRT_2",
                    "path": "src/old.rs",
                    "line": null,
                    "side": "left",
                    "isResolved": true,
                    "isOutdated": true,
                    "comments": [],
                }],
                "commits": [],
            }))
        })
        .await?;

        let activity = conn.pull_request_activity(pr_ref()).await?;
        let (tag, payload) = next_seen(&mut seen).await?;
        assert_eq!(tag, "pullRequests.activity");
        assert_eq!(payload["expectedAccountId"], json!("acct-1"));
        assert_eq!(payload["number"], json!(715));
        assert_eq!(payload["allowStale"], json!(false));
        assert_eq!(activity.review_threads.len(), 2);
        let first = &activity.review_threads[0];
        assert_eq!(
            (first.id.as_str(), first.path.as_str(), first.line),
            ("PRRT_1", "src/lib.rs", Some(12))
        );
        assert_eq!(first.side, conn_contract::PullRequestDiffSide::Right);
        assert_eq!(first.comment_count, Some(3));
        assert_eq!(first.next_comments_cursor.as_deref(), Some("cur-1"));
        assert_eq!(first.can_resolve, Some(true));
        assert_eq!(first.comments[0].body, "Why?");
        let second = &activity.review_threads[1];
        assert!(second.is_outdated && second.is_resolved && second.line.is_none());
        assert_eq!(second.can_resolve, None);

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn pull_request_thread_comments_sends_cursor() -> Result<(), Box<dyn std::error::Error>> {
        let (conn, mut seen, server) = pull_request_conn_server(|_, _| {
            Exit::success(json!({
                "comments": [{
                    "id": "c4",
                    "author": null,
                    "body": "Later",
                    "createdAt": "2026-12-02T00:00:00Z",
                    "url": null,
                }],
                "nextCursor": null,
            }))
        })
        .await?;
        let input = |cursor: &str| conn_contract::PullRequestThreadCommentsInput {
            project_id: "p1".to_owned(),
            host: Some("github.com".to_owned()),
            expected_account_id: Some("acct-1".to_owned()),
            allow_stale: Some(false),
            repository: "nckrtl/conn".to_owned(),
            number: 715,
            thread_id: "PRRT_1".to_owned(),
            cursor: cursor.to_owned(),
        };

        let error = conn
            .pull_request_thread_comments(input(" "))
            .await
            .expect_err("a blank cursor is refused");
        assert!(is_refusal(&error), "{error:?}");

        let page = conn.pull_request_thread_comments(input("cur-1")).await?;
        let (tag, payload) = next_seen(&mut seen).await?;
        assert_eq!(tag, "pullRequests.threadComments");
        assert_eq!(payload["cursor"], json!("cur-1"));
        assert_eq!(payload["threadId"], json!("PRRT_1"));
        assert_eq!(payload["expectedAccountId"], json!("acct-1"));
        assert_eq!(page.comments.len(), 1);
        assert_eq!(page.next_cursor, None);
        assert!(seen.try_recv().is_err(), "the refused page sent nothing");

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn pull_request_reply_to_thread_disallows_stale_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let (conn, mut seen, server) = pull_request_conn_server(|_, payload| {
            if payload["body"] == json!("denied") {
                Exit::fail(json!({
                    "_tag": "EnvironmentAuthorizationError",
                    "message": "This connection may not change source control.",
                    "requiredScope": "source-control:write",
                }))
            } else {
                Exit::success(Value::Null)
            }
        })
        .await?;
        let input =
            |account: Option<&str>, body: &str| conn_contract::PullRequestThreadReplyInput {
                project_id: "p1".to_owned(),
                host: Some("github.com".to_owned()),
                expected_account_id: account.map(str::to_owned),
                // The caller's value is never trusted: the write always goes out fresh.
                allow_stale: Some(true),
                repository: "nckrtl/conn".to_owned(),
                number: 715,
                thread_id: "PRRT_1".to_owned(),
                body: body.to_owned(),
            };

        for refused in [
            input(None, "Fixed."),
            input(Some(""), "Fixed."),
            input(Some("acct-1"), "  "),
        ] {
            let error = conn
                .pull_request_reply_to_thread(refused)
                .await
                .expect_err("an unbound or empty reply is refused");
            assert!(is_refusal(&error), "{error:?}");
        }

        conn.pull_request_reply_to_thread(input(Some("acct-1"), "Fixed."))
            .await?;
        let (tag, payload) = next_seen(&mut seen).await?;
        assert_eq!(tag, "pullRequests.replyToThread");
        assert_eq!(payload["allowStale"], json!(false));
        assert_eq!(payload["expectedAccountId"], json!("acct-1"));
        assert_eq!(payload["threadId"], json!("PRRT_1"));
        assert_eq!(payload["body"], json!("Fixed."));
        assert!(seen.try_recv().is_err(), "the refused replies sent nothing");

        let denied = conn
            .pull_request_reply_to_thread(input(Some("acct-1"), "denied"))
            .await
            .expect_err("a missing scope fails");
        assert!(
            matches!(&denied, ClientError::Rpc(v) if v[0]["error"]["requiredScope"] == "source-control:write"),
            "{denied:?}"
        );

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn pull_request_set_thread_resolution_disallows_stale_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let (conn, mut seen, server) =
            pull_request_conn_server(|_, _| Exit::success(Value::Null)).await?;
        let input = |account: Option<&str>, thread: &str, resolved: bool| {
            conn_contract::PullRequestThreadResolutionInput {
                project_id: "p1".to_owned(),
                host: Some("github.com".to_owned()),
                expected_account_id: account.map(str::to_owned),
                allow_stale: None,
                repository: "nckrtl/conn".to_owned(),
                number: 715,
                thread_id: thread.to_owned(),
                resolved,
            }
        };

        for refused in [input(None, "PRRT_1", true), input(Some("acct-1"), "", true)] {
            let error = conn
                .pull_request_set_thread_resolution(refused)
                .await
                .expect_err("an unbound change is refused");
            assert!(is_refusal(&error), "{error:?}");
        }

        for resolved in [true, false] {
            conn.pull_request_set_thread_resolution(input(Some("acct-1"), "PRRT_1", resolved))
                .await?;
            let (tag, payload) = next_seen(&mut seen).await?;
            assert_eq!(tag, "pullRequests.setThreadResolution");
            assert_eq!(payload["allowStale"], json!(false));
            assert_eq!(payload["expectedAccountId"], json!("acct-1"));
            assert_eq!(payload["resolved"], json!(resolved));
        }
        assert!(seen.try_recv().is_err());

        conn.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        Ok(())
    }
}

/// `expectedHeadSha` on definition lookups, against a local server that records each body.
#[cfg(test)]
mod definition_tests {
    use super::*;
    use conn_contract::source::{
        DefinitionQuery, DefinitionRequest, DefinitionTarget, SourceLines,
    };

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const TARGETS: &str = r#"[{"path":"app/Models/User.php","startLine":3,"endLine":9}]"#;

    /// Answers every call with `200` and `body`; returns its address and each request's
    /// path and JSON body.
    async fn fixture(
        body: String,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let (head_end, length) = loop {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break (None, 0),
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                    if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (Some(end + 4), length);
                    }
                };
                let Some(start) = head_end else { continue };
                while buffer.len() < start + length {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&buffer[..start]).into_owned();
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                let json = serde_json::from_slice(&buffer[start..]).unwrap_or_default();
                log.lock().expect("log").push((path, json));
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (address, seen)
    }

    fn connection(address: std::net::SocketAddr) -> Connection {
        let config = ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{address}/")).expect("base"),
            credential: Credential::Bearer("synthetic-conn-server-bearer".to_owned()),
        };
        Connection::start(config, &tokio::runtime::Handle::current()).0
    }

    fn request(expected_head_sha: Option<&str>) -> DefinitionRequest {
        DefinitionRequest {
            thread_id: "thread-1".to_owned(),
            query: DefinitionQuery {
                path: "app/Http/Controller.php".to_owned(),
                line: 12,
                column: 7,
                expected_line: Some("    User::find($id);".to_owned()),
            },
            expected_head_sha: expected_head_sha.map(str::to_owned),
        }
    }

    fn user_target() -> Vec<DefinitionTarget> {
        vec![DefinitionTarget {
            path: "app/Models/User.php".to_owned(),
            lines: SourceLines {
                start_line: 3,
                end_line: 9,
            },
        }]
    }

    /// Both lookups forward `expectedHeadSha` in the body, beside `expectedLine`, and keep
    /// the targets when Conn Server attests that exact `HEAD` (hex case aside).
    #[tokio::test]
    async fn a_verified_head_keeps_the_targets_and_the_sha_is_forwarded() {
        let body = format!(
            r#"{{"targets":{TARGETS},"verifiedHeadSha":"{}"}}"#,
            HEAD.to_ascii_uppercase()
        );
        let (address, seen) = fixture(body).await;
        let connection = connection(address);
        let all = connection
            .source_definition(request(Some(HEAD)))
            .await
            .expect("all");
        let first = connection
            .first_source_definition(request(Some(HEAD)), false)
            .await
            .expect("first");
        let hover = connection
            .first_source_definition(request(Some(HEAD)), true)
            .await
            .expect("hover");
        assert_eq!(all, user_target());
        assert_eq!(first, user_target());
        assert_eq!(hover, user_target());
        let seen = seen.lock().expect("log").clone();
        let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/api/files/definition",
                "/api/files/definition?mode=first",
                "/api/files/definition?mode=hover"
            ]
        );
        for (_, json) in &seen {
            assert_eq!(json["expectedHeadSha"], HEAD);
            assert_eq!(json["expectedLine"], "    User::find($id);");
            assert_eq!(json["threadId"], "thread-1");
            assert_eq!(json["column"], 7);
        }
    }

    /// An older Conn Server ignores `expectedHeadSha` and answers the bare list: unverified, so
    /// no targets. So are an answer without `verifiedHeadSha` and one for another commit.
    #[tokio::test]
    async fn an_unattested_or_mismatched_answer_gives_no_targets() {
        let other = "f".repeat(40);
        for (case, body) in [
            ("older Conn Server", TARGETS.to_owned()),
            ("no verifiedHeadSha", format!(r#"{{"targets":{TARGETS}}}"#)),
            (
                "null verifiedHeadSha",
                format!(r#"{{"targets":{TARGETS},"verifiedHeadSha":null}}"#),
            ),
            (
                "other commit",
                format!(r#"{{"targets":{TARGETS},"verifiedHeadSha":"{other}"}}"#),
            ),
            ("refused", r#"{"targets":[]}"#.to_owned()),
        ] {
            let (address, _) = fixture(body).await;
            let connection = connection(address);
            for hover in [false, true] {
                let targets = connection
                    .first_source_definition(request(Some(HEAD)), hover)
                    .await
                    .expect(case);
                assert!(targets.is_empty(), "{case} hover={hover}: {targets:?}");
            }
            let targets = connection
                .source_definition(request(Some(HEAD)))
                .await
                .expect(case);
            assert!(targets.is_empty(), "{case}: {targets:?}");
        }
    }

    /// Without `expectedHeadSha` the body omits the field and the bare list decodes as
    /// before.
    #[tokio::test]
    async fn an_omitted_expected_head_stays_compatible() {
        let (address, seen) = fixture(TARGETS.to_owned()).await;
        let connection = connection(address);
        let targets = connection
            .first_source_definition(request(None), false)
            .await
            .expect("first");
        assert_eq!(targets, user_target());
        let seen = seen.lock().expect("log").clone();
        let (_, json) = seen.first().expect("one call");
        assert!(json.get("expectedHeadSha").is_none(), "{json}");
        assert_eq!(json["expectedLine"], "    User::find($id);");
    }
}
