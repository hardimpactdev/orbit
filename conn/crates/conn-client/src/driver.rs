use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use conn_contract::{
    AnnotationList, AnnotationProjectInput, OrchestrationV2ShellStreamItem,
    OrchestrationV2SubscribeShellInput, OrchestrationV2SubscribeThreadInput,
    OrchestrationV2ThreadStreamItem, ServerConfigStreamEvent, SubscribeServerConfigPayload,
    source::DesktopPanelSubscription,
};
use conn_ws::{Exit, FromClient, FromServer, Request, RequestId, frame_parts};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, warn};
use yawc::close::CloseCode;
use yawc::{Frame, OpCode, WebSocketError};

use crate::auth::{TokenExchangeError, exchange_pairing_code};
use crate::quic::{QuicConnectError, QuicSender, QuicTransport, quic_env_override};
use crate::wire::{
    Backoff, IncomingServerFrame, MAX_JOINED_MESSAGE_BYTES, build_ws_url,
    decode_server_message_raw, decode_thread_stream_item, encode_client_frame,
    extract_shell_sequence, extract_thread_sequence,
};
use crate::wire_v3::{
    build_ws_v3_url, decode_server_frame_v3, encode_client_frame_v3, from_client_to_v3,
    live_frame_to_thread_item, proto_v3_env_override,
};
use crate::{
    ClientError, ClientEvent, ConnectionStatus, Credential, ProtocolPreference, ServerConfig,
    StreamId, TransportKind, transport_to_u8,
};

const TAG_SUBSCRIBE_SHELL: &str = "orchestration.subscribeShell";
const TAG_SUBSCRIBE_THREAD: &str = "orchestration.subscribeThread";
const TAG_PANELS_REQUESTS: &str = "panels.requests";
const TAG_ANNOTATIONS_SUBSCRIBE: &str = "annotations.subscribe";
const TAG_SUBSCRIBE_SERVER_CONFIG: &str = "subscribeServerConfig";
const TAG_DISPATCH_COMMAND: &str = "orchestration.dispatchCommand";
const PING_INTERVAL: Duration = if cfg!(target_os = "ios") {
    Duration::from_secs(45)
} else {
    Duration::from_secs(5)
};
/// Store-owned background threads that may open (catch up) at once. The open thread (rank 0)
/// never waits; the others queue by rank, so the visible state comes first and twenty threads
/// do not compete for one socket and one server store at the same time.
const BACKGROUND_OPENINGS: usize = 2;
const MAX_MISSED_PONGS: u8 = 2;
/// How long the TCP connect plus WebSocket upgrade may take before the attempt counts as failed.
/// Without it, a server that accepts the socket but never answers the upgrade (a restarting
/// server behind a TCP forward) holds the driver forever, and every queued call with it.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// Head start given to QUIC before concurrently racing a binary WS v3 handshake.
/// Healthy LAN/WireGuard QUIC settles well within 250 ms without opening a TCP socket;
/// blackholed UDP falls over to WS v3 at 250 ms instead of stalling for seconds.
const QUIC_HEAD_START: Duration = Duration::from_millis(250);
/// Maximum duration a QUIC connect attempt may spend before failing as a transport error.
const QUIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to skip QUIC after a transport-level UDP failure on the same endpoint descriptor.
/// Cleared immediately on explicit reconnect or wake/foreground/path-change probe.
const UDP_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);
/// Only never-connected background dials on iOS may wait longer than this.
const ACTIVE_MAX_BACKOFF: Duration = Duration::from_secs(10);
/// Bounded liveness probe window on send, wake, foreground, or network-path changes.
/// A healthy socket answers the ping well inside 1.5 s (zero teardown); a dead/blackholed
/// socket triggers an immediate 0-backoff reconnect instead of stalling for 10-15 s.
const PROBE_DEADLINE: Duration = Duration::from_millis(1500);
/// How many sessions a retry-safe call may be sent on before it fails with the session's error.
const MAX_CALL_ATTEMPTS: u8 = 3;

/// A payload its caller can take back while the command waits in the queue.
pub(crate) type SharedPayload = Arc<std::sync::Mutex<Option<Value>>>;

/// Takes what is left in `payload`.
pub(crate) fn take_payload(payload: &SharedPayload) -> Option<Value> {
    payload
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

pub(crate) enum Command {
    SubscribeShell {
        include_idle_subagents: bool,
    },
    SubscribeServerConfig,
    SubscribeThread(String),
    /// Replaces a thread subscription with a fresh authoritative snapshot (`afterSequence: None`).
    RefreshThread(String),
    /// A thread whose rows a local store keeps: it owns the resume cursor (`wire.md`).
    SubscribeThreadFrom {
        thread_id: String,
        after: Option<i64>,
        priority: u32,
        generation: u64,
    },
    /// Re-ranks a store-owned thread without asking for its stream again.
    RankThread {
        thread_id: String,
        priority: u32,
    },
    /// The store committed this thread's rows through `after`: resume from there.
    SetThreadCursor {
        thread_id: String,
        after: i64,
    },
    UnsubscribeThread(String),
    SubscribePanelRequests(DesktopPanelSubscription),
    UnsubscribePanelRequests,
    SubscribeAnnotations(String),
    UnsubscribeAnnotations(String),
    Call {
        tag: String,
        payload: Value,
        reply: oneshot::Sender<Result<Value, ClientError>>,
    },
    StartStream {
        stream_id: StreamId,
        tag: String,
        payload: Value,
        tx: mpsc::Sender<Value>,
    },
    CancelStream(StreamId),
    /// A stream of the session `session` only: refused on any other, never sent again, and
    /// `exit` hears how it ended. Without an answer to `exit`, the session was lost. Its caller
    /// takes `payload` back when it gives up, and then nothing is sent.
    StartSessionStream {
        session: u64,
        stream_id: StreamId,
        tag: String,
        payload: SharedPayload,
        tx: mpsc::Sender<Value>,
        exit: oneshot::Sender<Result<(), ClientError>>,
    },
    /// A call about the stream `stream_id`, for the session that carries it. Without that
    /// stream there is nothing to do: it answers `null` at once and sends nothing.
    CallOnStream {
        stream_id: StreamId,
        tag: String,
        payload: Value,
        reply: oneshot::Sender<Result<Value, ClientError>>,
    },
    /// Bounded liveness probe (wake, iOS foreground, network path change).
    /// When online: optionally rebinds QUIC onto a fresh ephemeral UDP socket, sends one
    /// coalesced Ping, and forces an immediate 0-backoff reconnect only if no server frame
    /// arrives within [`PROBE_DEADLINE`]. When in backoff: resets backoff and retries now.
    Probe {
        rebind_quic: bool,
    },
    Pause(oneshot::Sender<()>),
    Resume,
    Reconnect,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UdpNegativeHint {
    url: String,
    quic_port: u16,
    cert_sha256: String,
    expires_at: std::time::Instant,
}

impl UdpNegativeHint {
    fn new(base_url: &url::Url, info: &conn_proto::QuicEndpointInfo) -> Self {
        Self {
            url: base_url.as_str().to_owned(),
            quic_port: info.port,
            cert_sha256: info.cert_sha256.clone(),
            expires_at: std::time::Instant::now() + UDP_NEGATIVE_CACHE_TTL,
        }
    }

    fn matches(&self, base_url: &url::Url, info: &conn_proto::QuicEndpointInfo) -> bool {
        self.url == base_url.as_str()
            && self.quic_port == info.port
            && self.cert_sha256 == info.cert_sha256
            && std::time::Instant::now() < self.expires_at
    }
}

struct ThreadSubState {
    after_sequence: Option<i64>,
    request_id: Option<RequestId>,
    /// When the current `subscribeThread` request went out (for `CONN_GPUI_PERF_LOG`).
    subscribed_at: Option<std::time::Instant>,
    /// Order of the last subscribe or refresh asked for this thread. A new session resubscribes
    /// the most recent first, so the thread the user just opened does not wait behind hundreds of
    /// background cache streams.
    touched: u64,
    /// A local store owns `after_sequence` (it moves only after the store commits) and the
    /// stream opens with `changesAfterSequence`.
    store_owned: bool,
    /// Lower goes first when a new session subscribes again; ties go most recent first.
    priority: u32,
    /// A store-owned thread whose subscribe went out and whose `synchronized` has not come
    /// yet. A background one holds one of the [`BACKGROUND_OPENINGS`] slots; the open thread
    /// holds them all.
    opening: bool,
    /// Its subscribe should go out but has not: new, re-requested, or the session restarted.
    /// A stream the server ended stays out until something asks for it again.
    waiting: bool,
    /// Subscription generation assigned by the store (`subscribe_thread_from`), stamped onto
    /// every `ClientEvent` emitted by this stream so stale in-flight items are ignored.
    generation: Option<u64>,
    /// Plain (`!store_owned`) stream only: set when a stream chunk failed to decode, freezing
    /// cursor advancement on subsequent events and forcing the next subscribe/reconnect to
    /// request a fresh authoritative snapshot. Store-owned streams manage their own cursor.
    stale: bool,
}

impl ThreadSubState {
    const fn new(after_sequence: Option<i64>, touched: u64) -> Self {
        Self {
            after_sequence,
            request_id: None,
            subscribed_at: None,
            touched,
            store_owned: false,
            priority: u32::MAX,
            opening: false,
            waiting: true,
            generation: None,
            stale: false,
        }
    }
}

enum ActiveStream {
    Shell,
    ServerConfig,
    Thread {
        thread_id: String,
        generation: Option<u64>,
    },
    PanelRequests,
    Annotations(String),
    Generic {
        stream_id: StreamId,
        tx: mpsc::Sender<Value>,
        exit: Option<oneshot::Sender<Result<(), ClientError>>>,
    },
}

struct PendingCall {
    tag: String,
    payload: Value,
    reply: oneshot::Sender<Result<Value, ClientError>>,
    /// Sessions this call was already sent on without an answer.
    attempts: u8,
}

impl PendingCall {
    /// Whether sending this call again after a lost session cannot do its work twice.
    /// `dispatchCommand` is deduplicated by `commandId` on the server: a repeat with the same
    /// `commandId` returns the first receipt.
    fn retry_safe(&self) -> bool {
        self.tag == TAG_DISPATCH_COMMAND
            && self
                .payload
                .get("commandId")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
    }
}

struct PendingStream {
    stream_id: StreamId,
    tag: String,
    payload: Value,
    tx: mpsc::Sender<Value>,
}

struct DriverState {
    config: ServerConfig,
    shared_bearer: Arc<RwLock<Option<String>>>,
    http: reqwest::Client,
    backoff: Backoff,
    ever_connected: bool,
    next_request_id: i64,
    shell_subscribed: bool,
    include_idle_subagents: bool,
    shell_after_sequence: Option<i64>,
    shell_request_id: Option<RequestId>,
    server_config_subscribed: bool,
    server_config_request_id: Option<RequestId>,
    thread_subs: HashMap<String, ThreadSubState>,
    /// An opening slot freed: send the subscribes that wait for one.
    admit_due: bool,
    /// Last observed stream sequence per thread, preserved across `UnsubscribeThread` ->
    /// `SubscribeThread` so switching back replays deltas instead of re-downloading a snapshot.
    thread_last_sequences: HashMap<String, i64>,
    panel_subscription: Option<DesktopPanelSubscription>,
    panel_request_id: Option<RequestId>,
    annotation_subs: HashMap<String, Option<RequestId>>,
    pending_calls: Vec<PendingCall>,
    pending_streams: Vec<PendingStream>,
    in_flight_unary: HashMap<RequestId, PendingCall>,
    /// Source of [`ThreadSubState::touched`].
    touch_counter: u64,
    in_flight_streams: HashMap<RequestId, ActiveStream>,
    generic_stream_ids: HashMap<StreamId, RequestId>,
    udp_negative_hint: Option<UdpNegativeHint>,
    /// The session that just ended was closed by the server with `1008 access revoked`
    /// ([`is_access_revoked_close`], [`quic_close_outcome`]). Taken by the reconnect loop after each
    /// session.
    access_revoked: bool,
    paused: bool,
    closed: bool,
    /// The session that is up, as [`Guards::session`] tells it; 0 for none.
    session: u64,
}

impl DriverState {
    fn new(
        config: ServerConfig,
        shared_bearer: Arc<RwLock<Option<String>>>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            config,
            shared_bearer,
            http,
            backoff: Backoff::new(),
            ever_connected: false,
            next_request_id: 1,
            shell_subscribed: false,
            include_idle_subagents: false,
            shell_after_sequence: None,
            shell_request_id: None,
            server_config_subscribed: false,
            server_config_request_id: None,
            thread_subs: HashMap::new(),
            admit_due: false,
            thread_last_sequences: HashMap::new(),
            panel_subscription: None,
            panel_request_id: None,
            annotation_subs: HashMap::new(),
            pending_calls: Vec::new(),
            pending_streams: Vec::new(),
            in_flight_unary: HashMap::new(),
            touch_counter: 0,
            in_flight_streams: HashMap::new(),
            generic_stream_ids: HashMap::new(),
            udp_negative_hint: None,
            access_revoked: false,
            paused: false,
            closed: false,
            session: 0,
        }
    }

    fn connected(&mut self) {
        self.ever_connected = true;
        self.backoff.reset();
    }

    fn has_open_thread(&self) -> bool {
        self.thread_subs.values().any(|sub| sub.priority == 0)
    }

    fn next_backoff(&mut self, mobile: bool) -> (u32, Duration) {
        // Only a background dial that has never worked can wait minutes between retries.
        let ceiling = if mobile && !self.ever_connected && !self.has_open_thread() {
            Duration::from_secs(300)
        } else {
            ACTIVE_MAX_BACKOFF
        };
        self.backoff.next_delay(ceiling, mobile)
    }

    fn next_touch(&mut self) -> u64 {
        self.touch_counter = self.touch_counter.wrapping_add(1);
        self.touch_counter
    }

    /// Marks `thread_id` as just asked for, adding it (with its kept cursor) when it is new.
    /// Returns whether the thread was new.
    fn touch_thread(&mut self, thread_id: &str) -> bool {
        let touched = self.next_touch();
        if let Some(sub) = self.thread_subs.get_mut(thread_id) {
            sub.touched = touched;
            return false;
        }
        let last_seq = self.thread_last_sequences.get(thread_id).copied();
        self.thread_subs
            .insert(thread_id.to_owned(), ThreadSubState::new(last_seq, touched));
        true
    }

    /// Thread subscriptions in the order a new session sends them: the most recently asked for
    /// first.
    fn thread_ids_by_recency(&self) -> Vec<String> {
        let mut ids: Vec<(&String, (u32, u64))> = self
            .thread_subs
            .iter()
            .map(|(id, sub)| (id, (sub.priority, sub.touched)))
            .collect();
        // A store's rank first (the open thread is 0), then the most recently asked for.
        ids.sort_by(|a, b| {
            (a.1.0, std::cmp::Reverse(a.1.1), a.0).cmp(&(b.1.0, std::cmp::Reverse(b.1.1), b.0))
        });
        ids.into_iter().map(|(id, _)| id.clone()).collect()
    }

    /// After a session ends: calls that are safe to send again wait for the next session (in
    /// the order they were first sent); every other call fails with `reason`, because the server
    /// may have done its work already.
    fn requeue_or_fail_in_flight_calls(&mut self, reason: &str) {
        let mut in_flight: Vec<(RequestId, PendingCall)> = self.in_flight_unary.drain().collect();
        in_flight.sort_by_key(|(id, _)| match id {
            RequestId::Number(n) => *n,
            RequestId::String(_) => i64::MAX,
        });
        let mut retry = Vec::new();
        for (_, mut call) in in_flight {
            call.attempts = call.attempts.saturating_add(1);
            if call.retry_safe() && call.attempts < MAX_CALL_ATTEMPTS && !call.reply.is_closed() {
                retry.push(call);
            } else {
                let _ = call
                    .reply
                    .send(Err(ClientError::Connection(reason.to_owned())));
            }
        }
        // Retried calls go before calls queued while the session was down.
        retry.append(&mut self.pending_calls);
        self.pending_calls = retry;
    }

    fn alloc_request_id(&mut self) -> RequestId {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        RequestId::Number(id)
    }

    fn fail_all_calls(&mut self, make_err: impl Fn() -> ClientError) {
        for (_, call) in self.in_flight_unary.drain() {
            let _ = call.reply.send(Err(make_err()));
        }
        for pending in self.pending_calls.drain(..) {
            let _ = pending.reply.send(Err(make_err()));
        }
    }

    fn clear_active_streams(&mut self) {
        self.in_flight_streams.clear();
        self.generic_stream_ids.clear();
        self.shell_request_id = None;
        self.server_config_request_id = None;
        self.panel_request_id = None;
        for sub in self.thread_subs.values_mut() {
            sub.request_id = None;
            sub.opening = false;
            sub.waiting = true;
        }
        for req_id in self.annotation_subs.values_mut() {
            *req_id = None;
        }
    }

    /// Adds, re-ranks, or replaces a store-owned subscription. Returns `(needs_send, replaced)`
    /// where `needs_send` is true when a subscribe request should go out on the wire and
    /// `replaced` holds the old in-flight `RequestId` to interrupt when a new generation
    /// supersedes a live stream.
    fn subscribe_from(
        &mut self,
        thread_id: String,
        after: Option<i64>,
        priority: u32,
        generation: u64,
    ) -> (bool, Option<RequestId>) {
        let touched = self.next_touch();
        match self.thread_subs.get_mut(&thread_id) {
            Some(sub) if sub.store_owned => {
                sub.after_sequence = after;
                sub.priority = priority;
                sub.touched = touched;
                if sub.request_id.is_none() {
                    sub.generation = Some(generation);
                    sub.waiting = true;
                    return (true, None);
                }
                if sub.generation != Some(generation) {
                    let replaced = sub.request_id.take();
                    if let Some(ref request_id) = replaced {
                        self.in_flight_streams.remove(request_id);
                    }
                    if std::mem::take(&mut sub.opening) {
                        self.admit_due = true;
                    }
                    sub.generation = Some(generation);
                    sub.waiting = true;
                    return (true, replaced);
                }
                (sub.waiting, None)
            }
            _ => {
                // The store's cursor is the only one: never a sequence remembered from before.
                self.thread_last_sequences.remove(&thread_id);
                let replaced = self
                    .thread_subs
                    .remove(&thread_id)
                    .and_then(|old| old.request_id);
                if let Some(ref request_id) = replaced {
                    self.in_flight_streams.remove(request_id);
                }
                let mut sub = ThreadSubState::new(after, touched);
                sub.store_owned = true;
                sub.priority = priority;
                sub.generation = Some(generation);
                self.thread_subs.insert(thread_id, sub);
                (true, replaced)
            }
        }
    }

    /// Re-ranks a store-owned thread. A stream the server ended stays out: a new rank is not
    /// a request.
    fn rank(&mut self, thread_id: &str, priority: u32) {
        if let Some(sub) = self
            .thread_subs
            .get_mut(thread_id)
            .filter(|s| s.store_owned)
        {
            sub.priority = priority;
        }
    }

    /// Whether `thread_id`'s subscribe may go out now: always, except a store-owned background
    /// thread while the open thread (rank 0) is still catching up or [`BACKGROUND_OPENINGS`]
    /// others are.
    fn may_open(&self, thread_id: &str) -> bool {
        let background = |sub: &ThreadSubState| sub.store_owned && sub.priority > 0;
        match self.thread_subs.get(thread_id) {
            Some(sub) if background(sub) => {
                let opening = self.thread_subs.values().filter(|sub| sub.opening);
                let mut slots = 0;
                for sub in opening {
                    if !background(sub) {
                        return false;
                    }
                    slots += 1;
                }
                slots < BACKGROUND_OPENINGS
            }
            _ => true,
        }
    }

    /// Frees `thread_id`'s opening slot: its `synchronized` came, or its stream ended.
    fn opened(&mut self, thread_id: &str) {
        if let Some(sub) = self.thread_subs.get_mut(thread_id)
            && std::mem::take(&mut sub.opening)
        {
            self.admit_due = true;
        }
    }

    fn set_cursor(&mut self, thread_id: &str, after: i64) {
        if let Some(sub) = self
            .thread_subs
            .get_mut(thread_id)
            .filter(|s| s.store_owned)
        {
            // Exactly what the store committed, in commit order: a replacement window (say after
            // a server restore) can move it down, and a reconnect must resume from there.
            sub.after_sequence = Some(after);
        }
    }

    /// Clears any remembered cursor for `thread_id` and marks it ready to request a fresh
    /// authoritative snapshot, returning any live stream request id to interrupt.
    fn refresh_thread(&mut self, thread_id: &str) -> Option<RequestId> {
        let touched = self.next_touch();
        self.thread_last_sequences.remove(thread_id);
        if let Some(sub) = self.thread_subs.get_mut(thread_id) {
            let replaced = sub.request_id.take();
            if let Some(ref request_id) = replaced {
                self.in_flight_streams.remove(request_id);
            }
            if std::mem::take(&mut sub.opening) {
                self.admit_due = true;
            }
            sub.after_sequence = None;
            sub.stale = false;
            sub.touched = touched;
            sub.waiting = true;
            return replaced;
        }
        self.thread_subs
            .insert(thread_id.to_owned(), ThreadSubState::new(None, touched));
        None
    }

    fn handle_offline_command(&mut self, cmd: Command) {
        match cmd {
            Command::SubscribeShell {
                include_idle_subagents,
            } => {
                self.include_idle_subagents = include_idle_subagents;
                self.shell_subscribed = true;
            }
            Command::SubscribeServerConfig => {
                self.server_config_subscribed = true;
            }
            Command::SubscribeThread(thread_id) => {
                self.touch_thread(&thread_id);
            }
            Command::RefreshThread(thread_id) => {
                let _ = self.refresh_thread(&thread_id);
            }
            Command::SubscribeThreadFrom {
                thread_id,
                after,
                priority,
                generation,
            } => {
                let _ = self.subscribe_from(thread_id, after, priority, generation);
            }
            Command::SetThreadCursor { thread_id, after } => {
                self.set_cursor(&thread_id, after);
            }
            Command::RankThread {
                thread_id,
                priority,
            } => self.rank(&thread_id, priority),
            Command::UnsubscribeThread(thread_id) => {
                if let Some(sub) = self.thread_subs.remove(&thread_id)
                    && !sub.store_owned
                {
                    if sub.stale {
                        self.thread_last_sequences.remove(&thread_id);
                    } else if let Some(seq) = sub.after_sequence {
                        self.thread_last_sequences.insert(thread_id, seq);
                    }
                }
            }
            Command::SubscribePanelRequests(subscription) => {
                self.panel_subscription = Some(subscription);
            }
            Command::UnsubscribePanelRequests => {
                self.panel_subscription = None;
            }
            Command::SubscribeAnnotations(project_id) => {
                self.annotation_subs.entry(project_id).or_insert(None);
            }
            Command::UnsubscribeAnnotations(project_id) => {
                self.annotation_subs.remove(&project_id);
            }
            Command::Call {
                tag,
                payload,
                reply,
            } => {
                self.pending_calls.push(PendingCall {
                    tag,
                    payload,
                    reply,
                    attempts: 0,
                });
            }
            Command::StartStream {
                stream_id,
                tag,
                payload,
                tx,
            } => {
                self.pending_streams.push(PendingStream {
                    stream_id,
                    tag,
                    payload,
                    tx,
                });
            }
            Command::CancelStream(stream_id) => {
                self.pending_streams.retain(|s| s.stream_id != stream_id);
            }
            Command::StartSessionStream { exit, .. } => {
                let _ = exit.send(Err(ClientError::Connection("not connected".to_owned())));
            }
            Command::CallOnStream { reply, .. } => {
                let _ = reply.send(Ok(Value::Null));
            }
            Command::Pause(done) => {
                self.paused = true;
                let _ = done.send(());
            }
            Command::Resume => {
                self.paused = false;
                self.udp_negative_hint = None;
                self.backoff.reset();
            }
            Command::Probe { .. } => {
                self.udp_negative_hint = None;
                self.backoff.reset();
            }
            Command::Reconnect => {
                self.udp_negative_hint = None;
                self.backoff.reset();
            }
            Command::Close => {
                self.closed = true;
            }
        }
    }
}

/// Checks the driver makes around the WebSocket handshake ([`crate::StartOptions`]).
pub(crate) struct Guards {
    /// On a 401 or 403 handshake, stop with [`ConnectionStatus::Failed`] instead of retrying.
    pub(crate) stop_on_auth_rejection: bool,
    /// Set on every such refusal; read through [`crate::Connection::auth_rejected`].
    pub(crate) auth_seen: Arc<AtomicBool>,
    /// Set whenever a QUIC cert-pin check fails (never silently downgraded to WS).
    pub(crate) trust_rejected: Arc<AtomicBool>,
    /// Before each handshake, the server's descriptor must name this environment, or the
    /// bearer is never sent. Shared, so it can be set once the environment is learned.
    pub(crate) expected_environment: Arc<std::sync::Mutex<Option<String>>>,
    /// The environment a server named instead; read through
    /// [`crate::Connection::identity_mismatch`].
    pub(crate) mismatch: Arc<std::sync::Mutex<Option<String>>>,
    /// Wire protocol / transport preference.
    pub(crate) protocol: ProtocolPreference,
    /// Active transport updated on each successful connect.
    pub(crate) active_transport: Arc<AtomicU8>,
    /// The session that is up, by a number of its own, or 0 while there is none: before the
    /// first handshake is through, and from a session's end to the next one.
    pub(crate) session: watch::Sender<u64>,
}

impl Guards {
    fn begin_session(&self, state: &mut DriverState) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        state.session = NEXT.fetch_add(1, Ordering::Relaxed);
        self.session.send_replace(state.session);
    }

    /// The session is over and its streams are cleared.
    fn end_session(&self, state: &mut DriverState) {
        state.session = 0;
        self.session.send_replace(0);
    }
}

/// The message [`ConnectionStatus::Failed`] carries after an auth rejection.
pub const AUTH_REJECTED_MESSAGE: &str = "The server rejected this device's sign-in.";

/// The message [`ConnectionStatus::Failed`] carries when another environment answers.
pub(crate) const IDENTITY_CHANGED_MESSAGE: &str =
    "Another environment answers at this server's address.";

/// Environment metadata discovered from `/.well-known/conn/environment`.
#[derive(Debug, Clone)]
pub(crate) struct EnvironmentDiscovery {
    pub(crate) environment_id: String,
    pub(crate) binary_protocol_version: Option<u32>,
    pub(crate) quic: Option<conn_proto::QuicEndpointInfo>,
}

/// Reads the server's environment descriptor (`/.well-known/conn/environment`), without credentials.
/// `None` when the server can't be reached or doesn't say.
pub(crate) async fn fetch_environment_discovery(base: &url::Url) -> Option<EnvironmentDiscovery> {
    let url = base.join(".well-known/conn/environment").ok()?;
    // No redirects: the answer must come from this host, not one it points to.
    static HTTP: std::sync::LazyLock<Result<reqwest::Client, reqwest::Error>> =
        std::sync::LazyLock::new(|| {
            let mut builder =
                reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
            if cfg!(target_os = "ios") {
                builder = builder.pool_idle_timeout(Duration::from_secs(2));
            }
            builder.build()
        });
    let http = HTTP.as_ref().ok()?;
    let response = http
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    let body: Value = response.json().await.ok()?;
    let environment_id = body.get("environmentId")?.as_str()?.to_owned();
    let binary_protocol_version = body
        .get("binaryProtocolVersion")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let quic = body
        .get("quic")
        .and_then(|v| serde_json::from_value::<conn_proto::QuicEndpointInfo>(v.clone()).ok());
    Some(EnvironmentDiscovery {
        environment_id,
        binary_protocol_version,
        quic,
    })
}

fn should_try_quic(
    preference: ProtocolPreference,
    discovery: Option<&EnvironmentDiscovery>,
) -> bool {
    if quic_env_override() == Some(false) {
        return false;
    }
    if discovery.is_none_or(|d| d.quic.is_none()) {
        return false;
    }
    match preference {
        ProtocolPreference::JsonWsV2 | ProtocolPreference::BinaryWsV3 => false,
        ProtocolPreference::QuicThenBinaryWsV3 | ProtocolPreference::Auto => true,
    }
}

fn should_try_binary_ws_v3(
    preference: ProtocolPreference,
    discovery: Option<&EnvironmentDiscovery>,
) -> bool {
    match preference {
        ProtocolPreference::JsonWsV2 => false,
        ProtocolPreference::BinaryWsV3 | ProtocolPreference::QuicThenBinaryWsV3 => true,
        ProtocolPreference::Auto => match proto_v3_env_override() {
            Some(explicit) => explicit,
            None => discovery
                .and_then(|d| d.binary_protocol_version)
                .is_some_and(|v| v >= conn_proto::PROTOCOL_VERSION_V3),
        },
    }
}

fn is_protocol_upgrade_required(err: &WebSocketError) -> bool {
    matches!(err, WebSocketError::InvalidStatusCode(426))
}

fn is_auth_rejection(err: &WebSocketError) -> bool {
    matches!(err, WebSocketError::InvalidStatusCode(401 | 403))
}

/// The reason Conn Server gives with close `1008` when it withdraws a live session's access.
const ACCESS_REVOKED_REASON: &str = "access revoked";

/// Whether `frame` is Conn Server's `1008 access revoked` close. Any other `1008` (or another code
/// with this reason) stays an ordinary disconnect.
fn is_access_revoked_close(frame: &Frame) -> bool {
    frame.opcode() == OpCode::Close
        && frame.close_code() == Some(CloseCode::Policy)
        && frame
            .close_reason()
            .is_ok_and(|reason| reason == Some(ACCESS_REVOKED_REASON))
}

/// The server closed a live session because this device's access was withdrawn.
fn access_revoked(state: &mut DriverState) -> SessionOutcome {
    state.access_revoked = true;
    SessionOutcome::Disconnected("server withdrew access (1008 access revoked)".to_owned())
}

/// The outcome of a QUIC session that failed with `error`, after the close the server sent, if any.
/// That close can fail a write before the reader reports the end, so every failing path asks here.
fn quic_session_lost(
    state: &mut DriverState,
    quic: &QuicTransport,
    error: String,
) -> SessionOutcome {
    // Closing our side replaces the server's reason, so read it first.
    let reason = quic.close_reason();
    quic.close();
    quic_close_outcome(state, reason.as_ref(), error)
}

/// `1008 access revoked` withdraws access and `1012` reconnects at once. Every other end of the
/// connection stays an ordinary disconnect.
fn quic_close_outcome(
    state: &mut DriverState,
    reason: Option<&quinn::ConnectionError>,
    error: String,
) -> SessionOutcome {
    let Some(quinn::ConnectionError::ApplicationClosed(close)) = reason else {
        return SessionOutcome::Disconnected(error);
    };
    let is = |code: CloseCode| close.error_code == u32::from(u16::from(code)).into();
    if is(CloseCode::Policy) && close.reason == ACCESS_REVOKED_REASON.as_bytes() {
        return access_revoked(state);
    }
    if is(CloseCode::Restart) {
        debug!("conn-client quic server is restarting; reconnecting");
        state.udp_negative_hint = None;
        return SessionOutcome::ReconnectNow;
    }
    SessionOutcome::Disconnected(error)
}

/// Records a sign-in refusal (a 401/403 handshake or a `1008 access revoked` close). With
/// [`Guards::stop_on_auth_rejection`], fails every call, reports
/// [`ConnectionStatus::Failed`] with [`AUTH_REJECTED_MESSAGE`] and returns `true`: the driver
/// then ends without another attempt.
async fn auth_rejected(
    state: &mut DriverState,
    guards: &Guards,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> bool {
    guards.auth_seen.store(true, Ordering::Release);
    if !guards.stop_on_auth_rejection {
        return false;
    }
    state.fail_all_calls(|| ClientError::Auth(AUTH_REJECTED_MESSAGE.to_owned()));
    let _ = events_tx
        .send(ClientEvent::Status(ConnectionStatus::Failed(
            AUTH_REJECTED_MESSAGE.to_owned(),
        )))
        .await;
    true
}

enum RaceOutcome {
    Quic(QuicTransport),
    WsV3(WsStream),
    AuthRejected(String),
    TrustRejected(String),
    Fatal(String),
    Fallback {
        ws_v3_err: Option<WebSocketError>,
        ws_v3_timed_out: bool,
    },
}

fn ws_v3_options() -> yawc::Options {
    yawc::Options::default()
        .with_max_payload_read(MAX_JOINED_MESSAGE_BYTES)
        .with_no_delay()
        .with_compression_level(yawc::CompressionLevel::none())
}

async fn connect_ws_v3(
    ws_url: url::Url,
    ws_request: yawc::HttpRequestBuilder,
) -> Result<Result<WsStream, WebSocketError>, tokio::time::error::Elapsed> {
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        yawc::WebSocket::connect(ws_url)
            .with_options(ws_v3_options())
            .with_request(ws_request),
    )
    .await
}

fn ws_v3_result_to_race_outcome(
    res: Result<Result<WsStream, WebSocketError>, tokio::time::error::Elapsed>,
) -> RaceOutcome {
    match res {
        Ok(Ok(ws)) => RaceOutcome::WsV3(ws),
        Ok(Err(err)) if is_protocol_upgrade_required(&err) => {
            debug!(
                "conn-client server does not support binary WS v3 (426); falling back to JSON WS v2"
            );
            RaceOutcome::Fallback {
                ws_v3_err: None,
                ws_v3_timed_out: false,
            }
        }
        Ok(Err(err)) => RaceOutcome::Fallback {
            ws_v3_err: Some(err),
            ws_v3_timed_out: false,
        },
        Err(_) => {
            debug!("conn-client binary WS v3 handshake timed out after {HANDSHAKE_TIMEOUT:?}");
            RaceOutcome::Fallback {
                ws_v3_err: None,
                ws_v3_timed_out: true,
            }
        }
    }
}

/// Races cert-pinned QUIC (with a [`QUIC_HEAD_START`] head start) against a binary WS v3
/// handshake without sending any subscriptions or RPCs until a single winner is chosen.
///
/// Security invariant: [`QuicConnectError::TrustRejected`] and [`QuicConnectError::AuthRejected`]
/// NEVER downgrade to WebSocket.
async fn race_quic_and_ws_v3(
    state: &mut DriverState,
    quic_info: &conn_proto::QuicEndpointInfo,
    token: &str,
    quic_tls_cache: &mut Option<(String, Arc<rustls::ClientConfig>)>,
    try_v3: bool,
) -> RaceOutcome {
    let base_url = state.config.http_base_url.clone();
    let quic_fut = QuicTransport::connect(
        &base_url,
        quic_info,
        token,
        quic_tls_cache,
        QUIC_CONNECT_TIMEOUT,
    );
    tokio::pin!(quic_fut);

    // Phase 1: Give QUIC a short head start (or full budget when WS v3 is disabled) so healthy
    // WireGuard/LAN QUIC connections win without opening a TCP/WS socket.
    let phase1 = if try_v3 {
        let head_start = tokio::time::sleep(QUIC_HEAD_START);
        tokio::select! {
            res = &mut quic_fut => Some(res),
            () = head_start => None,
        }
    } else {
        Some(quic_fut.as_mut().await)
    };

    if let Some(quic_res) = phase1 {
        return match quic_res {
            Ok(quic) => {
                state.udp_negative_hint = None;
                RaceOutcome::Quic(quic)
            }
            Err(QuicConnectError::AuthRejected(msg)) => RaceOutcome::AuthRejected(msg),
            Err(QuicConnectError::TrustRejected(msg)) => RaceOutcome::TrustRejected(msg),
            Err(QuicConnectError::Transport(err)) => {
                debug!(
                    "conn-client quic unavailable ({err}); caching negative UDP hint and falling back to WS"
                );
                state.udp_negative_hint = Some(UdpNegativeHint::new(&base_url, quic_info));
                if !try_v3 {
                    return RaceOutcome::Fallback {
                        ws_v3_err: None,
                        ws_v3_timed_out: false,
                    };
                }
                let (ws_url, ws_request) = match build_ws_v3_request(&base_url, token) {
                    Ok(req) => req,
                    Err(err) => return RaceOutcome::Fatal(err.to_string()),
                };
                ws_v3_result_to_race_outcome(connect_ws_v3(ws_url, ws_request).await)
            }
        };
    }

    // Phase 2: QUIC did not settle within QUIC_HEAD_START; race binary WS v3 handshake
    // concurrently. Dropping the loser before returning guarantees zero duplicate subscriptions.
    let (ws_url, ws_request) = match build_ws_v3_request(&base_url, token) {
        Ok(req) => req,
        Err(err) => return RaceOutcome::Fatal(err.to_string()),
    };
    let ws_fut = connect_ws_v3(ws_url, ws_request);
    tokio::pin!(ws_fut);

    tokio::select! {
        quic_res = &mut quic_fut => match quic_res {
            Ok(quic) => {
                state.udp_negative_hint = None;
                RaceOutcome::Quic(quic)
            }
            Err(QuicConnectError::AuthRejected(msg)) => RaceOutcome::AuthRejected(msg),
            Err(QuicConnectError::TrustRejected(msg)) => RaceOutcome::TrustRejected(msg),
            Err(QuicConnectError::Transport(err)) => {
                debug!(
                    "conn-client quic unavailable during race ({err}); caching negative UDP hint and awaiting WS v3"
                );
                state.udp_negative_hint = Some(UdpNegativeHint::new(&base_url, quic_info));
                ws_v3_result_to_race_outcome(ws_fut.await)
            }
        },
        ws_res = &mut ws_fut => match ws_res {
            Ok(Ok(ws)) => {
                debug!(
                    "conn-client binary WS v3 won transport race over stalled QUIC; caching negative UDP hint"
                );
                state.udp_negative_hint = Some(UdpNegativeHint::new(&base_url, quic_info));
                RaceOutcome::WsV3(ws)
            }
            Ok(Err(err)) if is_auth_rejection(&err) => RaceOutcome::Fallback {
                ws_v3_err: Some(err),
                ws_v3_timed_out: false,
            },
            ws_other => {
                // WS v3 failed/426/timed out before QUIC finished; let QUIC finish its short
                // remaining timeout (<= QUIC_CONNECT_TIMEOUT) before falling back.
                match quic_fut.await {
                    Ok(quic) => {
                        state.udp_negative_hint = None;
                        RaceOutcome::Quic(quic)
                    }
                    Err(QuicConnectError::AuthRejected(msg)) => RaceOutcome::AuthRejected(msg),
                    Err(QuicConnectError::TrustRejected(msg)) => RaceOutcome::TrustRejected(msg),
                    Err(QuicConnectError::Transport(err)) => {
                        debug!(
                            "conn-client quic also unavailable after WS v3 failure ({err}); caching negative UDP hint"
                        );
                        state.udp_negative_hint = Some(UdpNegativeHint::new(&base_url, quic_info));
                        ws_v3_result_to_race_outcome(ws_other)
                    }
                }
            }
        }
    }
}

pub(crate) async fn run(
    config: ServerConfig,
    shared_bearer: Arc<RwLock<Option<String>>>,
    http: reqwest::Client,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    events_tx: mpsc::Sender<ClientEvent>,
    guards: Guards,
) {
    let mut state = DriverState::new(config, shared_bearer, http);
    // Persisted across reconnects so TLS 1.3 session tickets accelerate wake/reconnects.
    let mut quic_tls_cache: Option<(String, Arc<rustls::ClientConfig>)> = None;

    if events_tx
        .send(ClientEvent::Status(ConnectionStatus::Connecting))
        .await
        .is_err()
    {
        return;
    }

    loop {
        drain_pending_commands(&mut state, &mut cmd_rx);
        while state.paused && !state.closed {
            let Some(cmd) = cmd_rx.recv().await else {
                state.closed = true;
                break;
            };
            state.handle_offline_command(cmd);
        }
        if state.closed {
            break;
        }

        let expected = guards
            .expected_environment
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        let mut discovery: Option<EnvironmentDiscovery> = None;
        if let Some(expected) = expected.as_deref() {
            match fetch_environment_discovery(&state.config.http_base_url).await {
                Some(found) if found.environment_id == expected => {
                    discovery = Some(found);
                }
                Some(found) => {
                    warn!(
                        "conn-client: {} answers where {expected} was expected",
                        found.environment_id
                    );
                    if let Ok(mut slot) = guards.mismatch.lock() {
                        *slot = Some(found.environment_id);
                    }
                    state.fail_all_calls(|| {
                        ClientError::Connection(IDENTITY_CHANGED_MESSAGE.to_owned())
                    });
                    let _ = events_tx
                        .send(ClientEvent::Status(ConnectionStatus::Failed(
                            IDENTITY_CHANGED_MESSAGE.to_owned(),
                        )))
                        .await;
                    return;
                }
                // Not reachable (or silent): no handshake, so the bearer stays here.
                None => {
                    if !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await {
                        break;
                    }
                    continue;
                }
            }
        }

        let token = match resolve_bearer(&mut state, &events_tx).await {
            Ok(token) => token,
            Err(ResolveError::Fatal(msg)) => {
                warn!("conn-client fatal auth failure: {msg}");
                state.fail_all_calls(|| ClientError::Auth(msg.clone()));
                let _ = events_tx
                    .send(ClientEvent::Status(ConnectionStatus::Failed(msg)))
                    .await;
                return;
            }
            Err(ResolveError::Retryable(msg)) => {
                debug!("conn-client retryable auth error: {msg}");
                if !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await {
                    break;
                }
                continue;
            }
        };

        if discovery.is_none()
            && matches!(
                guards.protocol,
                ProtocolPreference::Auto | ProtocolPreference::QuicThenBinaryWsV3
            )
        {
            discovery = fetch_environment_discovery(&state.config.http_base_url).await;
        }

        let try_v3 = should_try_binary_ws_v3(guards.protocol, discovery.as_ref());
        let mut connected: Option<(TransportKind, Result<WsStream, WebSocketError>)> = None;
        let mut quic_session: Option<QuicTransport> = None;
        let mut ws_v3_already_tried = false;

        if should_try_quic(guards.protocol, discovery.as_ref())
            && let Some(quic_info) = discovery.as_ref().and_then(|d| d.quic.as_ref())
        {
            let skip_quic = state
                .udp_negative_hint
                .as_ref()
                .is_some_and(|hint| hint.matches(&state.config.http_base_url, quic_info));
            if skip_quic {
                debug!("conn-client skipping QUIC due to recent negative UDP hint");
            } else {
                ws_v3_already_tried = try_v3;
                match race_quic_and_ws_v3(
                    &mut state,
                    quic_info,
                    &token,
                    &mut quic_tls_cache,
                    try_v3,
                )
                .await
                {
                    RaceOutcome::Quic(quic) => {
                        quic_session = Some(quic);
                    }
                    RaceOutcome::WsV3(ws) => {
                        connected = Some((TransportKind::WebSocketBinaryV3, Ok(ws)));
                    }
                    RaceOutcome::AuthRejected(msg) => {
                        debug!("conn-client quic auth rejected: {msg}");
                        if auth_rejected(&mut state, &guards, &events_tx).await {
                            return;
                        }
                        if state.closed || !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await
                        {
                            break;
                        }
                        continue;
                    }
                    RaceOutcome::TrustRejected(msg) => {
                        warn!(
                            "conn-client quic cert-pin rejected ({msg}); refusing to downgrade to WebSocket"
                        );
                        quic_tls_cache = None;
                        guards.trust_rejected.store(true, Ordering::Release);
                        if state.closed || !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await
                        {
                            break;
                        }
                        continue;
                    }
                    RaceOutcome::Fatal(msg) => {
                        state.fail_all_calls(|| ClientError::Connection(msg.clone()));
                        let _ = events_tx
                            .send(ClientEvent::Status(ConnectionStatus::Failed(msg)))
                            .await;
                        return;
                    }
                    RaceOutcome::Fallback {
                        ws_v3_err,
                        ws_v3_timed_out,
                    } => {
                        if ws_v3_timed_out {
                            if state.closed
                                || !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await
                            {
                                break;
                            }
                            continue;
                        }
                        if let Some(err) = ws_v3_err {
                            connected = Some((TransportKind::WebSocketBinaryV3, Err(err)));
                        }
                    }
                }
            }
        }

        if let Some(quic_transport) = quic_session {
            state.connected();
            guards.begin_session(&mut state);
            guards
                .active_transport
                .store(transport_to_u8(TransportKind::QuicV3), Ordering::Release);
            if events_tx
                .send(ClientEvent::Status(ConnectionStatus::Connected))
                .await
                .is_err()
            {
                break;
            }
            let outcome = Box::pin(run_session_quic(
                &mut state,
                quic_transport,
                &mut cmd_rx,
                &events_tx,
            ))
            .await;
            state.requeue_or_fail_in_flight_calls("connection closed");
            state.clear_active_streams();
            guards.end_session(&mut state);
            match outcome {
                SessionOutcome::Closed => break,
                SessionOutcome::Paused(done) => {
                    let _ = done.send(());
                    if events_tx
                        .send(ClientEvent::Status(ConnectionStatus::Connecting))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                SessionOutcome::ReconnectNow => {
                    state.backoff.reset();
                    if events_tx
                        .send(ClientEvent::Status(ConnectionStatus::Connecting))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                SessionOutcome::Disconnected(reason) => {
                    debug!("conn-client quic disconnected: {reason}");
                    // Withdrawn access ends as it does on a WebSocket session.
                    if std::mem::take(&mut state.access_revoked)
                        && auth_rejected(&mut state, &guards, &events_tx).await
                    {
                        return;
                    }
                }
            }
            if state.closed {
                break;
            }
            if !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await {
                break;
            }
            continue;
        }

        if try_v3 && connected.is_none() && !ws_v3_already_tried {
            match build_ws_v3_request(&state.config.http_base_url, &token) {
                Ok((ws_url, ws_request)) => match connect_ws_v3(ws_url, ws_request).await {
                    Ok(Ok(ws_stream)) => {
                        connected = Some((TransportKind::WebSocketBinaryV3, Ok(ws_stream)));
                    }
                    Ok(Err(err)) if is_protocol_upgrade_required(&err) => {
                        debug!(
                            "conn-client server does not support binary WS v3 (426); falling back to JSON WS v2"
                        );
                    }
                    Ok(Err(err)) => {
                        connected = Some((TransportKind::WebSocketBinaryV3, Err(err)));
                    }
                    Err(_) => {
                        debug!(
                            "conn-client binary WS v3 handshake timed out after {HANDSHAKE_TIMEOUT:?}"
                        );
                        if state.closed || !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await
                        {
                            break;
                        }
                        continue;
                    }
                },
                Err(err) => {
                    let msg = err.to_string();
                    state.fail_all_calls(|| ClientError::Connection(msg.clone()));
                    let _ = events_tx
                        .send(ClientEvent::Status(ConnectionStatus::Failed(msg)))
                        .await;
                    return;
                }
            }
        }

        let (active_kind, ws_result) = match connected {
            Some(pair) => pair,
            None => {
                let (ws_url, ws_request) =
                    match build_ws_request(&state.config.http_base_url, &token) {
                        Ok(req) => req,
                        Err(err) => {
                            let msg = err.to_string();
                            state.fail_all_calls(|| ClientError::Connection(msg.clone()));
                            let _ = events_tx
                                .send(ClientEvent::Status(ConnectionStatus::Failed(msg)))
                                .await;
                            return;
                        }
                    };
                // Offers permessage-deflate; the server chooses the context settings.
                // `with_no_delay` (TCP_NODELAY): every client frame is a small Ack or Request. With
                // Nagle on, a `subscribeThread` sent right after an Ack waits for the server's delayed
                // TCP ACK (up to ~200 ms on macOS) before it leaves the socket.
                let ws_options = yawc::Options::default()
                    .with_max_payload_read(MAX_JOINED_MESSAGE_BYTES)
                    .with_utf8()
                    .with_no_delay()
                    .with_compression_level(yawc::CompressionLevel::fast())
                    .with_compression_threshold(256);
                let handshake = tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    yawc::WebSocket::connect(ws_url)
                        .with_options(ws_options)
                        .with_request(ws_request),
                );
                match handshake.await {
                    Ok(result) => (TransportKind::WebSocketJsonV2, result),
                    Err(_) => {
                        debug!(
                            "conn-client websocket handshake timed out after {HANDSHAKE_TIMEOUT:?}"
                        );
                        if state.closed || !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await
                        {
                            break;
                        }
                        continue;
                    }
                }
            }
        };

        match ws_result {
            Ok(ws_stream) => {
                state.connected();
                guards.begin_session(&mut state);
                guards
                    .active_transport
                    .store(transport_to_u8(active_kind), Ordering::Release);
                if events_tx
                    .send(ClientEvent::Status(ConnectionStatus::Connected))
                    .await
                    .is_err()
                {
                    break;
                }

                let outcome = match active_kind {
                    TransportKind::WebSocketBinaryV3 => {
                        Box::pin(run_session_v3(
                            &mut state,
                            ws_stream,
                            &mut cmd_rx,
                            &events_tx,
                        ))
                        .await
                    }
                    TransportKind::WebSocketJsonV2 | TransportKind::QuicV3 => {
                        Box::pin(run_session(&mut state, ws_stream, &mut cmd_rx, &events_tx)).await
                    }
                };
                state.requeue_or_fail_in_flight_calls("connection closed");
                state.clear_active_streams();
                guards.end_session(&mut state);

                match outcome {
                    SessionOutcome::Closed => break,
                    SessionOutcome::Paused(done) => {
                        let _ = done.send(());
                        if events_tx
                            .send(ClientEvent::Status(ConnectionStatus::Connecting))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    SessionOutcome::ReconnectNow => {
                        state.backoff.reset();
                        if events_tx
                            .send(ClientEvent::Status(ConnectionStatus::Connecting))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    SessionOutcome::Disconnected(reason) => {
                        debug!("conn-client disconnected: {reason}");
                        // Withdrawn access ends like a refused handshake: no reconnect, and
                        // nothing stale (calls, scheduled retries) outlives it.
                        if std::mem::take(&mut state.access_revoked)
                            && auth_rejected(&mut state, &guards, &events_tx).await
                        {
                            return;
                        }
                    }
                }
            }
            Err(err) => {
                debug!("conn-client websocket connect failed: {err}");
                if is_auth_rejection(&err) && auth_rejected(&mut state, &guards, &events_tx).await {
                    return;
                }
            }
        }

        if state.closed {
            break;
        }
        if !wait_backoff(&mut state, &mut cmd_rx, &events_tx).await {
            break;
        }
    }

    state.fail_all_calls(|| ClientError::Closed);
}

enum ResolveError {
    Fatal(String),
    Retryable(String),
}

async fn resolve_bearer(
    state: &mut DriverState,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> Result<String, ResolveError> {
    match &state.config.credential {
        Credential::Bearer(token) => Ok(token.clone()),
        Credential::PairingCode(code) => {
            let code = code.clone();
            match exchange_pairing_code(&state.http, &state.config.http_base_url, &code).await {
                Ok(token) => {
                    state.config.credential = Credential::Bearer(token.clone());
                    if let Ok(mut guard) = state.shared_bearer.write() {
                        *guard = Some(token.clone());
                    }
                    let _ = events_tx
                        .send(ClientEvent::BearerIssued(token.clone()))
                        .await;
                    Ok(token)
                }
                Err(TokenExchangeError::Rejected(msg)) => Err(ResolveError::Fatal(msg)),
                Err(TokenExchangeError::Retryable(msg)) => Err(ResolveError::Retryable(msg)),
            }
        }
    }
}

fn build_ws_request(
    http_base_url: &url::Url,
    bearer_token: &str,
) -> Result<(url::Url, yawc::HttpRequestBuilder), ClientError> {
    let ws_url = build_ws_url(http_base_url)?;
    let auth_header = reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer_token}"))
        .map_err(|err| ClientError::Auth(format!("invalid bearer token header: {err}")))?;
    let request =
        yawc::HttpRequestBuilder::new().header(reqwest::header::AUTHORIZATION, auth_header);
    Ok((ws_url, request))
}

fn build_ws_v3_request(
    http_base_url: &url::Url,
    bearer_token: &str,
) -> Result<(url::Url, yawc::HttpRequestBuilder), ClientError> {
    let ws_url = build_ws_v3_url(http_base_url)?;
    let auth_header = reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer_token}"))
        .map_err(|err| ClientError::Auth(format!("invalid bearer token header: {err}")))?;
    let request =
        yawc::HttpRequestBuilder::new().header(reqwest::header::AUTHORIZATION, auth_header);
    Ok((ws_url, request))
}

fn drain_pending_commands(state: &mut DriverState, cmd_rx: &mut mpsc::UnboundedReceiver<Command>) {
    while let Ok(cmd) = cmd_rx.try_recv() {
        state.handle_offline_command(cmd);
    }
}

/// Sleeps for the next backoff interval while continuing to accept commands.
/// Returns `false` if the client was closed or the event receiver was dropped.
async fn wait_backoff(
    state: &mut DriverState,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> bool {
    let (attempt, delay) = state.next_backoff(cfg!(target_os = "ios"));
    if events_tx
        .send(ClientEvent::Status(ConnectionStatus::Reconnecting {
            attempt,
        }))
        .await
        .is_err()
    {
        return false;
    }

    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return true,
            maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                Some(cmd @ Command::Pause(_)) => {
                    state.handle_offline_command(cmd);
                    return true;
                }
                Some(Command::Reconnect | Command::Probe { .. }) => {
                    state.udp_negative_hint = None;
                    state.backoff.reset();
                    return true;
                }
                Some(cmd) => {
                    state.handle_offline_command(cmd);
                    if state.closed {
                        return false;
                    }
                    // Opening a thread during a long background wait should retry now.
                    if delay > ACTIVE_MAX_BACKOFF && state.has_open_thread() {
                        return true;
                    }
                }
                None => {
                    state.closed = true;
                    return false;
                }
            }
        }
    }
}

enum SessionOutcome {
    Paused(oneshot::Sender<()>),
    Closed,
    ReconnectNow,
    Disconnected(String),
}

type WsStream = yawc::TcpWebSocket;

async fn run_session(
    state: &mut DriverState,
    ws_stream: yawc::WebSocket<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> SessionOutcome {
    let (mut ws_write, mut ws_read) = ws_stream.split();
    let mut joiner = frame_parts::Joiner::new(MAX_JOINED_MESSAGE_BYTES);
    // When the first part of the message being joined arrived (`CONN_GPUI_PERF_LOG`).
    let mut message_started_at: Option<std::time::Instant> = None;

    // Resubscribe desired shell and thread streams and flush any queued calls/streams.
    if let Err(err) = restore_subscriptions_and_pending(state, &mut ws_write).await {
        return SessionOutcome::Disconnected(err);
    }

    let mut ping_interval = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut missed_pongs: u8 = 0;
    let mut probe_deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            maybe_msg = ws_read.next() => {
                match maybe_msg {
                    Some(frame) if frame.opcode() == OpCode::Text => {
                        let Ok(text) = std::str::from_utf8(frame.payload()) else {
                            return SessionOutcome::Disconnected("ws text is not UTF-8".to_owned());
                        };
                        // Receiving any text frame (including multi-part snapshot chunks) proves
                        // the server connection is live; don't let keepalive drop a huge snapshot
                        // mid-transfer while the server is busy streaming frame parts.
                        ping_interval.reset();
                        missed_pongs = 0;
                        probe_deadline = None;
                        let part_at = std::time::Instant::now();
                        let started_at = *message_started_at.get_or_insert(part_at);
                        let whole = match joiner.push(text) {
                            Ok(Some(whole)) => {
                                message_started_at = None;
                                whole
                            }
                            Ok(None) => continue,
                            Err(frame_parts::TooLarge) => {
                                eprintln!(
                                    "conn-client: reassembled frame exceeded max size ({MAX_JOINED_MESSAGE_BYTES} bytes)"
                                );
                                return SessionOutcome::Disconnected(
                                    "reassembled frame exceeded max size".to_owned(),
                                );
                            }
                        };
                        let timing = MessageTiming {
                            started_at,
                            bytes: whole.len(),
                        };
                        let frames = match decode_server_message_raw(&whole) {
                            Ok(frames) => frames,
                            Err(err) => {
                                eprintln!("conn-client failed to decode server frame: {err}");
                                warn!("conn-client failed to decode server frame: {err}");
                                continue;
                            }
                        };
                        for frame in frames {
                            if let Err(outcome) = handle_incoming_frame(
                                state,
                                frame,
                                &mut ws_write,
                                events_tx,
                                &mut missed_pongs,
                                timing,
                            ).await {
                                return outcome;
                            }
                        }
                    }
                    // yawc answers pings itself and ends the stream on a read error.
                    Some(frame) if is_access_revoked_close(&frame) => {
                        return access_revoked(state);
                    }
                    Some(frame) if frame.opcode() == OpCode::Close => {
                        return SessionOutcome::Disconnected("server closed websocket".to_owned());
                    }
                    None => {
                        return SessionOutcome::Disconnected("websocket closed or failed".to_owned());
                    }
                    Some(_) => {}
                }
            }
            _ = ping_interval.tick() => {
                if missed_pongs >= MAX_MISSED_PONGS {
                    return SessionOutcome::Disconnected("missed 2 keepalive pongs".to_owned());
                }
                missed_pongs = missed_pongs.saturating_add(1);
                if let Err(err) = send_client_frame(&mut ws_write, &FromClient::Ping).await {
                    return SessionOutcome::Disconnected(err);
                }
            }
            () = async {
                match probe_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                debug!("conn-client ws v2 liveness probe timed out after {PROBE_DEADLINE:?}; reconnecting");
                state.udp_negative_hint = None;
                let _ = ws_write.send(Frame::close(CloseCode::Normal, "")).await;
                return SessionOutcome::ReconnectNow;
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(Command::Pause(done)) => {
                        return pause_transport(state, &mut ws_write, done).await;
                    }
                    Some(Command::Close) | None => {
                        state.closed = true;
                        let _ = send_client_frame(&mut ws_write, &FromClient::Eof).await;
                        let _ = ws_write.send(Frame::close(CloseCode::Normal, "")).await;
                        return SessionOutcome::Closed;
                    }
                    Some(Command::Probe { .. }) => {
                        state.udp_negative_hint = None;
                        if probe_deadline.is_none() {
                            if send_client_frame(&mut ws_write, &FromClient::Ping).await.is_err() {
                                return SessionOutcome::ReconnectNow;
                            }
                            probe_deadline = Some(Instant::now() + PROBE_DEADLINE);
                        }
                    }
                    Some(Command::Reconnect) => {
                        state.udp_negative_hint = None;
                        let _ = ws_write.send(Frame::close(CloseCode::Normal, "")).await;
                        return SessionOutcome::ReconnectNow;
                    }
                    Some(cmd) => {
                        if let Err(err) = handle_online_command(state, cmd, &mut ws_write).await {
                            return SessionOutcome::Disconnected(err);
                        }
                    }
                }
            }
        }
    }
}

trait FrameSink {
    fn send_client_frame(&mut self, frame: &FromClient)
    -> impl Future<Output = Result<(), String>>;
}

impl<S> FrameSink for S
where
    S: futures::Sink<Frame, Error = WebSocketError> + Unpin,
{
    async fn send_client_frame(&mut self, frame: &FromClient) -> Result<(), String> {
        let text = encode_client_frame(frame)
            .map_err(|err| format!("failed to serialize client frame: {err}"))?;
        self.send(Frame::text(text))
            .await
            .map_err(|err| format!("ws send failed: {err}"))
    }
}

struct WsV3Sink<S> {
    inner: S,
}

impl<S> FrameSink for WsV3Sink<S>
where
    S: futures::Sink<Frame, Error = WebSocketError> + Unpin,
{
    async fn send_client_frame(&mut self, frame: &FromClient) -> Result<(), String> {
        let bytes = encode_client_frame_v3(frame)?;
        self.inner
            .send(Frame::binary(bytes))
            .await
            .map_err(|err| format!("ws v3 send failed: {err}"))
    }
}

struct QuicV3Sink {
    sender: QuicSender,
}

impl FrameSink for QuicV3Sink {
    async fn send_client_frame(&mut self, frame: &FromClient) -> Result<(), String> {
        let v3 = from_client_to_v3(frame)
            .map_err(|err| format!("failed to convert client frame to v3: {err}"))?;
        self.sender.send_frame(&v3).await
    }
}

async fn run_session_quic(
    state: &mut DriverState,
    mut quic: QuicTransport,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> SessionOutcome {
    let mut writer = QuicV3Sink {
        sender: quic.sender(),
    };

    if let Err(err) = restore_subscriptions_and_pending(state, &mut writer).await {
        return quic_session_lost(state, &quic, err);
    }

    let mut ping_interval = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut missed_pongs: u8 = 0;
    let mut probe_deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            maybe_msg = quic.recv_raw() => {
                match maybe_msg {
                    Some((_lane, payload)) => {
                        ping_interval.reset();
                        missed_pongs = 0;
                        probe_deadline = None;
                        let started_at = std::time::Instant::now();
                        let timing = MessageTiming {
                            started_at,
                            bytes: payload.len(),
                        };
                        let decoded = match decode_server_frame_v3(&payload) {
                            Ok(frame) => frame,
                            Err(err) => {
                                eprintln!("conn-client failed to decode quic v3 frame: {err}");
                                warn!("conn-client failed to decode quic v3 frame: {err}");
                                continue;
                            }
                        };
                        if let Err(outcome) = handle_incoming_frame(
                            state,
                            decoded,
                            &mut writer,
                            events_tx,
                            &mut missed_pongs,
                            timing,
                        ).await {
                            if let SessionOutcome::Disconnected(err) = outcome {
                                return quic_session_lost(state, &quic, err);
                            }
                            quic.close();
                            return outcome;
                        }
                    }
                    None => {
                        return quic_session_lost(state, &quic, "quic connection closed".to_owned());
                    }
                }
            }
            _ = ping_interval.tick() => {
                if missed_pongs >= MAX_MISSED_PONGS {
                    return quic_session_lost(state, &quic, "missed 2 keepalive pongs".to_owned());
                }
                missed_pongs = missed_pongs.saturating_add(1);
                if let Err(err) = send_client_frame(&mut writer, &FromClient::Ping).await {
                    return quic_session_lost(state, &quic, err);
                }
            }
            () = async {
                match probe_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                debug!("conn-client quic liveness probe timed out after {PROBE_DEADLINE:?}; reconnecting");
                state.udp_negative_hint = None;
                quic.close();
                return SessionOutcome::ReconnectNow;
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(Command::Pause(done)) => {
                        return pause_transport(state, &mut writer, done).await;
                    }
                    Some(Command::Close) | None => {
                        state.closed = true;
                        let _ = send_client_frame(&mut writer, &FromClient::Eof).await;
                        quic.close();
                        return SessionOutcome::Closed;
                    }
                    Some(Command::Probe { rebind_quic }) => {
                        state.udp_negative_hint = None;
                        if rebind_quic
                            && let Err(err) = quic.rebind_ephemeral()
                        {
                            debug!("conn-client quic ephemeral rebind failed ({err}); reconnecting");
                            quic.close();
                            return SessionOutcome::ReconnectNow;
                        }
                        if probe_deadline.is_none() {
                            if send_client_frame(&mut writer, &FromClient::Ping).await.is_err() {
                                quic.close();
                                return SessionOutcome::ReconnectNow;
                            }
                            probe_deadline = Some(Instant::now() + PROBE_DEADLINE);
                        }
                    }
                    Some(Command::Reconnect) => {
                        state.udp_negative_hint = None;
                        quic.close();
                        return SessionOutcome::ReconnectNow;
                    }
                    Some(cmd) => {
                        if let Err(err) = handle_online_command(state, cmd, &mut writer).await {
                            return quic_session_lost(state, &quic, err);
                        }
                    }
                }
            }
        }
    }
}

async fn run_session_v3(
    state: &mut DriverState,
    ws_stream: WsStream,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> SessionOutcome {
    let (ws_write, mut ws_read) = ws_stream.split();
    let mut writer = WsV3Sink { inner: ws_write };

    if let Err(err) = restore_subscriptions_and_pending(state, &mut writer).await {
        return SessionOutcome::Disconnected(err);
    }

    let mut ping_interval = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut missed_pongs: u8 = 0;
    let mut probe_deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            maybe_msg = ws_read.next() => {
                match maybe_msg {
                    Some(frame) if frame.opcode() == OpCode::Binary => {
                        ping_interval.reset();
                        missed_pongs = 0;
                        probe_deadline = None;
                        let started_at = std::time::Instant::now();
                        let payload = frame.payload();
                        let timing = MessageTiming {
                            started_at,
                            bytes: payload.len(),
                        };
                        let decoded = match decode_server_frame_v3(payload) {
                            Ok(frame) => frame,
                            Err(err) => {
                                eprintln!("conn-client failed to decode v3 server frame: {err}");
                                warn!("conn-client failed to decode v3 server frame: {err}");
                                continue;
                            }
                        };
                        if let Err(outcome) = handle_incoming_frame(
                            state,
                            decoded,
                            &mut writer,
                            events_tx,
                            &mut missed_pongs,
                            timing,
                        ).await {
                            return outcome;
                        }
                    }
                    Some(frame) if is_access_revoked_close(&frame) => {
                        return access_revoked(state);
                    }
                    Some(frame) if frame.opcode() == OpCode::Close => {
                        return SessionOutcome::Disconnected("server closed websocket".to_owned());
                    }
                    None => {
                        return SessionOutcome::Disconnected("websocket closed or failed".to_owned());
                    }
                    Some(_) => {}
                }
            }
            _ = ping_interval.tick() => {
                if missed_pongs >= MAX_MISSED_PONGS {
                    return SessionOutcome::Disconnected("missed 2 keepalive pongs".to_owned());
                }
                missed_pongs = missed_pongs.saturating_add(1);
                if let Err(err) = send_client_frame(&mut writer, &FromClient::Ping).await {
                    return SessionOutcome::Disconnected(err);
                }
            }
            () = async {
                match probe_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                debug!("conn-client ws v3 liveness probe timed out after {PROBE_DEADLINE:?}; reconnecting");
                state.udp_negative_hint = None;
                let _ = writer.inner.send(Frame::close(CloseCode::Normal, "")).await;
                return SessionOutcome::ReconnectNow;
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(Command::Pause(done)) => {
                        return pause_transport(state, &mut writer, done).await;
                    }
                    Some(Command::Close) | None => {
                        state.closed = true;
                        let _ = send_client_frame(&mut writer, &FromClient::Eof).await;
                        let _ = writer.inner.send(Frame::close(CloseCode::Normal, "")).await;
                        return SessionOutcome::Closed;
                    }
                    Some(Command::Probe { .. }) => {
                        state.udp_negative_hint = None;
                        if probe_deadline.is_none() {
                            if send_client_frame(&mut writer, &FromClient::Ping).await.is_err() {
                                return SessionOutcome::ReconnectNow;
                            }
                            probe_deadline = Some(Instant::now() + PROBE_DEADLINE);
                        }
                    }
                    Some(Command::Reconnect) => {
                        state.udp_negative_hint = None;
                        let _ = writer.inner.send(Frame::close(CloseCode::Normal, "")).await;
                        return SessionOutcome::ReconnectNow;
                    }
                    Some(cmd) => {
                        if let Err(err) = handle_online_command(state, cmd, &mut writer).await {
                            return SessionOutcome::Disconnected(err);
                        }
                    }
                }
            }
        }
    }
}

/// Notify the server before dropping the transport. A blocked writer must
/// never hold up suspension or delay a reconnect on the next foreground.
async fn pause_transport<S: FrameSink>(
    state: &mut DriverState,
    writer: &mut S,
    done: oneshot::Sender<()>,
) -> SessionOutcome {
    state.paused = true;
    let requests: Vec<_> = state.in_flight_streams.keys().cloned().collect();
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        for request_id in requests {
            send_client_frame(writer, &FromClient::Interrupt { request_id }).await?;
        }
        send_client_frame(writer, &FromClient::Eof).await
    })
    .await;
    SessionOutcome::Paused(done)
}

async fn restore_subscriptions_and_pending<S>(
    state: &mut DriverState,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    // Calls first: the server reads its store one request at a time, so a send queued while the
    // server was away must not wait behind every resubscribed stream's replay.
    let pending_calls = std::mem::take(&mut state.pending_calls);
    for call in pending_calls {
        send_unary_call(state, call, ws_write).await?;
    }

    if state.shell_subscribed && state.shell_request_id.is_none() {
        send_shell_subscribe(state, ws_write).await?;
    }

    if state.server_config_subscribed && state.server_config_request_id.is_none() {
        send_server_config_subscribe(state, ws_write).await?;
    }

    // Each kept cursor asks only for what changed while the session was down.
    admit_threads(state, ws_write).await?;

    if state.panel_subscription.is_some() && state.panel_request_id.is_none() {
        send_panel_requests_subscribe(state, ws_write).await?;
    }

    let project_ids: Vec<String> = state.annotation_subs.keys().cloned().collect();
    for project_id in project_ids {
        send_annotations_subscribe(state, &project_id, ws_write).await?;
    }

    let pending_streams = std::mem::take(&mut state.pending_streams);
    for stream in pending_streams {
        send_generic_stream(
            state,
            stream.stream_id,
            stream.tag,
            stream.payload,
            stream.tx,
            None,
            ws_write,
        )
        .await?;
    }

    Ok(())
}

async fn handle_online_command<S>(
    state: &mut DriverState,
    cmd: Command,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    match cmd {
        Command::SubscribeShell {
            include_idle_subagents,
        } => {
            state.include_idle_subagents = include_idle_subagents;
            state.shell_subscribed = true;
            if state.shell_request_id.is_none() {
                send_shell_subscribe(state, ws_write).await?;
            }
        }
        Command::SubscribeServerConfig => {
            state.server_config_subscribed = true;
            if state.server_config_request_id.is_none() {
                send_server_config_subscribe(state, ws_write).await?;
            }
        }
        Command::SubscribeThread(thread_id) => {
            let added = state.touch_thread(&thread_id);
            let needs_send = added
                || state
                    .thread_subs
                    .get(&thread_id)
                    .is_some_and(|existing| existing.request_id.is_none());
            if needs_send {
                send_thread_subscribe(state, &thread_id, ws_write).await?;
            }
        }
        Command::RefreshThread(thread_id) => {
            if let Some(request_id) = state.refresh_thread(&thread_id) {
                send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
            }
            if state.may_open(&thread_id) {
                send_thread_subscribe(state, &thread_id, ws_write).await?;
            }
            if std::mem::take(&mut state.admit_due) {
                admit_threads(state, ws_write).await?;
            }
        }
        Command::SubscribeThreadFrom {
            thread_id,
            after,
            priority,
            generation,
        } => {
            let (needs_send, replaced) =
                state.subscribe_from(thread_id.clone(), after, priority, generation);
            if let Some(request_id) = replaced {
                send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
            }
            if needs_send && state.may_open(&thread_id) {
                send_thread_subscribe(state, &thread_id, ws_write).await?;
            }
            if std::mem::take(&mut state.admit_due) {
                admit_threads(state, ws_write).await?;
            }
        }
        Command::SetThreadCursor { thread_id, after } => {
            state.set_cursor(&thread_id, after);
        }
        Command::RankThread {
            thread_id,
            priority,
        } => {
            state.rank(&thread_id, priority);
            // A thread moved to the front may take an opening slot now.
            admit_threads(state, ws_write).await?;
        }
        Command::UnsubscribeThread(thread_id) => {
            if let Some(sub) = state.thread_subs.remove(&thread_id) {
                if !sub.store_owned {
                    if sub.stale {
                        state.thread_last_sequences.remove(&thread_id);
                    } else if let Some(seq) = sub.after_sequence {
                        state.thread_last_sequences.insert(thread_id, seq);
                    }
                }
                if let Some(request_id) = sub.request_id {
                    state.in_flight_streams.remove(&request_id);
                    send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
                }
            }
            admit_threads(state, ws_write).await?;
        }
        Command::SubscribePanelRequests(subscription) => {
            let next = Some(subscription);
            if state.panel_subscription != next {
                if let Some(request_id) = state.panel_request_id.take() {
                    state.in_flight_streams.remove(&request_id);
                    send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
                }
                state.panel_subscription = next;
            }
            if state.panel_request_id.is_none() {
                send_panel_requests_subscribe(state, ws_write).await?;
            }
        }
        Command::UnsubscribePanelRequests => {
            state.panel_subscription = None;
            if let Some(request_id) = state.panel_request_id.take() {
                state.in_flight_streams.remove(&request_id);
                send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
            }
        }
        Command::SubscribeAnnotations(project_id) => {
            let needs_send = match state.annotation_subs.get(&project_id) {
                Some(existing) => existing.is_none(),
                None => {
                    state.annotation_subs.insert(project_id.clone(), None);
                    true
                }
            };
            if needs_send {
                send_annotations_subscribe(state, &project_id, ws_write).await?;
            }
        }
        Command::UnsubscribeAnnotations(project_id) => {
            if let Some(Some(request_id)) = state.annotation_subs.remove(&project_id) {
                state.in_flight_streams.remove(&request_id);
                send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
            }
        }
        Command::Call {
            tag,
            payload,
            reply,
        } => {
            let call = PendingCall {
                tag,
                payload,
                reply,
                attempts: 0,
            };
            send_unary_call(state, call, ws_write).await?;
        }
        Command::StartStream {
            stream_id,
            tag,
            payload,
            tx,
        } => {
            send_generic_stream(state, stream_id, tag, payload, tx, None, ws_write).await?;
        }
        Command::StartSessionStream {
            session,
            stream_id,
            tag,
            payload,
            tx,
            exit,
        } => {
            if session != state.session {
                let _ = exit.send(Err(ClientError::Connection("connection closed".to_owned())));
                return Ok(());
            }
            let Some(payload) = take_payload(&payload) else {
                return Ok(());
            };
            send_generic_stream(state, stream_id, tag, payload, tx, Some(exit), ws_write).await?;
        }
        Command::CancelStream(stream_id) => {
            if let Some(request_id) = state.generic_stream_ids.remove(&stream_id) {
                state.in_flight_streams.remove(&request_id);
                send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await?;
            }
        }
        Command::CallOnStream {
            stream_id,
            tag,
            payload,
            reply,
        } => {
            if state.generic_stream_ids.contains_key(&stream_id) {
                let call = PendingCall {
                    tag,
                    payload,
                    reply,
                    attempts: 0,
                };
                send_unary_call(state, call, ws_write).await?;
            } else {
                let _ = reply.send(Ok(Value::Null));
            }
        }
        Command::Probe { .. } | Command::Reconnect | Command::Resume => {}
        Command::Pause(done) => state.handle_offline_command(Command::Pause(done)),
        Command::Close => {
            state.closed = true;
        }
    }
    Ok(())
}

async fn send_shell_subscribe<S>(state: &mut DriverState, ws_write: &mut S) -> Result<(), String>
where
    S: FrameSink,
{
    let input = OrchestrationV2SubscribeShellInput {
        after_sequence: state.shell_after_sequence,
        http_snapshot_fallback: None,
        known_project_identities: None,
        request_completion_marker: Some(true),
        omit_idle_subagents: Some(!state.include_idle_subagents),
        omit_older_settled: Some(true),
    };
    let payload = serde_json::to_value(&input)
        .map_err(|err| format!("failed to encode subscribeShell payload: {err}"))?;
    let request_id = state.alloc_request_id();
    state.shell_request_id = Some(request_id.clone());
    state
        .in_flight_streams
        .insert(request_id.clone(), ActiveStream::Shell);
    send_request(ws_write, request_id, TAG_SUBSCRIBE_SHELL, payload).await
}

/// `subscribeServerConfig`: the config snapshot, then provider, settings and keybinding changes.
/// Asks for `providerStatusDeltas`, which leave out the models, slash commands and skills the
/// client holds; the other opt-ins stay off because this client reads none of what they add.
async fn send_server_config_subscribe<S>(
    state: &mut DriverState,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    let input = SubscribeServerConfigPayload {
        environment_themes: None,
        usage_limit_sources: None,
        usage_limits_command: None,
        workspace_snapshots_on_demand: None,
        provider_catalogs_on_demand: None,
        provider_catalog_digests: None,
        provider_status_deltas: Some(true),
    };
    let payload = serde_json::to_value(&input)
        .map_err(|err| format!("failed to encode subscribeServerConfig payload: {err}"))?;
    let request_id = state.alloc_request_id();
    state.server_config_request_id = Some(request_id.clone());
    state
        .in_flight_streams
        .insert(request_id.clone(), ActiveStream::ServerConfig);
    send_request(ws_write, request_id, TAG_SUBSCRIBE_SERVER_CONFIG, payload).await
}

/// Sends the subscribes that wait and may go now ([`DriverState::may_open`]), by rank and then
/// recency: the open thread at once, background threads as opening slots free.
async fn admit_threads<S>(state: &mut DriverState, ws_write: &mut S) -> Result<(), String>
where
    S: FrameSink,
{
    for thread_id in state.thread_ids_by_recency() {
        let waiting = state
            .thread_subs
            .get(&thread_id)
            .is_some_and(|sub| sub.waiting && sub.request_id.is_none());
        if waiting && state.may_open(&thread_id) {
            send_thread_subscribe(state, &thread_id, ws_write).await?;
        }
    }
    Ok(())
}

async fn send_thread_subscribe<S>(
    state: &mut DriverState,
    thread_id: &str,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    let store_owned = state
        .thread_subs
        .get(thread_id)
        .is_some_and(|s| s.store_owned);
    let plain_stale = !store_owned && state.thread_subs.get(thread_id).is_some_and(|s| s.stale);
    let after_sequence = if plain_stale {
        None
    } else {
        state
            .thread_subs
            .get(thread_id)
            .and_then(|s| s.after_sequence)
            .or_else(|| {
                (!store_owned)
                    .then(|| state.thread_last_sequences.get(thread_id).copied())
                    .flatten()
            })
    };
    let (after_sequence, changes_after_sequence) = if store_owned {
        (None, after_sequence)
    } else {
        (after_sequence, None)
    };
    let is_foreground = !store_owned
        || state
            .thread_subs
            .get(thread_id)
            .is_some_and(|s| s.priority == 0);
    let input = OrchestrationV2SubscribeThreadInput {
        thread_id: thread_id.to_owned(),
        after_sequence,
        changes_after_sequence,
        // Upstream always asks for `synchronized`: it ends "Loading thread…" for threads whose
        // snapshot has no rows, and marks the end of an `afterSequence` replay.
        request_completion_marker: Some(true),
        // Opt in to bounded snapshots (newest ~75 items / 10 turns) with on-demand `/history`
        // paging; servers that don't support bounded snapshots ignore this flag safely.
        // `acceptDeferredWork` and `acceptCompactIds` stay off until lazy body fetch & idTable
        // decoding are wired.
        accept_bounded_snapshot: Some(true),
        accept_deferred_work: None,
        accept_compact_turn_items: Some(true),
        // A store fills deduped bodies in from the same snapshot before it writes rows.
        accept_deduped_bodies: Some(true),
        accept_compact_ids: None,
        // Opt in to ephemeral in-memory live text previews for the foreground thread only
        // so background subscriptions stay quiet and save bandwidth/battery.
        accept_live_previews: is_foreground.then_some(true),
    };
    let payload = serde_json::to_value(&input)
        .map_err(|err| format!("failed to encode subscribeThread payload: {err}"))?;
    let request_id = state.alloc_request_id();
    let generation = state.thread_subs.get_mut(thread_id).and_then(|sub| {
        sub.request_id = Some(request_id.clone());
        sub.subscribed_at = Some(std::time::Instant::now());
        sub.opening = sub.store_owned;
        sub.waiting = false;
        sub.generation
    });
    state.in_flight_streams.insert(
        request_id.clone(),
        ActiveStream::Thread {
            thread_id: thread_id.to_owned(),
            generation,
        },
    );
    let result = send_request(ws_write, request_id, TAG_SUBSCRIBE_THREAD, payload).await;
    crate::perf_log!("client.subscribe_sent thread={thread_id} after_sequence={after_sequence:?}");
    result
}

async fn send_panel_requests_subscribe<S>(
    state: &mut DriverState,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    let Some(input) = &state.panel_subscription else {
        return Ok(());
    };
    let payload = serde_json::to_value(input)
        .map_err(|err| format!("failed to encode panels.requests payload: {err}"))?;
    let request_id = state.alloc_request_id();
    state.panel_request_id = Some(request_id.clone());
    state
        .in_flight_streams
        .insert(request_id.clone(), ActiveStream::PanelRequests);
    send_request(ws_write, request_id, TAG_PANELS_REQUESTS, payload).await
}

async fn send_annotations_subscribe<S>(
    state: &mut DriverState,
    project_id: &str,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    let input = AnnotationProjectInput {
        project_id: project_id.to_owned(),
    };
    let payload = serde_json::to_value(&input)
        .map_err(|err| format!("failed to encode annotations.subscribe payload: {err}"))?;
    let request_id = state.alloc_request_id();
    if let Some(slot) = state.annotation_subs.get_mut(project_id) {
        *slot = Some(request_id.clone());
    }
    state.in_flight_streams.insert(
        request_id.clone(),
        ActiveStream::Annotations(project_id.to_owned()),
    );
    send_request(ws_write, request_id, TAG_ANNOTATIONS_SUBSCRIBE, payload).await
}

async fn send_unary_call<S>(
    state: &mut DriverState,
    mut call: PendingCall,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    // The caller stopped waiting: nothing would read the answer.
    if call.reply.is_closed() {
        return Ok(());
    }
    let request_id = state.alloc_request_id();
    let tag = call.tag.clone();
    // A retry-safe call keeps its payload, so a lost session can send it again.
    let payload = if call.retry_safe() {
        call.payload.clone()
    } else {
        std::mem::take(&mut call.payload)
    };
    state.in_flight_unary.insert(request_id.clone(), call);
    send_request(ws_write, request_id, &tag, payload).await
}

async fn send_generic_stream<S>(
    state: &mut DriverState,
    stream_id: StreamId,
    tag: String,
    payload: Value,
    tx: mpsc::Sender<Value>,
    exit: Option<oneshot::Sender<Result<(), ClientError>>>,
    ws_write: &mut S,
) -> Result<(), String>
where
    S: FrameSink,
{
    let request_id = state.alloc_request_id();
    state
        .generic_stream_ids
        .insert(stream_id, request_id.clone());
    state.in_flight_streams.insert(
        request_id.clone(),
        ActiveStream::Generic {
            stream_id,
            tx,
            exit,
        },
    );
    send_request(ws_write, request_id, &tag, payload).await
}

async fn send_request<S>(
    ws_write: &mut S,
    id: RequestId,
    tag: &str,
    payload: Value,
) -> Result<(), String>
where
    S: FrameSink,
{
    let frame = FromClient::Request(Request {
        id,
        tag: tag.to_owned(),
        payload,
        headers: Vec::new(),
        is_notification: None,
        discard: None,
        trace_id: None,
        span_id: None,
        sampled: None,
    });
    send_client_frame(ws_write, &frame).await
}

async fn send_client_frame<S>(ws_write: &mut S, frame: &FromClient) -> Result<(), String>
where
    S: FrameSink,
{
    ws_write.send_client_frame(frame).await
}

/// When a whole server message started arriving and how big it was (`CONN_GPUI_PERF_LOG`).
#[derive(Clone, Copy)]
struct MessageTiming {
    started_at: std::time::Instant,
    bytes: usize,
}

async fn handle_incoming_frame<S>(
    state: &mut DriverState,
    frame: IncomingServerFrame,
    ws_write: &mut S,
    events_tx: &mpsc::Sender<ClientEvent>,
    missed_pongs: &mut u8,
    timing: MessageTiming,
) -> Result<(), SessionOutcome>
where
    S: FrameSink,
{
    match frame {
        IncomingServerFrame::Chunk { request_id, values } => {
            handle_chunk_raw(state, request_id, values, ws_write, events_tx, timing).await?;
        }
        IncomingServerFrame::Live { request_id, item } => {
            send_client_frame(
                ws_write,
                &FromClient::Ack {
                    request_id: request_id.clone(),
                },
            )
            .await
            .map_err(SessionOutcome::Disconnected)?;
            if let Some(ActiveStream::Thread {
                thread_id,
                generation,
            }) = state.in_flight_streams.get(&request_id)
            {
                let thread_id = thread_id.clone();
                let generation = *generation;
                if events_tx
                    .send(ClientEvent::Thread {
                        thread_id,
                        item,
                        generation,
                    })
                    .await
                    .is_err()
                {
                    return Err(SessionOutcome::Closed);
                }
            }
        }
        IncomingServerFrame::V3Chunk { request_id, items } => {
            handle_v3_chunk(state, request_id, items, ws_write, events_tx, timing).await?;
        }
        IncomingServerFrame::Other(FromServer::Pong) => {
            *missed_pongs = 0;
        }
        IncomingServerFrame::Other(FromServer::Chunk { request_id, values }) => {
            let raw_values: Vec<Box<RawValue>> = values
                .into_iter()
                .filter_map(|v| {
                    serde_json::to_string(&v)
                        .ok()
                        .and_then(|s| RawValue::from_string(s).ok())
                })
                .collect();
            handle_chunk_raw(state, request_id, raw_values, ws_write, events_tx, timing).await?;
        }
        IncomingServerFrame::Other(FromServer::Exit { request_id, exit }) => {
            handle_exit(state, request_id, exit, events_tx).await?;
        }
        IncomingServerFrame::Other(FromServer::Defect { defect }) => {
            for (_, call) in state.in_flight_unary.drain() {
                let _ = call.reply.send(Err(ClientError::Rpc(defect.clone())));
            }
        }
        IncomingServerFrame::Other(FromServer::ClientProtocolError { error, request_ids }) => {
            match request_ids {
                Some(ids) => {
                    for id in ids {
                        if let Some(call) = state.in_flight_unary.remove(&id) {
                            let _ = call.reply.send(Err(ClientError::Rpc(error.clone())));
                        }
                    }
                }
                None => {
                    for (_, call) in state.in_flight_unary.drain() {
                        let _ = call.reply.send(Err(ClientError::Rpc(error.clone())));
                    }
                }
            }
        }
        IncomingServerFrame::Other(FromServer::Request(_)) => {}
    }
    // An opening slot freed (a thread's `synchronized`, or its stream ended): send the
    // subscribes waiting for one. Once here, so no frame path can miss it.
    if std::mem::take(&mut state.admit_due) {
        admit_threads(state, ws_write)
            .await
            .map_err(SessionOutcome::Disconnected)?;
    }
    Ok(())
}

async fn handle_v3_chunk<S>(
    state: &mut DriverState,
    request_id: RequestId,
    items: Vec<conn_proto::StreamChunkItem>,
    ws_write: &mut S,
    events_tx: &mpsc::Sender<ClientEvent>,
    timing: MessageTiming,
) -> Result<(), SessionOutcome>
where
    S: FrameSink,
{
    send_client_frame(
        ws_write,
        &FromClient::Ack {
            request_id: request_id.clone(),
        },
    )
    .await
    .map_err(SessionOutcome::Disconnected)?;

    let mut json_values = Vec::new();
    for item in items {
        match item {
            conn_proto::StreamChunkItem::Live(live) => {
                if !json_values.is_empty() {
                    dispatch_chunk_values(
                        state,
                        request_id.clone(),
                        std::mem::take(&mut json_values),
                        ws_write,
                        events_tx,
                        timing,
                    )
                    .await?;
                }
                if let Some(thread_item) = live_frame_to_thread_item(live)
                    && let Some(ActiveStream::Thread {
                        thread_id,
                        generation,
                    }) = state.in_flight_streams.get(&request_id)
                {
                    let thread_id = thread_id.clone();
                    let generation = *generation;
                    if events_tx
                        .send(ClientEvent::Thread {
                            thread_id,
                            item: thread_item,
                            generation,
                        })
                        .await
                        .is_err()
                    {
                        return Err(SessionOutcome::Closed);
                    }
                }
            }
            conn_proto::StreamChunkItem::JsonBytes(bytes) => {
                if let Ok(text) = String::from_utf8(bytes)
                    && let Ok(raw) = RawValue::from_string(text)
                {
                    json_values.push(raw);
                }
            }
            conn_proto::StreamChunkItem::Snapshot(_) | conn_proto::StreamChunkItem::Turns(_) => {}
        }
    }
    if !json_values.is_empty() {
        dispatch_chunk_values(state, request_id, json_values, ws_write, events_tx, timing).await?;
    }
    Ok(())
}

async fn handle_chunk_raw<S>(
    state: &mut DriverState,
    request_id: RequestId,
    values: Vec<Box<RawValue>>,
    ws_write: &mut S,
    events_tx: &mpsc::Sender<ClientEvent>,
    timing: MessageTiming,
) -> Result<(), SessionOutcome>
where
    S: FrameSink,
{
    // Always acknowledge chunks immediately so server streams never stall.
    send_client_frame(
        ws_write,
        &FromClient::Ack {
            request_id: request_id.clone(),
        },
    )
    .await
    .map_err(SessionOutcome::Disconnected)?;

    dispatch_chunk_values(state, request_id, values, ws_write, events_tx, timing).await
}

async fn dispatch_chunk_values<S>(
    state: &mut DriverState,
    request_id: RequestId,
    values: Vec<Box<RawValue>>,
    ws_write: &mut S,
    events_tx: &mpsc::Sender<ClientEvent>,
    timing: MessageTiming,
) -> Result<(), SessionOutcome>
where
    S: FrameSink,
{
    let mut drop_generic_stream: Option<StreamId> = None;

    match state.in_flight_streams.get(&request_id) {
        Some(ActiveStream::Shell) => {
            for raw in values {
                match serde_json::from_str::<OrchestrationV2ShellStreamItem>(raw.get()) {
                    Ok(item) => {
                        if matches!(item, OrchestrationV2ShellStreamItem::SnapshotRequired(_)) {
                            state.shell_after_sequence = None;
                        } else if let Some(seq) = extract_shell_sequence(&item) {
                            state.shell_after_sequence = Some(seq);
                        }
                        if events_tx.send(ClientEvent::Shell(item)).await.is_err() {
                            return Err(SessionOutcome::Closed);
                        }
                    }
                    Err(err) => {
                        eprintln!("conn-client failed to decode shell stream item: {err}");
                        warn!("conn-client failed to decode shell stream item: {err}");
                    }
                }
            }
        }
        Some(ActiveStream::ServerConfig) => {
            for raw in values {
                match serde_json::from_str::<ServerConfigStreamEvent>(raw.get()) {
                    Ok(event) => {
                        if events_tx
                            .send(ClientEvent::ServerConfig(Box::new(event)))
                            .await
                            .is_err()
                        {
                            return Err(SessionOutcome::Closed);
                        }
                    }
                    Err(err) => {
                        warn!("conn-client failed to decode subscribeServerConfig item: {err}");
                    }
                }
            }
        }
        Some(ActiveStream::Thread {
            thread_id,
            generation,
        }) => {
            let thread_id = thread_id.clone();
            let generation = *generation;
            for raw in values {
                let decode_start = std::time::Instant::now();
                match decode_thread_stream_item(raw.get()) {
                    Ok(item) => {
                        if crate::perf::enabled() {
                            log_thread_item_decoded(state, &thread_id, &item, timing, decode_start);
                        }
                        let store_owned = state
                            .thread_subs
                            .get(&thread_id)
                            .is_some_and(|s| s.store_owned);
                        let is_snapshot =
                            matches!(item, OrchestrationV2ThreadStreamItem::Snapshot(_));
                        if is_snapshot && let Some(sub) = state.thread_subs.get_mut(&thread_id) {
                            sub.stale = false;
                        }
                        if store_owned
                            && matches!(item, OrchestrationV2ThreadStreamItem::Synchronized(_))
                        {
                            state.opened(&thread_id);
                        }
                        let stale = state.thread_subs.get(&thread_id).is_some_and(|s| s.stale);
                        if !store_owned
                            && (is_snapshot || !stale)
                            && let Some(seq) = extract_thread_sequence(&item)
                        {
                            state.thread_last_sequences.insert(thread_id.clone(), seq);
                            if let Some(sub) = state.thread_subs.get_mut(&thread_id) {
                                sub.after_sequence = Some(seq);
                            }
                        }
                        if events_tx
                            .send(ClientEvent::Thread {
                                thread_id: thread_id.clone(),
                                item,
                                generation,
                            })
                            .await
                            .is_err()
                        {
                            return Err(SessionOutcome::Closed);
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "conn-client failed to decode thread stream item ({thread_id}): {err}"
                        );
                        warn!("conn-client failed to decode thread stream item: {err}");
                        // For plain streams, freeze the resume cursor so later valid events cannot
                        // skip past the undecodable item and the next reconnect/refresh fetches an
                        // authoritative snapshot. Store-owned streams own their cursor via
                        // `ClientEvent::ThreadStale`.
                        if let Some(sub) = state.thread_subs.get_mut(&thread_id)
                            && !sub.store_owned
                        {
                            sub.stale = true;
                            sub.after_sequence = None;
                            state.thread_last_sequences.remove(&thread_id);
                        }
                        if events_tx
                            .send(ClientEvent::ThreadStale {
                                thread_id: thread_id.clone(),
                                generation,
                            })
                            .await
                            .is_err()
                        {
                            return Err(SessionOutcome::Closed);
                        }
                    }
                }
            }
        }
        Some(ActiveStream::PanelRequests) => {
            for raw in values {
                match serde_json::from_str::<conn_contract::source::DesktopPanelRequest>(raw.get())
                {
                    Ok(request) => {
                        if events_tx
                            .send(ClientEvent::PanelRequest(request))
                            .await
                            .is_err()
                        {
                            return Err(SessionOutcome::Closed);
                        }
                    }
                    Err(err) => {
                        warn!("conn-client failed to decode panels.requests item: {err}");
                    }
                }
            }
        }
        Some(ActiveStream::Annotations(project_id)) => {
            let project_id = project_id.clone();
            for raw in values {
                match serde_json::from_str::<AnnotationList>(raw.get()) {
                    Ok(list) => {
                        if events_tx
                            .send(ClientEvent::Annotations {
                                project_id: project_id.clone(),
                                annotations: list.annotations,
                            })
                            .await
                            .is_err()
                        {
                            return Err(SessionOutcome::Closed);
                        }
                    }
                    Err(err) => {
                        warn!("conn-client failed to decode annotations.subscribe item: {err}");
                    }
                }
            }
        }
        Some(ActiveStream::Generic { stream_id, tx, .. }) => {
            let stream_id = *stream_id;
            let tx = tx.clone();
            for raw in values {
                let Ok(value) = serde_json::from_str::<Value>(raw.get()) else {
                    continue;
                };
                if tx.send(value).await.is_err() {
                    drop_generic_stream = Some(stream_id);
                    break;
                }
            }
        }
        None => {}
    }

    if let Some(stream_id) = drop_generic_stream {
        state.in_flight_streams.remove(&request_id);
        state.generic_stream_ids.remove(&stream_id);
        let _ = send_client_frame(ws_write, &FromClient::Interrupt { request_id }).await;
    }

    Ok(())
}

fn log_thread_item_decoded(
    state: &DriverState,
    thread_id: &str,
    item: &OrchestrationV2ThreadStreamItem,
    timing: MessageTiming,
    decode_start: std::time::Instant,
) {
    let kind = match item {
        OrchestrationV2ThreadStreamItem::Snapshot(_) => "snapshot",
        OrchestrationV2ThreadStreamItem::Synchronized(_) => "synchronized",
        OrchestrationV2ThreadStreamItem::LivePreview(_) => "livePreview",
        OrchestrationV2ThreadStreamItem::Event(_) | OrchestrationV2ThreadStreamItem::Event2(_) => {
            "event"
        }
    };
    let since_subscribe = state
        .thread_subs
        .get(thread_id)
        .and_then(|sub| sub.subscribed_at)
        .map_or(f64::NAN, crate::perf::ms_since);
    crate::perf_log!(
        "client.decoded thread={thread_id} kind={kind} message_bytes={} receive_ms={:.1} decode_ms={:.1} +{since_subscribe:.1}ms",
        timing.bytes,
        decode_start.duration_since(timing.started_at).as_secs_f64() * 1000.0,
        crate::perf::ms_since(decode_start),
    );
}

async fn handle_exit(
    state: &mut DriverState,
    request_id: RequestId,
    exit: Exit,
    events_tx: &mpsc::Sender<ClientEvent>,
) -> Result<(), SessionOutcome> {
    if let Some(PendingCall { reply, .. }) = state.in_flight_unary.remove(&request_id) {
        let result = match exit {
            Exit::Success { value } => Ok(value),
            Exit::Failure { cause } => {
                let cause_json = serde_json::to_value(&cause).unwrap_or(Value::Null);
                Err(ClientError::Rpc(cause_json))
            }
        };
        let _ = reply.send(result);
        return Ok(());
    }

    if let Some(stream) = state.in_flight_streams.remove(&request_id) {
        if let ActiveStream::Generic {
            stream_id,
            exit: listener,
            ..
        } = stream
        {
            state.generic_stream_ids.remove(&stream_id);
            if let Some(listener) = listener {
                let _ = listener.send(match exit {
                    Exit::Success { .. } => Ok(()),
                    Exit::Failure { cause } => Err(ClientError::Rpc(
                        serde_json::to_value(&cause).unwrap_or(Value::Null),
                    )),
                });
            }
            return Ok(());
        }
        let error = match exit {
            Exit::Success { .. } => None,
            Exit::Failure { cause } => Some(
                serde_json::to_string(&cause)
                    .unwrap_or_else(|_| "stream exited with failure".to_owned()),
            ),
        };
        match stream {
            ActiveStream::Shell => {
                if state.shell_request_id.as_ref() == Some(&request_id) {
                    state.shell_request_id = None;
                }
                if events_tx
                    .send(ClientEvent::StreamEnded {
                        tag: TAG_SUBSCRIBE_SHELL.to_owned(),
                        key: String::new(),
                        error,
                        generation: None,
                    })
                    .await
                    .is_err()
                {
                    return Err(SessionOutcome::Closed);
                }
            }
            ActiveStream::ServerConfig => {
                if state.server_config_request_id.as_ref() == Some(&request_id) {
                    state.server_config_request_id = None;
                }
                if events_tx
                    .send(ClientEvent::StreamEnded {
                        tag: TAG_SUBSCRIBE_SERVER_CONFIG.to_owned(),
                        key: String::new(),
                        error,
                        generation: None,
                    })
                    .await
                    .is_err()
                {
                    return Err(SessionOutcome::Closed);
                }
            }
            ActiveStream::Thread {
                thread_id,
                generation,
            } => {
                if let Some(sub) = state.thread_subs.get_mut(&thread_id)
                    && sub.request_id.as_ref() == Some(&request_id)
                {
                    sub.request_id = None;
                    if std::mem::take(&mut sub.opening) {
                        state.admit_due = true;
                    }
                }
                if events_tx
                    .send(ClientEvent::StreamEnded {
                        tag: TAG_SUBSCRIBE_THREAD.to_owned(),
                        key: thread_id,
                        error,
                        generation,
                    })
                    .await
                    .is_err()
                {
                    return Err(SessionOutcome::Closed);
                }
            }
            ActiveStream::PanelRequests => {
                if state.panel_request_id.as_ref() == Some(&request_id) {
                    state.panel_request_id = None;
                }
                if events_tx
                    .send(ClientEvent::StreamEnded {
                        tag: TAG_PANELS_REQUESTS.to_owned(),
                        key: String::new(),
                        error,
                        generation: None,
                    })
                    .await
                    .is_err()
                {
                    return Err(SessionOutcome::Closed);
                }
            }
            ActiveStream::Annotations(project_id) => {
                if let Some(slot) = state.annotation_subs.get_mut(&project_id)
                    && slot.as_ref() == Some(&request_id)
                {
                    *slot = None;
                }
                if events_tx
                    .send(ClientEvent::StreamEnded {
                        tag: TAG_ANNOTATIONS_SUBSCRIBE.to_owned(),
                        key: project_id,
                        error,
                        generation: None,
                    })
                    .await
                    .is_err()
                {
                    return Err(SessionOutcome::Closed);
                }
            }
            ActiveStream::Generic { .. } => {}
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> DriverState {
        let base = url::Url::parse("http://127.0.0.1:9").unwrap_or_else(|e| panic!("{e}"));
        DriverState::new(
            ServerConfig {
                http_base_url: base,
                credential: Credential::Bearer("test".into()),
            },
            Arc::new(RwLock::new(None)),
            reqwest::Client::new(),
        )
    }

    #[test]
    fn only_never_connected_background_dials_get_long_ios_backoff() {
        let mut state = state();
        state.subscribe_from("t".into(), None, 1, 1);
        for _ in 0..11 {
            state.next_backoff(true);
        }
        let background = Duration::from_secs(225)..=Duration::from_secs(300);
        assert!(background.contains(&state.next_backoff(true).1));
        assert_eq!(state.next_backoff(false).1, Duration::from_secs(10));

        state.rank("t", 0);
        assert!(state.next_backoff(true).1 <= Duration::from_secs(10));
        state.rank("t", 1);
        assert!(background.contains(&state.next_backoff(true).1));

        state.connected();
        for _ in 0..16 {
            assert!(state.next_backoff(true).1 <= Duration::from_secs(10));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_inbound_frames_defer_the_keepalive_ping() {
        use futures::FutureExt;
        use yawc::{Options, Role, WebSocket};

        let (client, peer) = tokio::io::duplex(4096);
        let client =
            WebSocket::from_stream(client, Role::Client, Options::default()).expect("client");
        let mut peer =
            WebSocket::from_stream(peer, Role::Server, Options::default()).expect("peer");
        let (commands, mut rx) = mpsc::unbounded_channel();
        let (events, _events_rx) = mpsc::channel(1);
        let mut state = state();
        let mut session = std::pin::pin!(run_session(&mut state, client, &mut rx, &events));
        assert!(futures::poll!(&mut session).is_pending());

        tokio::time::advance(PING_INTERVAL / 2).await;
        peer.send(Frame::text(r#"{"_tag":"Pong"}"#))
            .await
            .expect("pong");
        assert!(futures::poll!(&mut session).is_pending());
        tokio::time::advance(PING_INTERVAL / 2).await;
        assert!(futures::poll!(&mut session).is_pending());
        assert!(
            peer.next().now_or_never().is_none(),
            "pong deferred the ping"
        );

        commands
            .send(Command::SubscribeServerConfig)
            .expect("subscribe");
        assert!(futures::poll!(&mut session).is_pending());
        let request = peer
            .next()
            .now_or_never()
            .flatten()
            .expect("outbound request");
        assert!(String::from_utf8_lossy(request.payload()).contains(TAG_SUBSCRIBE_SERVER_CONFIG));
        tokio::time::advance(PING_INTERVAL / 2).await;
        assert!(futures::poll!(&mut session).is_pending());
        let ping = peer
            .next()
            .now_or_never()
            .flatten()
            .expect("request must not defer ping");
        assert_eq!(ping.payload().as_ref(), br#"{"_tag":"Ping"}"#);
    }

    /// A store's cursor is the only one for its thread: a thread it forgot and keeps again
    /// starts cold, never from a sequence remembered from an earlier subscription.
    #[test]
    fn a_store_owned_thread_never_resumes_from_a_remembered_cursor() {
        let mut state = state();
        state.thread_last_sequences.insert("t".into(), 7);
        state.subscribe_from("t".into(), Some(5), 1, 1);
        state.set_cursor("t", 9);
        state.handle_offline_command(Command::UnsubscribeThread("t".into()));
        assert!(
            !state.thread_last_sequences.contains_key("t"),
            "no cursor kept"
        );
        state.subscribe_from("t".into(), None, 1, 2);
        assert_eq!(
            state.thread_subs.get("t").and_then(|s| s.after_sequence),
            None
        );
    }

    #[tokio::test]
    async fn pause_interrupts_streams_and_preserves_the_committed_cursor() {
        let mut state = state();
        state.subscribe_from("visible".into(), Some(4), 0, 3);
        let mut frames = Vec::new();
        let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
            frames.push(frame);
            Ok::<_, WebSocketError>(frames)
        });
        let mut sink = std::pin::pin!(sink);
        send_thread_subscribe(&mut state, "visible", &mut sink)
            .await
            .expect("subscribe");
        let (done, _receipt) = oneshot::channel();
        assert!(matches!(
            pause_transport(&mut state, &mut sink, done).await,
            SessionOutcome::Paused(_)
        ));
        state.clear_active_streams();
        assert!(state.paused);
        state.handle_offline_command(Command::Resume);
        assert!(!state.paused);
        restore_subscriptions_and_pending(&mut state, &mut sink)
            .await
            .expect("restore");
        let frames: Vec<_> = frames
            .iter()
            .map(|frame| String::from_utf8_lossy(frame.payload()))
            .collect();
        assert!(frames[1].contains("Interrupt"));
        assert!(frames[2].contains("Eof"));
        assert!(frames[3].contains(r#""changesAfterSequence":4"#));
        assert!(frames[3].contains(r#""acceptLivePreviews":true"#));
    }

    /// What `send_thread_subscribe` records when a subscribe goes out.
    fn sent(state: &mut DriverState, id: &str) {
        if let Some(sub) = state.thread_subs.get_mut(id) {
            sub.request_id = Some(RequestId::Number(1));
            sub.opening = sub.store_owned;
            sub.waiting = false;
        }
    }

    /// The open thread never waits; background threads open two at a time, and a slot frees
    /// when an opening's `synchronized` comes. While the open thread catches up, no background
    /// thread starts.
    #[test]
    fn background_threads_open_two_at_a_time() {
        let mut state = state();
        for (id, rank) in [("a", 1), ("b", 2), ("c", 3)] {
            state.subscribe_from(id.into(), None, rank, 1);
        }
        assert!(state.may_open("a"));
        sent(&mut state, "a");
        sent(&mut state, "b");
        assert!(!state.may_open("c"), "both slots taken");
        state.subscribe_from("open".into(), None, 0, 1);
        assert!(state.may_open("open"), "the open thread never waits");
        sent(&mut state, "open");
        state.opened("a");
        assert!(state.admit_due, "a slot freed");
        assert!(!state.may_open("c"), "the open thread catches up first");
        state.admit_due = false;
        state.opened("open");
        assert!(
            state.admit_due && state.may_open("c"),
            "then the background goes"
        );
    }

    /// On a new session the open thread and the background threads all wait: only the open
    /// thread goes out, and the background follows once it caught up.
    #[test]
    fn after_a_reconnect_the_open_thread_catches_up_alone() {
        let mut state = state();
        for (id, rank) in [("open", 0), ("a", 1), ("b", 2)] {
            state.subscribe_from(id.into(), Some(5), rank, 1);
        }
        let mut went = vec![];
        for id in state.thread_ids_by_recency() {
            if state.may_open(&id) {
                sent(&mut state, &id);
                went.push(id);
            }
        }
        assert_eq!(went, ["open"]);
        state.opened("open");
        assert!(state.may_open("a") && state.may_open("b"));
    }

    /// A stream the server ended is not sent again by the queue; asking again re-queues it
    /// and updates its cursor and generation.
    #[test]
    fn an_ended_stream_waits_until_asked_again() {
        let mut state = state();
        state.subscribe_from("t".into(), Some(3), 1, 1);
        sent(&mut state, "t");
        if let Some(sub) = state.thread_subs.get_mut("t") {
            sub.request_id = None;
            sub.opening = false;
        }
        assert!(
            !state.thread_subs.get("t").is_some_and(|s| s.waiting),
            "parked"
        );
        state.rank("t", 2);
        assert!(
            !state.thread_subs.get("t").is_some_and(|s| s.waiting),
            "a new rank is not a request"
        );
        assert!(
            state.subscribe_from("t".into(), Some(9), 1, 2).0,
            "asked again"
        );
        let sub = state.thread_subs.get("t").unwrap_or_else(|| panic!("sub"));
        assert!(sub.waiting);
        assert_eq!(
            sub.after_sequence,
            Some(9),
            "updated cursor on existing store-owned entry"
        );
        assert_eq!(sub.generation, Some(2), "updated generation");

        // Asking again with `None` clears the stale cursor so a fresh snapshot is requested.
        assert!(state.subscribe_from("t".into(), None, 0, 3).0);
        let sub = state.thread_subs.get("t").unwrap_or_else(|| panic!("sub"));
        assert_eq!(
            sub.after_sequence, None,
            "clearing cursor on existing store-owned entry"
        );
        assert_eq!(sub.generation, Some(3));
    }

    /// Replacing a live store-owned stream with a new generation updates `sub.generation`,
    /// removes the superseded stream from `in_flight_streams`, interrupts the old request,
    /// and opens a new stream stamped with the new generation so live events are never dropped.
    #[tokio::test]
    async fn subscribe_from_with_new_generation_replaces_live_stream() {
        let mut state = state();
        let mut frames = Vec::new();
        let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
            frames.push(frame);
            Ok::<_, WebSocketError>(frames)
        });
        let mut sink = std::pin::pin!(sink);

        // Start a live stream on generation 1.
        handle_online_command(
            &mut state,
            Command::SubscribeThreadFrom {
                thread_id: "t".into(),
                after: Some(10),
                priority: 1,
                generation: 1,
            },
            &mut sink,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let old_req = state
            .thread_subs
            .get("t")
            .and_then(|s| s.request_id.clone())
            .unwrap_or_else(|| panic!("first request id"));
        assert!(state.in_flight_streams.contains_key(&old_req));

        // Same generation re-rank keeps the live stream untouched (no Interrupt sent).
        handle_online_command(
            &mut state,
            Command::SubscribeThreadFrom {
                thread_id: "t".into(),
                after: Some(10),
                priority: 0,
                generation: 1,
            },
            &mut sink,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            state
                .thread_subs
                .get("t")
                .and_then(|s| s.request_id.clone()),
            Some(old_req.clone()),
            "same generation keeps live stream"
        );

        // New generation supersedes the live stream: interrupts old_req, starts new_req with gen 2.
        handle_online_command(
            &mut state,
            Command::SubscribeThreadFrom {
                thread_id: "t".into(),
                after: None,
                priority: 0,
                generation: 2,
            },
            &mut sink,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let sub = state.thread_subs.get("t").unwrap_or_else(|| panic!("sub"));
        assert_eq!(sub.generation, Some(2));
        assert_eq!(sub.after_sequence, None);
        let new_req = sub
            .request_id
            .clone()
            .unwrap_or_else(|| panic!("new request id"));
        assert_ne!(new_req, old_req, "allocated a fresh request id");
        assert!(
            !state.in_flight_streams.contains_key(&old_req),
            "old stream removed from in_flight_streams"
        );
        assert!(matches!(
            state.in_flight_streams.get(&new_req),
            Some(ActiveStream::Thread {
                thread_id,
                generation: Some(2),
            }) if thread_id == "t"
        ));
        let sent_texts: Vec<String> = frames
            .iter()
            .map(|f| String::from_utf8_lossy(f.payload()).into_owned())
            .collect();
        assert!(
            sent_texts.iter().any(|text| text.contains("Interrupt")),
            "old stream was interrupted on the wire: {sent_texts:?}"
        );
    }

    /// A thread's `synchronized`, arriving as an ordinary stream chunk, frees its slot and the
    /// next waiting thread's subscribe goes out. (The raw chunk path once skipped this, so
    /// only the first two background threads ever caught up.)
    #[tokio::test]
    async fn a_synchronized_chunk_admits_the_next_waiting_thread() {
        let mut state = state();
        for (id, rank) in [("a", 1), ("b", 2), ("c", 3)] {
            state.subscribe_from(id.into(), None, rank, 7);
        }
        sent(&mut state, "a");
        sent(&mut state, "b");
        let request_id = RequestId::Number(1);
        state.in_flight_streams.insert(
            request_id.clone(),
            ActiveStream::Thread {
                thread_id: "a".into(),
                generation: Some(7),
            },
        );
        let mut frames = Vec::new();
        let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
            frames.push(frame);
            Ok::<_, WebSocketError>(frames)
        });
        let mut sink = std::pin::pin!(sink);
        let (events_tx, mut events_rx) = mpsc::channel(16);
        let synchronized = RawValue::from_string(r#"{"kind":"synchronized"}"#.into())
            .unwrap_or_else(|e| panic!("{e}"));
        let frame = IncomingServerFrame::Chunk {
            request_id,
            values: vec![synchronized],
        };
        let timing = MessageTiming {
            started_at: std::time::Instant::now(),
            bytes: 0,
        };
        let mut missed = 0;
        let handled = handle_incoming_frame(
            &mut state,
            frame,
            &mut sink,
            &events_tx,
            &mut missed,
            timing,
        )
        .await;
        assert!(handled.is_ok());
        assert!(
            matches!(
                events_rx.try_recv(),
                Ok(ClientEvent::Thread {
                    generation: Some(7),
                    ..
                })
            ),
            "the marker reached the app with its subscription generation"
        );
        assert!(
            state
                .thread_subs
                .get("c")
                .is_some_and(|s| s.request_id.is_some()),
            "the waiting thread was sent"
        );
    }

    /// A replacement window committed at a lower sequence (a restored server) moves the
    /// resume cursor down, so a reconnect does not skip the changes after it.
    #[test]
    fn a_lower_committed_cursor_wins() {
        let mut state = state();
        state.subscribe_from("t".into(), Some(1_000), 1, 1);
        state.set_cursor("t", 500);
        assert_eq!(
            state.thread_subs.get("t").and_then(|s| s.after_sequence),
            Some(500)
        );
    }

    /// A new session subscribes the store's ranks first (the open thread is 0).
    #[test]
    fn a_new_session_subscribes_by_rank_then_recency() {
        let mut state = state();
        state.subscribe_from("background".into(), None, 3, 1);
        state.subscribe_from("open".into(), None, 0, 2);
        state.handle_offline_command(Command::SubscribeThread("plain".into()));
        assert_eq!(
            state.thread_ids_by_recency(),
            ["open", "background", "plain"]
        );
    }

    /// Failure (6): a decode error on a plain thread stream marks it stale, prevents later valid
    /// events from advancing its cursor, and forces the next subscribe/reconnect to omit
    /// `afterSequence` until an authoritative snapshot arrives.
    #[tokio::test]
    async fn malformed_plain_stream_item_freezes_cursor_until_authoritative_snapshot() {
        let mut state = state();
        let mut frames = Vec::new();
        let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
            frames.push(frame);
            Ok::<_, WebSocketError>(frames)
        });
        let mut sink = std::pin::pin!(sink);
        let (events_tx, mut events_rx) = mpsc::channel(16);

        handle_online_command(
            &mut state,
            Command::SubscribeThread("t-malformed".into()),
            &mut sink,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let req_id = state
            .thread_subs
            .get("t-malformed")
            .and_then(|s| s.request_id.clone())
            .unwrap_or_else(|| panic!("request id"));

        let timing = MessageTiming {
            started_at: std::time::Instant::now(),
            bytes: 0,
        };
        let mut missed = 0;

        // Valid seq 20 advances cursor to 20.
        let seq20 = RawValue::from_string(
            r#"{"kind":"event","sequence":20,"event":{"type":"custom.noop","payload":null}}"#
                .into(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            handle_incoming_frame(
                &mut state,
                IncomingServerFrame::Chunk {
                    request_id: req_id.clone(),
                    values: vec![seq20],
                },
                &mut sink,
                &events_tx,
                &mut missed,
                timing,
            )
            .await
            .is_ok(),
            "seq 20 handled"
        );
        assert_eq!(
            state
                .thread_subs
                .get("t-malformed")
                .and_then(|s| s.after_sequence),
            Some(20),
            "cursor advances on valid event before decode error"
        );

        // Malformed seq 21 fails decode, clears cursor, marks stale, and emits ThreadStale.
        let malformed21 = RawValue::from_string(r#"{"kind":"event","sequence":"bad"}"#.into())
            .unwrap_or_else(|e| panic!("{e}"));
        let valid24 = RawValue::from_string(
            r#"{"kind":"event","sequence":24,"event":{"type":"custom.noop","payload":null}}"#
                .into(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            handle_incoming_frame(
                &mut state,
                IncomingServerFrame::Chunk {
                    request_id: req_id,
                    values: vec![malformed21, valid24],
                },
                &mut sink,
                &events_tx,
                &mut missed,
                timing,
            )
            .await
            .is_ok(),
            "chunk with malformed 21 and valid 24 handled"
        );
        let sub = state
            .thread_subs
            .get("t-malformed")
            .unwrap_or_else(|| panic!("sub"));
        assert!(sub.stale, "malformed item must mark stream stale");
        assert_eq!(
            sub.after_sequence, None,
            "valid seq 24 after malformed seq 21 must not advance cursor to 24"
        );
        assert!(
            !state.thread_last_sequences.contains_key("t-malformed"),
            "last sequence cache cleared while stale"
        );

        let mut saw_stale = false;
        let mut saw_24 = false;
        while let Ok(ev) = events_rx.try_recv() {
            match ev {
                ClientEvent::ThreadStale { thread_id, .. } if thread_id == "t-malformed" => {
                    saw_stale = true;
                }
                ClientEvent::Thread {
                    thread_id,
                    item: OrchestrationV2ThreadStreamItem::Event2(ev),
                    ..
                } if thread_id == "t-malformed" && ev.sequence == 24 => {
                    saw_24 = true;
                }
                _ => {}
            }
        }
        assert!(saw_stale, "ThreadStale emitted for plain stream");
        assert!(saw_24, "valid seq 24 still delivered");

        // Reconnect requests a fresh snapshot (afterSequence omitted), not afterSequence: 24.
        state.clear_active_streams();
        let mut frames = Vec::new();
        {
            let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
                frames.push(frame);
                Ok::<_, WebSocketError>(frames)
            });
            let mut sink = std::pin::pin!(sink);
            restore_subscriptions_and_pending(&mut state, &mut sink)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let sent: Vec<Value> = frames
            .iter()
            .filter_map(|f| serde_json::from_slice(f.payload()).ok())
            .collect();
        let resub = sent
            .iter()
            .find(|v| v["tag"] == TAG_SUBSCRIBE_THREAD)
            .unwrap_or_else(|| panic!("resubscribe sent: {sent:?}"));
        assert!(
            resub["payload"].get("afterSequence").is_none(),
            "reconnect after decode error must request fresh snapshot, got {resub}"
        );
    }

    /// Store-owned streams keep their last committed cursor (`changesAfterSequence`) across a
    /// generic decode error so the driver never defeats the store cursor or forces a cache wipe.
    #[tokio::test]
    async fn malformed_store_owned_stream_preserves_store_cursor_on_reconnect() {
        let mut state = state();
        let mut frames = Vec::new();
        let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
            frames.push(frame);
            Ok::<_, WebSocketError>(frames)
        });
        let mut sink = std::pin::pin!(sink);
        let (events_tx, mut events_rx) = mpsc::channel(16);

        handle_online_command(
            &mut state,
            Command::SubscribeThreadFrom {
                thread_id: "t-store".into(),
                after: Some(20),
                priority: 0,
                generation: 1,
            },
            &mut sink,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let req_id = state
            .thread_subs
            .get("t-store")
            .and_then(|s| s.request_id.clone())
            .unwrap_or_else(|| panic!("request id"));

        let timing = MessageTiming {
            started_at: std::time::Instant::now(),
            bytes: 0,
        };
        let mut missed = 0;

        let malformed21 = RawValue::from_string(r#"{"kind":"event","sequence":"bad"}"#.into())
            .unwrap_or_else(|e| panic!("{e}"));
        let valid24 = RawValue::from_string(
            r#"{"kind":"event","sequence":24,"event":{"type":"custom.noop","payload":null}}"#
                .into(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            handle_incoming_frame(
                &mut state,
                IncomingServerFrame::Chunk {
                    request_id: req_id,
                    values: vec![malformed21, valid24],
                },
                &mut sink,
                &events_tx,
                &mut missed,
                timing,
            )
            .await
            .is_ok(),
            "store-owned chunk with malformed 21 and valid 24 handled"
        );
        let sub = state
            .thread_subs
            .get("t-store")
            .unwrap_or_else(|| panic!("sub"));
        assert!(
            !sub.stale,
            "driver must not mark store-owned stream stale and override its cursor"
        );
        assert_eq!(
            sub.after_sequence,
            Some(20),
            "store-owned stream retains last committed cursor 20"
        );

        let mut saw_stale = false;
        while let Ok(ev) = events_rx.try_recv() {
            if matches!(
                ev,
                ClientEvent::ThreadStale {
                    ref thread_id,
                    generation: Some(1)
                } if thread_id == "t-store"
            ) {
                saw_stale = true;
            }
        }
        assert!(
            saw_stale,
            "ThreadStale emitted so the store can freeze its committed cursor"
        );

        // Reconnect preserves `changesAfterSequence: 20` instead of wiping cached history.
        state.clear_active_streams();
        let mut frames = Vec::new();
        {
            let sink = futures::sink::unfold(&mut frames, |frames, frame: Frame| async move {
                frames.push(frame);
                Ok::<_, WebSocketError>(frames)
            });
            let mut sink = std::pin::pin!(sink);
            restore_subscriptions_and_pending(&mut state, &mut sink)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let sent: Vec<Value> = frames
            .iter()
            .filter_map(|f| serde_json::from_slice(f.payload()).ok())
            .collect();
        let resub = sent
            .iter()
            .find(|v| v["tag"] == TAG_SUBSCRIBE_THREAD)
            .unwrap_or_else(|| panic!("resubscribe sent: {sent:?}"));
        assert_eq!(
            resub["payload"].get("changesAfterSequence"),
            Some(&serde_json::json!(20)),
            "store-owned reconnect after decode error must preserve committed cursor 20, got {resub}"
        );
        assert!(
            resub["payload"].get("afterSequence").is_none(),
            "store-owned reconnect must use changesAfterSequence, got {resub}"
        );
    }

    /// `dispatchCommand` calls with a non-empty `commandId` keep the same-ID idempotent transport
    /// retry contract across clients (including Desktop and iPhone); commands without a `commandId`
    /// or non-dispatch calls are never retried.
    #[test]
    fn dispatch_commands_keep_same_id_idempotent_retry_contract() {
        let make = |tag: &str, payload: Value| PendingCall {
            tag: tag.to_owned(),
            payload,
            reply: oneshot::channel().0,
            attempts: 0,
        };
        assert!(
            make(
                TAG_DISPATCH_COMMAND,
                serde_json::json!({
                    "type": "runtime-request.respond",
                    "commandId": "cmd-q-ans",
                    "threadId": "t-1",
                    "requestId": "req-q-1",
                    "answers": { "q1": "synthetic-choice" }
                })
            )
            .retry_safe(),
            "question answer with commandId uses same-ID idempotent retry contract"
        );
        assert!(
            make(
                TAG_DISPATCH_COMMAND,
                serde_json::json!({
                    "type": "thread.user-input.dismiss",
                    "commandId": "cmd-q-skip",
                    "threadId": "t-1",
                    "requestId": "req-q-1"
                })
            )
            .retry_safe(),
            "question dismissal with commandId uses same-ID idempotent retry contract"
        );
        assert!(
            make(
                TAG_DISPATCH_COMMAND,
                serde_json::json!({
                    "type": "runtime-request.respond",
                    "commandId": "cmd-appr",
                    "threadId": "t-1",
                    "requestId": "req-a-1",
                    "decision": "accept"
                })
            )
            .retry_safe(),
            "approval decisions keep same-ID idempotent retry contract"
        );
        assert!(
            make(
                TAG_DISPATCH_COMMAND,
                serde_json::json!({
                    "type": "message.dispatch",
                    "commandId": "cmd-msg",
                    "threadId": "t-1"
                })
            )
            .retry_safe(),
            "message sends remain retry-safe"
        );
        assert!(
            !make(
                TAG_DISPATCH_COMMAND,
                serde_json::json!({
                    "type": "runtime-request.respond",
                    "commandId": "",
                    "threadId": "t-1",
                    "requestId": "req-q-1",
                    "answers": { "q1": "synthetic-choice" }
                })
            )
            .retry_safe(),
            "empty commandId is never retry-safe"
        );
        assert!(
            !make(
                "test.mutate",
                serde_json::json!({ "commandId": "cmd-non-dispatch" })
            )
            .retry_safe(),
            "non-dispatch calls are never retry-safe"
        );
    }

    #[tokio::test]
    async fn handle_v3_chunk_preserves_order_of_mixed_json_and_live_items() {
        struct NoopSink;
        impl FrameSink for NoopSink {
            async fn send_client_frame(&mut self, _frame: &FromClient) -> Result<(), String> {
                Ok(())
            }
        }

        let mut state = state();
        let req_id = RequestId::Number(42);
        state.in_flight_streams.insert(
            req_id.clone(),
            ActiveStream::Thread {
                thread_id: "t-1".to_owned(),
                generation: Some(1),
            },
        );
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let mut sink = NoopSink;
        let items = vec![
            conn_proto::StreamChunkItem::JsonBytes(br#"{"kind":"synchronized"}"#.to_vec()),
            conn_proto::StreamChunkItem::Live(conn_proto::LiveFrame::Replace {
                thread_id: "t-1".to_owned(),
                item_id: "item-1".to_owned(),
                run_id: Some("run-1".to_owned()),
                kind: conn_proto::TurnItemKind::AssistantMessage,
                ordinal: Some(1),
                epoch: 1,
                text: "Hello live".to_owned(),
                item_shell_json: None,
            }),
        ];

        assert!(
            handle_v3_chunk(
                &mut state,
                req_id,
                items,
                &mut sink,
                &events_tx,
                MessageTiming {
                    started_at: std::time::Instant::now(),
                    bytes: 0,
                },
            )
            .await
            .is_ok(),
            "handle_v3_chunk must succeed"
        );

        let first = events_rx.recv().await.expect("first event");
        let second = events_rx.recv().await.expect("second event");
        assert!(
            matches!(
                first,
                ClientEvent::Thread {
                    item: conn_state::ThreadStreamItem::Synchronized(_),
                    ..
                }
            ),
            "JsonBytes(Synchronized) must be dispatched BEFORE Live(Replace), got {first:?}"
        );
        assert!(
            matches!(
                second,
                ClientEvent::Thread {
                    item: conn_state::ThreadStreamItem::LivePreview(_),
                    ..
                }
            ),
            "Live(Replace) must arrive AFTER Synchronized, got {second:?}"
        );
    }

    #[test]
    fn should_try_quic_follows_the_advertisement_and_the_preference() {
        if quic_env_override() == Some(false) {
            return;
        }
        let mut discovery = EnvironmentDiscovery {
            environment_id: "env-1".to_owned(),
            binary_protocol_version: Some(3),
            quic: Some(quic_info()),
        };
        for (preference, expected) in [
            (ProtocolPreference::Auto, true),
            (ProtocolPreference::QuicThenBinaryWsV3, true),
            (ProtocolPreference::BinaryWsV3, false),
            (ProtocolPreference::JsonWsV2, false),
        ] {
            assert_eq!(
                should_try_quic(preference, Some(&discovery)),
                expected,
                "{preference:?}"
            );
        }
        discovery.quic = None;
        assert!(
            !should_try_quic(ProtocolPreference::Auto, Some(&discovery)),
            "no advertised QUIC endpoint"
        );
        assert!(
            !should_try_quic(ProtocolPreference::Auto, None),
            "no descriptor"
        );
    }

    fn quic_info() -> conn_proto::QuicEndpointInfo {
        conn_proto::QuicEndpointInfo {
            port: 3773,
            cert_sha256: "a".repeat(64),
            alpn: "conn-v3".to_owned(),
        }
    }

    /// Only `1012` reconnects at once (and forgets the negative UDP hint), and only `1008` with the
    /// exact reason withdraws access.
    #[test]
    fn a_quic_close_maps_to_restart_revocation_or_an_ordinary_disconnect() {
        #[derive(Debug, PartialEq)]
        enum Want {
            Restart,
            Revoked,
            Ordinary,
        }
        let closed = |code: u32, reason: &'static str| {
            Some(quinn::ConnectionError::ApplicationClosed(
                quinn::ApplicationClose {
                    error_code: code.into(),
                    reason: reason.into(),
                },
            ))
        };
        for (reason, want) in [
            (closed(1012, "service restart"), Want::Restart),
            (closed(1008, "access revoked"), Want::Revoked),
            (closed(1008, "invalid credential"), Want::Ordinary),
            (closed(1008, "access revoked."), Want::Ordinary),
            (closed(1008, ""), Want::Ordinary),
            (closed(1000, "access revoked"), Want::Ordinary),
            (closed(1011, "service restart"), Want::Ordinary),
            (Some(quinn::ConnectionError::TimedOut), Want::Ordinary),
            (Some(quinn::ConnectionError::Reset), Want::Ordinary),
            (None, Want::Ordinary),
        ] {
            let mut state = state();
            let base = state.config.http_base_url.clone();
            state.udp_negative_hint = Some(UdpNegativeHint::new(&base, &quic_info()));
            let outcome = quic_close_outcome(&mut state, reason.as_ref(), "lost".to_owned());
            let got = match outcome {
                SessionOutcome::ReconnectNow => Want::Restart,
                SessionOutcome::Disconnected(_) if state.access_revoked => Want::Revoked,
                SessionOutcome::Disconnected(error) => {
                    assert_eq!(error, "lost", "{reason:?} keeps the original error");
                    Want::Ordinary
                }
                SessionOutcome::Paused(_) | SessionOutcome::Closed => {
                    panic!("{reason:?} neither pauses nor closes the client")
                }
            };
            assert_eq!(got, want, "{reason:?}");
            assert_eq!(
                state.udp_negative_hint.is_none(),
                want == Want::Restart,
                "{reason:?}: only a restart clears the negative UDP hint"
            );
        }
    }
}
