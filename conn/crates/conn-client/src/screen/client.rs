//! Remote Control for VMs and host Macs, plus Conn Server screen sharing.
//!
//! [`connect_screen`] opens the socket and splits it into a [`ScreenSession`]: an event
//! receiver ([`ScreenClientEvent`]: control messages, `avcC` records and access units, then
//! one final [`ScreenClientEvent::Closed`]) and a cloneable [`ScreenCommandSender`].
//!
//! Pointer moves are coalesced: the sender keeps only the newest `move` in one slot, so hover
//! traffic never queues behind clicks and keys, and a click is never sent before a move that
//! happened earlier. Every other message keeps its order. A command other than a move, a ping
//! or a keyframe request that does not fit the queue tears the socket down at once: it may be a
//! key or button release, and the server releases everything when the socket goes.
//!
//! Check the descriptor against the Hub instance ID or node name before sending a single-use token.

mod udp;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use screen_transport::{Barrier, MAX_PACKET, Offer, Packet};
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};
use url::Url;
use yawc::{Frame, OpCode, WebSocketError};

use super::protocol::{
    MAX_SCREEN_FRAME_BYTES, PointerKind, ScreenClientMessage, ScreenServerMessage, ScreenTag,
    encode_text, split_tagged,
};
use crate::Connection;

/// Keep a slow host from delaying discovery of other screens.
pub const SCREEN_STATUS_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the descriptor and WebSocket handshake together may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Events waiting for the consumer before deltas are dropped.
const EVENT_CAPACITY: usize = 64;
/// Commands waiting for the socket before [`ScreenCommandSender::send`] refuses more.
const COMMAND_CAPACITY: usize = 256;
/// How often the client pings while the socket is quiet.
const PING_INTERVAL: Duration = Duration::from_secs(15);
/// Silence after which the socket counts as dead: no video, no pong.
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// The server's close code for a revoked or expired session.
pub const CLOSE_REVOKED: u16 = 4401;
/// The server's close code when the helper went away; reconnecting may work.
pub const CLOSE_HELPER_GONE: u16 = 1011;

/// The guest stopped sharing its screen.
pub const CLOSE_SCREEN_DISABLED: u16 = 4403;
/// Remote Control closes the previous viewer when a new one joins.
pub const CLOSE_REPLACED: u16 = 4409;

/// `GET /api/screen/status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenStatusResponse {
    /// The server can serve the screen view (macOS).
    pub available: bool,
    /// `screen.json` turns it on.
    pub enabled: bool,
    /// The helper's socket is there.
    #[serde(default)]
    pub socket_present: bool,
    #[serde(default)]
    pub protocol_version: Option<u32>,
}

impl ScreenStatusResponse {
    /// Whether a client may open the stream: available and enabled.
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        self.available && self.enabled
    }
}

/// Outcome of probing a server's `GET /api/screen/status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScreenProbeOutcome {
    /// `available && enabled`: ready to open a screen stream.
    Usable(ScreenStatusResponse),
    /// The server cannot serve a screen right now.
    Rejected(ScreenProbeRejection),
}

/// Why a candidate environment cannot serve a screen right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenProbeRejection {
    /// The server returned 404 (no screen view route) or could not serve screen status.
    NoScreenView,
    /// `GET /api/screen/status` reported `available == false` or `enabled == false`.
    ScreenSharingOff,
    /// The server refused credentials or scope (401/403), or no bearer was held.
    NotAuthorized,
    /// The status probe did not finish within [`SCREEN_STATUS_TIMEOUT`].
    TimedOut,
}

impl ScreenProbeOutcome {
    /// Classifies the result of [`fetch_screen_status`] into a usable status or rejection reason.
    #[must_use]
    pub fn from_result(result: Result<ScreenStatusResponse, ScreenClientError>) -> Self {
        match result {
            Ok(status) if status.is_usable() => Self::Usable(status),
            Ok(_) => Self::Rejected(ScreenProbeRejection::ScreenSharingOff),
            Err(
                ScreenClientError::HostUnauthorized
                | ScreenClientError::Forbidden
                | ScreenClientError::NoBearer,
            ) => Self::Rejected(ScreenProbeRejection::NotAuthorized),
            Err(ScreenClientError::Timeout) => Self::Rejected(ScreenProbeRejection::TimedOut),
            Err(_) => Self::Rejected(ScreenProbeRejection::NoScreenView),
        }
    }
}

/// Why a status probe or a connection failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScreenClientError {
    #[error("no bearer token for this environment yet")]
    NoBearer,
    #[error("screen sharing is turned off on this server, or this session may not watch it")]
    Forbidden,
    #[error("screen helper is not running on this Mac")]
    HelperUnavailable,
    #[error("too many viewers are watching this screen")]
    Busy,
    #[error("expected environment {expected}, but {actual} answered")]
    EnvironmentMismatch { expected: String, actual: String },
    #[error("could not confirm the server is environment {expected}")]
    EnvironmentUnverified { expected: String },
    #[error("no trusted environment id for this server yet")]
    NoExpectedEnvironment,
    #[error("the server refused this session's credentials")]
    HostUnauthorized,
    #[error("invalid screen url: {0}")]
    InvalidUrl(String),
    #[error("Remote Control refused the token")]
    Unauthorized,
    #[error("not available")]
    Unavailable,
    #[error("expected instance {expected}, but instance {actual} answered")]
    InstanceMismatch { expected: i64, actual: i64 },
    #[error("invalid Remote Control descriptor")]
    InvalidDescriptor,
    #[error("timed out")]
    Timeout,
    #[error("server answered HTTP {0}")]
    Http(u16),
    #[error("connection failed: {0}")]
    Connection(String),
}

impl ScreenClientError {
    fn from_host_status(status: u16) -> Self {
        match status {
            401 => Self::HostUnauthorized,
            403 => Self::Forbidden,
            404 => Self::Unavailable,
            502 => Self::HelperUnavailable,
            503 => Self::Busy,
            other => Self::Http(other),
        }
    }

    fn from_status(status: u16) -> Self {
        match status {
            401 => Self::Unauthorized,
            403 | 404 => Self::Unavailable,
            other => Self::Http(other),
        }
    }
}

/// How the socket ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenCloseReason {
    /// The WebSocket close code, when the server sent one.
    pub code: Option<u16>,
    pub reason: String,
}

impl ScreenCloseReason {
    fn local(reason: impl Into<String>) -> Self {
        Self {
            code: None,
            reason: reason.into(),
        }
    }

    /// A known close ends automatic reconnects. Other closes require a fresh Hub decision.
    #[must_use]
    pub const fn terminal_message(&self) -> Option<&'static str> {
        match self.code {
            Some(CLOSE_REPLACED) => Some("taken over by another viewer"),
            Some(CLOSE_REVOKED) => Some("access removed"),
            Some(CLOSE_SCREEN_DISABLED) => Some("not available"),
            _ => None,
        }
    }

    /// The session was revoked or expired.
    #[must_use]
    pub const fn is_revoked(&self) -> bool {
        matches!(self.code, Some(CLOSE_REVOKED))
    }
}

/// One thing the socket delivered.
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenClientEvent {
    Control(ScreenServerMessage),
    /// An `avcC` record ([`ScreenTag::AvcConfig`]) or an access unit, without its tag byte.
    Video {
        tag: ScreenTag,
        payload: Bytes,
    },
    /// The last event: the socket is gone.
    Closed(ScreenCloseReason),
}

/// Why [`ScreenCommandSender::send`] refused a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScreenSendError {
    #[error("the screen socket is closed")]
    Closed,
    #[error("too many screen commands are waiting")]
    Full,
}

/// An open screen socket.
#[derive(Debug)]
pub struct ScreenSession {
    pub events: mpsc::Receiver<ScreenClientEvent>,
    pub commands: ScreenCommandSender,
}

/// Sends [`ScreenClientMessage`]s. Cheap to clone; never blocks.
#[derive(Clone, Debug)]
pub struct ScreenCommandSender {
    shared: Arc<Outbox>,
    tx: mpsc::Sender<Sequenced>,
}

/// A command and its place in the order the caller sent them.
#[derive(Debug)]
struct Sequenced {
    seq: u64,
    message: ScreenClientMessage,
}

/// What the sender and the writer share.
#[derive(Debug, Default)]
struct Outbox {
    next_seq: AtomicU64,
    udp: AtomicBool,
    packets_resent: AtomicU64,
    frames_needing_keyframe: AtomicU64,
    /// The newest pointer move not sent yet.
    pending_move: Mutex<Option<Sequenced>>,
    move_ready: Notify,
    closed: AtomicBool,
    /// Wakes the writer to close the socket.
    close: Notify,
    /// Tears the socket down without flushing: a command that may not be lost did not fit.
    abort: Notify,
}

/// Transport observations since the previous sample on this session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenTransportStats {
    /// True between the UDP ready and stop barriers.
    pub udp: bool,
    /// Received packets marked as retransmissions.
    pub packets_resent: u64,
    /// Frame losses that exhausted the repair window.
    pub frames_needing_keyframe: u64,
}

impl ScreenCommandSender {
    /// Read the current carrier and consume the interval counters.
    #[must_use]
    pub fn take_transport_stats(&self) -> ScreenTransportStats {
        ScreenTransportStats {
            udp: self.shared.udp.load(Ordering::Relaxed),
            packets_resent: self.shared.packets_resent.swap(0, Ordering::Relaxed),
            frames_needing_keyframe: self
                .shared
                .frames_needing_keyframe
                .swap(0, Ordering::Relaxed),
        }
    }

    /// Queues `message`. A pointer move replaces a move not sent yet.
    ///
    /// # Errors
    /// [`ScreenSendError::Closed`] once the socket is gone, [`ScreenSendError::Full`] when the
    /// writer is far behind.
    pub fn send(&self, message: ScreenClientMessage) -> Result<(), ScreenSendError> {
        if self.shared.closed.load(Ordering::Acquire) || self.tx.is_closed() {
            return Err(ScreenSendError::Closed);
        }
        let Ok(mut slot) = self.shared.pending_move.lock() else {
            return Err(ScreenSendError::Closed);
        };
        let seq = self.shared.next_seq.fetch_add(1, Ordering::AcqRel);
        let item = Sequenced { seq, message };
        if is_pointer_move(&item.message) {
            *slot = Some(item);
            drop(slot);
            self.shared.move_ready.notify_one();
            return Ok(());
        }
        let lossy = matches!(
            item.message,
            ScreenClientMessage::Ping { .. } | ScreenClientMessage::RequestKeyframe
        );
        // The move before this command goes into the queue ahead of it, so the Mac sees the
        // pointer arrive before the click; only moves after the last command stay coalesced.
        let queued = match slot.take() {
            Some(pending) => self
                .tx
                .try_send(pending)
                .and_then(|()| self.tx.try_send(item)),
            None => self.tx.try_send(item),
        }
        .map_err(send_error);
        if queued == Err(ScreenSendError::Full) && !lossy {
            // It may be a key or button release: hang up so the server releases everything.
            self.abort();
        }
        queued
    }

    /// Drops the socket at once, without flushing what is queued. The server then releases
    /// every key and button this session held.
    pub fn abort(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.abort.notify_one();
    }

    /// Closes the socket after the commands already queued.
    pub fn close(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.close.notify_one();
    }

    /// Whether the socket is gone or closing.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire) || self.tx.is_closed()
    }
}

fn send_error<T>(err: mpsc::error::TrySendError<T>) -> ScreenSendError {
    match err {
        mpsc::error::TrySendError::Full(_) => ScreenSendError::Full,
        mpsc::error::TrySendError::Closed(_) => ScreenSendError::Closed,
    }
}

fn is_pointer_move(message: &ScreenClientMessage) -> bool {
    matches!(
        message,
        ScreenClientMessage::Pointer {
            kind: PointerKind::Move,
            ..
        }
    )
}

/// The order the writer sends in: a queued command, unless the pending move came first.
#[derive(Debug)]
struct OutboxReader {
    shared: Arc<Outbox>,
    rx: mpsc::Receiver<Sequenced>,
    /// A command taken from the queue while an earlier move was still pending.
    held: Option<Sequenced>,
}

impl OutboxReader {
    fn take_move_before(&self, seq: Option<u64>) -> Option<Sequenced> {
        let mut slot = self.shared.pending_move.lock().ok()?;
        match (slot.as_ref(), seq) {
            (Some(pending), Some(seq)) if pending.seq > seq => None,
            (Some(_), _) => slot.take(),
            (None, _) => None,
        }
    }

    /// The next message to send, or `None` once every sender is gone or close was asked for.
    async fn next(&mut self) -> Option<ScreenClientMessage> {
        loop {
            if let Some(held) = self.held.take() {
                if let Some(earlier) = self.take_move_before(Some(held.seq)) {
                    self.held = Some(held);
                    return Some(earlier.message);
                }
                return Some(held.message);
            }
            if self.shared.closed.load(Ordering::Acquire) {
                // Flush what was queued before the close, then stop.
                return match self.rx.try_recv() {
                    Ok(item) => {
                        self.held = Some(item);
                        continue;
                    }
                    Err(_) => self.take_move_before(None).map(|m| m.message),
                };
            }
            if let Ok(item) = self.rx.try_recv() {
                self.held = Some(item);
                continue;
            }
            if let Some(pending) = self.take_move_before(None) {
                return Some(pending.message);
            }
            tokio::select! {
                biased;
                item = self.rx.recv() => match item {
                    Some(item) => self.held = Some(item),
                    None => return self.take_move_before(None).map(|m| m.message),
                },
                () = self.shared.move_ready.notified() => {}
                () = self.shared.close.notified() => {}
            }
        }
    }
}

fn command_channel() -> (ScreenCommandSender, OutboxReader) {
    let shared = Arc::new(Outbox::default());
    let (tx, rx) = mpsc::channel(COMMAND_CAPACITY);
    (
        ScreenCommandSender {
            shared: Arc::clone(&shared),
            tx,
        },
        OutboxReader {
            shared,
            rx,
            held: None,
        },
    )
}

/// Decodes one WebSocket message from `/screen/ws`. `Ok(None)` for messages that carry
/// nothing for the consumer (pings, pongs).
///
/// # Errors
/// A description of a message that breaks the protocol: bad UTF-8 or JSON, an unknown or
/// JSON tag on a binary message, an oversized message.
pub fn decode_ws_message(
    opcode: OpCode,
    payload: Bytes,
) -> Result<Option<ScreenClientEvent>, String> {
    match opcode {
        OpCode::Text => {
            let text = std::str::from_utf8(&payload).map_err(|err| err.to_string())?;
            let message: ScreenServerMessage =
                serde_json::from_str(text).map_err(|err| err.to_string())?;
            Ok(Some(ScreenClientEvent::Control(message)))
        }
        OpCode::Binary => {
            let (tag, _) = split_tagged(&payload).map_err(|err| err.to_string())?;
            if tag == ScreenTag::Json {
                return Err("a binary screen message carried JSON".to_owned());
            }
            Ok(Some(ScreenClientEvent::Video {
                tag,
                payload: payload.slice(1..),
            }))
        }
        _ => Ok(None),
    }
}

/// The `ws(s)://…/screen/ws` URL for a server's HTTP base.
///
/// # Errors
/// [`ScreenClientError::InvalidUrl`] for a base that is not `http(s)`.
pub fn screen_ws_url(http_base_url: &Url) -> Result<Url, ScreenClientError> {
    let mut url = http_base_url
        .join("/screen/ws")
        .map_err(|err| ScreenClientError::InvalidUrl(err.to_string()))?;
    let scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        other => {
            return Err(ScreenClientError::InvalidUrl(format!(
                "unsupported scheme {other}"
            )));
        }
    };
    url.set_scheme(scheme)
        .map_err(|()| ScreenClientError::InvalidUrl(format!("cannot use scheme {scheme}")))?;
    Ok(url)
}

#[derive(Deserialize)]
struct Descriptor {
    instance_id: Option<i64>,
    node: Option<String>,
    version: Option<u64>,
}

enum ScreenIdentity<'a> {
    Instance(i64),
    Node(&'a str),
}

/// Verify the unauthenticated descriptor on the same origin as the socket.
/// A redirect would let another service vouch for the one receiving the token.
async fn verify_descriptor(
    base: &Url,
    expected: ScreenIdentity<'_>,
) -> Result<Option<SocketAddr>, ScreenClientError> {
    let descriptor = base
        .join("/.well-known/remote-control")
        .map_err(|err| ScreenClientError::InvalidUrl(err.to_string()))?;
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|err| ScreenClientError::Connection(err.to_string()))?
        .get(descriptor)
        .header(reqwest::header::CACHE_CONTROL, "no-store")
        .send()
        .await
        .map_err(|err| ScreenClientError::Connection(err.to_string()))?;
    if !response.status().is_success() {
        return Err(ScreenClientError::from_status(response.status().as_u16()));
    }
    let peer = response.remote_addr();
    let actual = response.json::<Descriptor>().await.map_err(|err| {
        if err.is_decode() {
            ScreenClientError::InvalidDescriptor
        } else {
            ScreenClientError::Connection(err.to_string())
        }
    })?;
    // A descriptor must identify exactly one target. Only the original VM
    // protocol accepts descriptors without a version.
    match (expected, actual.instance_id, actual.node.as_deref()) {
        (ScreenIdentity::Instance(expected), Some(actual), None) => {
            if actual != expected {
                return Err(ScreenClientError::InstanceMismatch { expected, actual });
            }
            Ok(peer)
        }
        (ScreenIdentity::Node(expected), None, Some(name))
            if actual.version == Some(1)
                && name == expected
                && !name.is_empty()
                && peer.is_some() =>
        {
            Ok(peer)
        }
        _ => Err(ScreenClientError::InvalidDescriptor),
    }
}

/// Open one screen socket on the current Tokio runtime using a fresh Hub grant.
///
/// # Errors
/// Returns an error before upgrading if the descriptor fails to name the requested VM.
pub async fn connect_screen(
    http_base_url: &Url,
    bearer_token: &str,
    instance_id: i64,
) -> Result<ScreenSession, ScreenClientError> {
    connect_hub_screen(
        http_base_url,
        bearer_token,
        ScreenIdentity::Instance(instance_id),
    )
    .await
}

/// Open a host Mac screen using a fresh Hub node grant.
///
/// # Errors
/// Refuses the upgrade unless the version 1 descriptor names this node and
/// the socket can be pinned to the peer that served it.
pub async fn connect_node_screen(
    http_base_url: &Url,
    bearer_token: &str,
    node: &str,
) -> Result<ScreenSession, ScreenClientError> {
    connect_hub_screen(http_base_url, bearer_token, ScreenIdentity::Node(node)).await
}

async fn connect_hub_screen(
    http_base_url: &Url,
    bearer_token: &str,
    expected: ScreenIdentity<'_>,
) -> Result<ScreenSession, ScreenClientError> {
    if bearer_token.is_empty() || !bearer_token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ScreenClientError::Unauthorized);
    }
    let ws_url = screen_ws_url(http_base_url)?;
    let handshake = async {
        // Pin both sockets to the peer that answered the descriptor, even
        // for a name with multiple addresses. Keep the URL for TLS and Host.
        let peer = verify_descriptor(http_base_url, expected).await?;
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer_token}"))
            .map_err(|_| ScreenClientError::Unauthorized)?;
        auth.set_sensitive(true);
        let request = yawc::HttpRequestBuilder::new().header(reqwest::header::AUTHORIZATION, auth);
        let options = yawc::Options::default()
            .with_max_payload_read(MAX_SCREEN_FRAME_BYTES)
            .with_no_delay()
            .with_compression_level(yawc::CompressionLevel::none());
        let mut builder = yawc::WebSocket::connect(ws_url);
        if let Some(peer) = peer {
            builder = builder.with_tcp_address(peer);
        }
        builder
            .with_options(options)
            .with_request(request)
            .await
            .map(|ws| (ws, peer))
            .map_err(|err| match err {
                WebSocketError::InvalidStatusCode(status) => ScreenClientError::from_status(status),
                other => ScreenClientError::Connection(other.to_string()),
            })
    };
    let (ws, peer) = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
        .await
        .map_err(|_| ScreenClientError::Timeout)??;
    Ok(spawn_session(ws, peer))
}

/// The `ws(s)://…/api/screen/ws` URL for a server's HTTP base.
///
/// # Errors
/// [`ScreenClientError::InvalidUrl`] for a base that is not `http(s)`.
pub fn host_screen_ws_url(http_base_url: &Url) -> Result<Url, ScreenClientError> {
    let mut url = http_base_url
        .join("api/screen/ws")
        .map_err(|err| ScreenClientError::InvalidUrl(err.to_string()))?;
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => {
            return Err(ScreenClientError::InvalidUrl(format!(
                "unsupported scheme {other}"
            )));
        }
    };
    url.set_scheme(scheme)
        .map_err(|()| ScreenClientError::InvalidUrl(format!("cannot use scheme {scheme}")))?;
    Ok(url)
}

/// `GET /api/screen/status` with `bearer_token`, within [`SCREEN_STATUS_TIMEOUT`], once the
/// server names `expected_environment`.
///
/// # Errors
/// A [`ScreenClientError`] for a missing or unconfirmed environment, a refused credential, an
/// HTTP error, a timeout or a body that is not a status.
pub async fn fetch_screen_status(
    http: &reqwest::Client,
    http_base_url: &Url,
    bearer_token: &str,
    expected_environment: &str,
) -> Result<ScreenStatusResponse, ScreenClientError> {
    if bearer_token.trim().is_empty() {
        return Err(ScreenClientError::NoBearer);
    }
    let expected = required_environment(Some(expected_environment))?;
    let url = http_base_url
        .join("api/screen/status")
        .map_err(|err| ScreenClientError::InvalidUrl(err.to_string()))?;
    let request = async {
        verify_environment(http_base_url, expected).await?;
        let response = http
            .get(url)
            .bearer_auth(bearer_token)
            .header(reqwest::header::CACHE_CONTROL, "no-store")
            .send()
            .await
            .map_err(|err| ScreenClientError::Connection(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ScreenClientError::from_host_status(status.as_u16()));
        }
        response
            .json::<ScreenStatusResponse>()
            .await
            .map_err(|err| ScreenClientError::Connection(err.to_string()))
    };
    tokio::time::timeout(SCREEN_STATUS_TIMEOUT, request)
        .await
        .map_err(|_| ScreenClientError::Timeout)?
}

/// Checks that the server at `http_base_url` names `expected` in its descriptor.
async fn verify_environment(http_base_url: &Url, expected: &str) -> Result<(), ScreenClientError> {
    let discovery = crate::driver::fetch_environment_discovery(http_base_url)
        .await
        .ok_or_else(|| ScreenClientError::EnvironmentUnverified {
            expected: expected.to_owned(),
        })?;
    check_environment(expected, &discovery.environment_id)
}

/// The expected environment id, or [`ScreenClientError::NoExpectedEnvironment`] when there is
/// none: no bearer goes to a server whose identity nothing vouches for.
fn required_environment(expected: Option<&str>) -> Result<&str, ScreenClientError> {
    expected
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or(ScreenClientError::NoExpectedEnvironment)
}

fn check_environment(expected: &str, actual: &str) -> Result<(), ScreenClientError> {
    if expected == actual {
        Ok(())
    } else {
        Err(ScreenClientError::EnvironmentMismatch {
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        })
    }
}

/// Opens `GET /api/screen/ws` with `bearer_token` and starts its reader and writer on the
/// current Tokio runtime. The server must name `expected_environment` first. Call it inside a
/// Tokio runtime; [`Connection::connect_screen`] works from anywhere.
///
/// # Errors
/// A [`ScreenClientError`] when the environment check, the URL or the handshake fails.
pub async fn connect_host_screen(
    http_base_url: &Url,
    bearer_token: &str,
    expected_environment: &str,
) -> Result<ScreenSession, ScreenClientError> {
    if bearer_token.trim().is_empty() {
        return Err(ScreenClientError::NoBearer);
    }
    let expected = required_environment(Some(expected_environment))?;
    let ws_url = host_screen_ws_url(http_base_url)?;
    let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer_token}"))
        .map_err(|_| ScreenClientError::HostUnauthorized)?;
    auth.set_sensitive(true);
    let handshake = async {
        verify_environment(http_base_url, expected).await?;
        let request = yawc::HttpRequestBuilder::new().header(reqwest::header::AUTHORIZATION, auth);
        let options = yawc::Options::default()
            .with_max_payload_read(MAX_SCREEN_FRAME_BYTES)
            .with_no_delay()
            .with_compression_level(yawc::CompressionLevel::none());
        yawc::WebSocket::connect(ws_url)
            .with_options(options)
            .with_request(request)
            .await
            .map_err(|err| match err {
                WebSocketError::InvalidStatusCode(status) => {
                    ScreenClientError::from_host_status(status)
                }
                other => ScreenClientError::Connection(other.to_string()),
            })
    };
    let ws = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
        .await
        .map_err(|_| ScreenClientError::Timeout)??;
    Ok(spawn_session(ws, None))
}

fn spawn_session(ws: yawc::TcpWebSocket, mut peer: Option<SocketAddr>) -> ScreenSession {
    let (events_tx, events_rx) = mpsc::channel(EVENT_CAPACITY);
    let (commands, mut outbox) = command_channel();
    let (mut ws_write, mut ws_read) = ws.split();
    let keyframe_sender = commands.clone();
    let shared = Arc::clone(&commands.shared);

    tokio::spawn(async move {
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
        let mut last_inbound = tokio::time::Instant::now();
        // Deltas are dropped from the first one the consumer had no room for until the next IDR.
        let mut skipping_deltas = false;
        let mut writer_open = true;
        let mut media: Option<udp::Receiver> = None;
        let mut packet = [0; MAX_PACKET + 1];
        let reason = 'session: loop {
            let event = if let Some(bytes) = media.as_mut().and_then(udp::Receiver::pop) {
                last_inbound = tokio::time::Instant::now();
                match decode_ws_message(OpCode::Binary, bytes) {
                    Ok(Some(event)) => event,
                    _ => continue,
                }
            } else {
                tokio::select! {
                    packet_len = async { media.as_ref()?.socket.recv(&mut packet).await.ok() }, if media.is_some() => {
                        let Some(len) = packet_len else {
                            // A connected UDP socket may receive ICMP port-unreachable.
                            media = None;
                            shared.udp.store(false, Ordering::Relaxed);
                            continue;
                        };
                        if let Some(fragment) = Packet::parse(&packet[..len])
                            && let Some(rx) = &mut media
                            && rx.insert(fragment) {
                            shared.packets_resent.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                    () = async { if let Some(rx) = &media { rx.wake().await; } }, if media.is_some() && writer_open => {
                        if let Some(rx) = &mut media {
                            let (feedback, lost) = rx.feedback();
                            if lost {
                                shared.frames_needing_keyframe.fetch_add(1, Ordering::Relaxed);
                                let _ = keyframe_sender.send(ScreenClientMessage::RequestKeyframe);
                            }
                            for report in feedback {
                                let Ok(text) = serde_json::to_string(&report) else { continue; };
                                if let Err(err) = send_unless_aborted(&mut ws_write, Frame::text(text), &shared.abort).await {
                                    break 'session err.reason();
                                }
                            }
                        }
                        continue;
                    }
                    frame = ws_read.next() => {
                        let Some(frame) = frame else {
                            break ScreenCloseReason::local("the screen socket closed");
                        };
                        last_inbound = tokio::time::Instant::now();
                        let opcode = frame.opcode();
                        if opcode == OpCode::Close {
                            break ScreenCloseReason {
                                code: frame.close_code().map(u16::from),
                                reason: frame
                                    .close_reason()
                                    .ok()
                                    .flatten()
                                    .unwrap_or_default()
                                    .to_owned(),
                            };
                        }
                        let payload = frame.into_payload();
                        if media.is_some() && opcode == OpCode::Text && let Ok(barrier) = serde_json::from_slice::<Barrier>(&payload) {
                            if barrier == Barrier::UdpStop {
                                media = None;
                                skipping_deltas = true;
                                shared.udp.store(false, Ordering::Relaxed);
                            } else if media.as_mut().is_some_and(|rx| rx.ready(barrier)) {
                                shared.udp.store(true, Ordering::Relaxed);
                            }
                            continue;
                        }
                        let offer = (opcode == OpCode::Text && peer.is_some()).then(|| Offer::parse_hello(&payload)).flatten();
                        let event = match decode_ws_message(opcode, payload) {
                            Ok(Some(event)) => event,
                            Ok(None) => continue,
                            Err(_) => {
                                tracing::warn!("conn-client screen: dropped an invalid message");
                                continue;
                            }
                        };
                        if let Some(offer) = offer && let Some(addr) = peer.take() {
                            media = udp::Receiver::bind(addr, offer).await.ok();
                        }
                        if media.as_mut().is_some_and(|rx| !rx.observe(&event)) { continue; }
                        event
                    }
                    message = outbox.next(), if writer_open => {
                        let Some(message) = message else {
                            writer_open = false;
                            let close = Frame::close(yawc::close::CloseCode::Normal, "");
                            match send_unless_aborted(&mut ws_write, close, &shared.abort).await {
                                Err(Interrupted::Aborted) => break ScreenCloseReason::local(ABORTED),
                                Ok(()) | Err(Interrupted::Failed(_)) => continue,
                            }
                        };
                        let text = encode_text(&message);
                        if let Err(err) =
                            send_unless_aborted(&mut ws_write, Frame::text(text), &shared.abort).await
                        {
                            break err.reason();
                        }
                        continue;
                    }
                    () = shared.abort.notified() => {
                        break ScreenCloseReason::local(ABORTED);
                    }
                    _ = ping.tick() => {
                        if last_inbound.elapsed() >= IDLE_TIMEOUT {
                            break ScreenCloseReason::local("the screen socket went quiet");
                        }
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .ok()
                            .and_then(|d| u64::try_from(d.as_millis()).ok());
                        let text = encode_text(&ScreenClientMessage::Ping { ts });
                        if let Err(err) =
                            send_unless_aborted(&mut ws_write, Frame::text(text), &shared.abort).await
                        {
                            break err.reason();
                        }
                        continue;
                    }
                }
            };
            let delivered = match &event {
                ScreenClientEvent::Video {
                    tag: ScreenTag::DeltaFrame,
                    ..
                } => {
                    if skipping_deltas {
                        continue;
                    }
                    match events_tx.try_send(event) {
                        Ok(()) => true,
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            skipping_deltas = true;
                            let _ = keyframe_sender.send(ScreenClientMessage::RequestKeyframe);
                            true
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => false,
                    }
                }
                ScreenClientEvent::Video {
                    tag: ScreenTag::KeyFrame,
                    ..
                } => {
                    skipping_deltas = false;
                    events_tx.send(event).await.is_ok()
                }
                _ => events_tx.send(event).await.is_ok(),
            };
            if !delivered {
                break ScreenCloseReason::local("the consumer went away");
            }
        };
        shared.closed.store(true, Ordering::Release);
        // The socket goes before `Closed`, which may wait for room: an abort never leaves the
        // TCP connection open behind a slow consumer.
        drop(ws_write);
        drop(ws_read);
        let _ = events_tx.send(ScreenClientEvent::Closed(reason)).await;
    });

    ScreenSession {
        events: events_rx,
        commands,
    }
}

/// Why [`ScreenCommandSender::abort`] ended a session.
const ABORTED: &str = "a screen command could not be queued";

/// Why [`send_unless_aborted`] did not send.
enum Interrupted {
    Aborted,
    Failed(String),
}

impl Interrupted {
    fn reason(self) -> ScreenCloseReason {
        match self {
            Self::Aborted => ScreenCloseReason::local(ABORTED),
            Self::Failed(err) => ScreenCloseReason::local(format!("send failed: {err}")),
        }
    }
}

/// Sends `frame` unless `abort` fires first, so an abort never waits on a stalled socket.
async fn send_unless_aborted<S>(
    sink: &mut S,
    frame: Frame,
    abort: &Notify,
) -> Result<(), Interrupted>
where
    S: futures::Sink<Frame> + Unpin,
    S::Error: std::fmt::Display,
{
    tokio::select! {
        sent = sink.send(frame) => sent.map_err(|err| Interrupted::Failed(err.to_string())),
        () = abort.notified() => Err(Interrupted::Aborted),
    }
}

impl Connection {
    /// The bearer this connection presents, once it has one.
    fn current_bearer(&self) -> Option<String> {
        self.bearer
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .filter(|token| !token.trim().is_empty())
    }

    /// Runs `fut` on this connection's runtime unless the caller is already on one.
    async fn on_runtime<T: Send + 'static>(
        &self,
        fut: impl Future<Output = Result<T, ScreenClientError>> + Send + 'static,
    ) -> Result<T, ScreenClientError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            fut.await
        } else {
            self.rt
                .spawn(fut)
                .await
                .map_err(|err| ScreenClientError::Connection(err.to_string()))?
        }
    }

    /// `expected_environment`, else the one this connection was started for: the id the
    /// screen calls require.
    fn screen_environment(&self, expected_environment: Option<String>) -> Option<String> {
        expected_environment
            .filter(|id| !id.trim().is_empty())
            .or_else(|| self.expected_environment())
    }

    /// [`fetch_screen_status`] on this connection's server, checking `expected_environment`
    /// (or, when `None`, the environment this connection was started for). Safe to await from
    /// GPUI.
    ///
    /// # Errors
    /// See [`fetch_screen_status`]; [`ScreenClientError::NoExpectedEnvironment`] without an id.
    pub async fn fetch_screen_status(
        &self,
        expected_environment: Option<String>,
    ) -> Result<ScreenStatusResponse, ScreenClientError> {
        let expected = self
            .screen_environment(expected_environment)
            .ok_or(ScreenClientError::NoExpectedEnvironment)?;
        let token = self.current_bearer().ok_or(ScreenClientError::NoBearer)?;
        let http = self
            .no_redirect_http()
            .map_err(|err| ScreenClientError::Connection(err.to_string()))?;
        let base = self.http_base_url.clone();
        self.on_runtime(async move { fetch_screen_status(&http, &base, &token, &expected).await })
            .await
    }

    /// [`fetch_screen_status`] on this connection's server, classified into a
    /// [`ScreenProbeOutcome`]. Safe to await from GPUI.
    pub async fn probe_screen_status(
        &self,
        expected_environment: Option<String>,
    ) -> ScreenProbeOutcome {
        ScreenProbeOutcome::from_result(self.fetch_screen_status(expected_environment).await)
    }

    /// [`connect_host_screen`] on this connection's server, checking `expected_environment` (or,
    /// when `None`, the environment this connection was started for). Safe to await from GPUI;
    /// the socket runs on this connection's runtime.
    ///
    /// # Errors
    /// See [`connect_host_screen`]; [`ScreenClientError::NoExpectedEnvironment`] without an id.
    pub async fn connect_screen(
        &self,
        expected_environment: Option<String>,
    ) -> Result<ScreenSession, ScreenClientError> {
        let expected = self
            .screen_environment(expected_environment)
            .ok_or(ScreenClientError::NoExpectedEnvironment)?;
        let token = self.current_bearer().ok_or(ScreenClientError::NoBearer)?;
        let base = self.http_base_url.clone();
        self.on_runtime(async move { connect_host_screen(&base, &token, &expected).await })
            .await
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    use super::*;
    use crate::screen::protocol::MouseButton;

    fn pointer(kind: PointerKind, x: f32) -> ScreenClientMessage {
        ScreenClientMessage::Pointer {
            epoch: 1,
            kind,
            x,
            y: 0.5,
            button: (kind != PointerKind::Move).then_some(MouseButton::Left),
            click_count: None,
            dx: None,
            dy: None,
            precise: None,
            mods: 0,
        }
    }

    async fn descriptor(listener: &TcpListener, instance_id: i64) {
        serve_descriptor(
            listener,
            &format!(r#"{{"instance_id":{instance_id},"version":1}}"#),
        )
        .await;
    }

    async fn serve_descriptor(listener: &TcpListener, body: &str) {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut request = vec![0u8; 4096];
        let n = tcp.read(&mut request).await.unwrap();
        let head = String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
        assert!(head.starts_with("get /.well-known/remote-control "));
        assert!(!head.contains("authorization:"));
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        tcp.write_all(reply.as_bytes()).await.unwrap();
    }

    fn x_of(message: &ScreenClientMessage) -> f32 {
        match message {
            ScreenClientMessage::Pointer { x, .. } => *x,
            _ => -1.0,
        }
    }

    #[tokio::test]
    async fn coalesces_moves_without_reordering_clicks() {
        let (sender, mut reader) = command_channel();
        sender.send(pointer(PointerKind::Move, 0.1)).unwrap();
        sender.send(pointer(PointerKind::Move, 0.2)).unwrap();
        sender.send(pointer(PointerKind::Down, 0.3)).unwrap();
        sender.send(pointer(PointerKind::Move, 0.4)).unwrap();
        sender.send(pointer(PointerKind::Move, 0.5)).unwrap();
        sender.send(ScreenClientMessage::ReleaseAll).unwrap();

        let first = reader.next().await.unwrap();
        assert_eq!(x_of(&first), 0.2, "only the newest move before the click");
        let second = reader.next().await.unwrap();
        assert!(
            matches!(
                second,
                ScreenClientMessage::Pointer {
                    kind: PointerKind::Down,
                    ..
                }
            ),
            "the click follows the move that preceded it, got {second:?}"
        );
        // 0.5 replaced 0.4 in the slot and was queued ahead of release_all.
        let third = reader.next().await.unwrap();
        assert_eq!(x_of(&third), 0.5, "the newest later move");
        assert_eq!(
            reader.next().await.unwrap(),
            ScreenClientMessage::ReleaseAll,
            "release_all keeps its place"
        );

        sender.close();
        assert!(reader.next().await.is_none(), "close ends the writer");
        assert_eq!(
            sender.send(ScreenClientMessage::RequestKeyframe),
            Err(ScreenSendError::Closed),
            "a closed sender refuses"
        );
    }

    #[tokio::test]
    async fn a_move_sent_after_a_queued_click_waits_for_it() {
        let (sender, mut reader) = command_channel();
        sender.send(pointer(PointerKind::Down, 0.3)).unwrap();
        sender.send(pointer(PointerKind::Move, 0.9)).unwrap();
        let first = reader.next().await.unwrap();
        assert!(
            matches!(
                first,
                ScreenClientMessage::Pointer {
                    kind: PointerKind::Down,
                    ..
                }
            ),
            "the earlier click goes first, got {first:?}"
        );
        assert_eq!(x_of(&reader.next().await.unwrap()), 0.9, "then the move");
    }

    #[tokio::test]
    async fn a_critical_command_that_does_not_fit_tears_the_socket_down() {
        let (sender, _reader) = command_channel();
        for _ in 0..COMMAND_CAPACITY {
            sender.send(ScreenClientMessage::ClaimControl).unwrap();
        }
        assert_eq!(
            sender.send(ScreenClientMessage::RequestKeyframe),
            Err(ScreenSendError::Full)
        );
        assert!(!sender.is_closed(), "a lost keyframe request is harmless");
        assert_eq!(
            sender.send(ScreenClientMessage::ReleaseAll),
            Err(ScreenSendError::Full)
        );
        assert!(sender.is_closed(), "a lost release closes the session");
        tokio::time::timeout(Duration::from_millis(100), sender.shared.abort.notified())
            .await
            .expect("the socket task is told to hang up at once");
    }

    #[tokio::test]
    async fn descriptor_mismatch_refuses_the_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let ((), result) = tokio::join!(descriptor(&listener, 9), connect_screen(&base, "tok", 8));
        assert_eq!(
            result.unwrap_err(),
            ScreenClientError::InstanceMismatch {
                expected: 8,
                actual: 9
            }
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_wrong_or_ambiguous_screen_identities_before_upgrade() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let ambiguous = r#"{"version":1,"node":"mini","instance_id":8}"#;
        for body in [
            r#"{"version":1,"node":"other"}"#,
            r#"{"version":1,"instance_id":8}"#,
            r#"{"node":"mini"}"#,
            r#"{"version":2,"node":"mini"}"#,
            ambiguous,
        ] {
            let ((), result) = tokio::join!(
                serve_descriptor(&listener, body),
                connect_node_screen(&base, "test", "mini")
            );
            assert_eq!(result.unwrap_err(), ScreenClientError::InvalidDescriptor);
        }
        for body in [r#"{"version":1,"node":"mini"}"#, ambiguous] {
            let ((), result) = tokio::join!(
                serve_descriptor(&listener, body),
                connect_screen(&base, "test", 8)
            );
            assert_eq!(result.unwrap_err(), ScreenClientError::InvalidDescriptor);
        }
        for token in ["", " ", "test\r\n"] {
            assert_eq!(
                connect_node_screen(&base, token, "mini").await.unwrap_err(),
                ScreenClientError::Unauthorized
            );
        }
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn decodes_tagged_video_and_json_text() {
        let video = decode_ws_message(
            OpCode::Binary,
            Bytes::from_static(&[0x02, 0, 0, 0, 1, 0x65]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            video,
            ScreenClientEvent::Video {
                tag: ScreenTag::KeyFrame,
                payload: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            },
            "the tag byte is split off"
        );
        let control = decode_ws_message(
            OpCode::Text,
            Bytes::from_static(br#"{"type":"clipboard_ack"}"#),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            control,
            ScreenClientEvent::Control(ScreenServerMessage::ClipboardAck),
            "text is a control message"
        );
        assert!(
            decode_ws_message(OpCode::Binary, Bytes::from_static(&[0x00, b'{'])).is_err(),
            "JSON may not travel as binary"
        );
        assert!(
            decode_ws_message(OpCode::Binary, Bytes::from_static(&[0x09])).is_err(),
            "unknown tag"
        );
        assert_eq!(
            decode_ws_message(OpCode::Ping, Bytes::new()).unwrap(),
            None,
            "pings carry nothing"
        );
    }

    #[test]
    fn known_closes_are_terminal_but_unexplained_drops_recheck_access() {
        for (code, expected) in [
            (Some(4401), Some("access removed")),
            (Some(4403), Some("not available")),
            (Some(4409), Some("taken over by another viewer")),
            (None, None),
            (Some(CLOSE_HELPER_GONE), None),
        ] {
            let reason = ScreenCloseReason {
                code,
                reason: String::new(),
            };
            assert_eq!(reason.terminal_message(), expected);
        }
    }

    #[test]
    fn builds_remote_control_ws_urls() {
        let url = screen_ws_url(&Url::parse("https://vm.example:4100/").unwrap()).unwrap();
        assert_eq!(
            url.as_str(),
            "wss://vm.example:4100/screen/ws",
            "https -> wss"
        );
        assert!(
            screen_ws_url(&Url::parse("file:///tmp").unwrap()).is_err(),
            "only http(s) bases"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback fixes the error type"
    )]
    async fn streams_video_and_control_and_sends_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            descriptor(&listener, 8).await;
            let (tcp, _) = listener.accept().await.unwrap();
            let mut auth = None;
            let mut ws =
                tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
                    assert_eq!(req.uri().path(), "/screen/ws", "the screen route");
                    auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    Ok(res)
                })
                .await
                .unwrap();
            assert_eq!(auth.as_deref(), Some("Bearer tok-2"), "bearer header");
            ws.send(Message::Text(
                r#"{"type":"config","epoch":3,"display_id":1,"logical_width":1440,"logical_height":900,"encoded_width":1440,"encoded_height":900,"scale":1.0}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Binary(vec![0x01, 1, 0x64].into()))
                .await
                .unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if let Message::Text(text) = message {
                    let done = text.contains("release_all");
                    let _ = seen_tx.send(text.to_string());
                    if done {
                        break;
                    }
                }
            }
            let _ = ws
                .send(Message::Close(Some(
                    tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: CLOSE_REVOKED.into(),
                        reason: "access revoked".into(),
                    },
                )))
                .await;
        });

        let base = Url::parse(&format!("http://{addr}/")).unwrap();
        let mut session = connect_screen(&base, "tok-2", 8).await.unwrap();
        let first = session.events.recv().await.unwrap();
        assert!(
            matches!(
                first,
                ScreenClientEvent::Control(ScreenServerMessage::Config { epoch: 3, .. })
            ),
            "config first: {first:?}"
        );
        assert_eq!(
            session.events.recv().await.unwrap(),
            ScreenClientEvent::Video {
                tag: ScreenTag::AvcConfig,
                payload: Bytes::from_static(&[1, 0x64]),
            },
            "then avcC without its tag"
        );
        session
            .commands
            .send(ScreenClientMessage::Text {
                epoch: 3,
                text: "hé".to_owned(),
            })
            .unwrap();
        session
            .commands
            .send(ScreenClientMessage::ReleaseAll)
            .unwrap();
        assert!(
            seen_rx.recv().await.unwrap().contains(r#""text":"hé""#),
            "text travels as JSON"
        );
        assert_eq!(
            seen_rx.recv().await.unwrap(),
            r#"{"type":"release_all"}"#,
            "commands keep their order"
        );
        let closed = loop {
            match session.events.recv().await.unwrap() {
                ScreenClientEvent::Closed(reason) => break reason,
                _ => continue,
            }
        };
        assert!(closed.is_revoked(), "4401 reads as revoked: {closed:?}");
        server.await.unwrap();
        assert!(
            session.commands.is_closed(),
            "the sender sees the socket is gone"
        );
    }

    #[tokio::test]
    async fn abort_drops_the_socket_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            descriptor(&listener, 8).await;
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // The socket ends without the commands queued before the abort.
            let mut texts = Vec::new();
            while let Some(Ok(message)) = ws.next().await {
                if let Message::Text(text) = message {
                    texts.push(text.to_string());
                }
            }
            texts
        });
        let base = Url::parse(&format!("http://{addr}/")).unwrap();
        let mut session = connect_screen(&base, "tok", 8).await.unwrap();
        session.commands.abort();
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(ScreenClientEvent::Closed(reason)) = session.events.recv().await {
                    break reason;
                }
            }
        })
        .await
        .expect("the session ends promptly");
        assert!(closed.reason.contains("could not be queued"), "{closed:?}");
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the server sees the socket go")
            .unwrap();
    }

    /// Answers `/.well-known/t3/environment` with `env` until a request for another path
    /// arrives, and returns that connection. `seen` gets every request line.
    async fn accept_after_discovery(
        listener: &TcpListener,
        env: &str,
        seen: &mut Vec<String>,
    ) -> tokio::net::TcpStream {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut head = [0u8; 256];
            let n = tcp.peek(&mut head).await.unwrap();
            let line = String::from_utf8_lossy(&head[..n])
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned();
            seen.push(line.clone());
            if !line.contains("/.well-known/t3/environment") {
                return tcp;
            }
            let mut request = vec![0u8; 4096];
            let n = tcp.read(&mut request).await.unwrap();
            assert!(
                !String::from_utf8_lossy(&request[..n])
                    .to_ascii_lowercase()
                    .contains("authorization:")
            );
            let body = format!(r#"{{"environmentId":"{env}"}}"#);
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            tcp.write_all(reply.as_bytes()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn sends_no_bearer_without_a_trusted_environment() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let http = reqwest::Client::new();
        assert_eq!(
            fetch_screen_status(&http, &base, "tok", " ").await,
            Err(ScreenClientError::NoExpectedEnvironment)
        );
        assert_eq!(
            connect_host_screen(&base, "tok", "").await.err(),
            Some(ScreenClientError::NoExpectedEnvironment)
        );
        let (connection, _events) = Connection::start(
            crate::ServerConfig {
                // Its driver dials too; keep it off the listener below.
                http_base_url: Url::parse("http://127.0.0.1:9/").unwrap(),
                credential: crate::Credential::Bearer("tok".to_owned()),
            },
            &tokio::runtime::Handle::current(),
        );
        assert_eq!(
            connection.fetch_screen_status(None).await,
            Err(ScreenClientError::NoExpectedEnvironment),
            "a connection without an expected environment probes nothing"
        );
        assert_eq!(
            connection.connect_screen(None).await.err(),
            Some(ScreenClientError::NoExpectedEnvironment)
        );

        assert_eq!(
            connect_host_screen(&base, "", "env-a").await.err(),
            Some(ScreenClientError::NoBearer)
        );
        assert_eq!(
            fetch_screen_status(&http, &base, "", "env-a").await,
            Err(ScreenClientError::NoBearer)
        );

        // Another environment answers: the descriptor is all it gets.
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            let _ = tokio::time::timeout(
                Duration::from_millis(1500),
                accept_after_discovery(&listener, "env-b", &mut seen),
            )
            .await;
            seen
        });
        assert!(matches!(
            fetch_screen_status(&http, &base, "tok", "env-a").await,
            Err(ScreenClientError::EnvironmentMismatch { .. })
        ));
        assert!(matches!(
            connect_host_screen(&base, "tok", "env-a").await.err(),
            Some(ScreenClientError::EnvironmentMismatch { .. })
        ));
        let seen = server.await.unwrap();
        assert!(
            seen.iter()
                .all(|line| line.contains("/.well-known/t3/environment")),
            "nothing but the descriptor was asked for: {seen:?}"
        );
    }

    #[tokio::test]
    async fn fetches_status_with_the_bearer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut tcp = accept_after_discovery(&listener, "env-a", &mut Vec::new()).await;
            let mut buf = vec![0u8; 4096];
            let n = tcp.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let body =
                r#"{"available":true,"enabled":true,"socketPresent":false,"protocolVersion":1}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            tcp.write_all(reply.as_bytes()).await.unwrap();
            request
        });
        let base = Url::parse(&format!("http://{addr}/")).unwrap();
        let status = fetch_screen_status(&reqwest::Client::new(), &base, "tok-1", "env-a")
            .await
            .unwrap();
        assert!(status.is_usable(), "available and enabled");
        assert_eq!(status.protocol_version, Some(1), "protocol version");
        let request = server.await.unwrap();
        assert!(
            request.starts_with("get /api/screen/status"),
            "hits the status route"
        );
        assert!(
            request.contains("authorization: bearer tok-1"),
            "sends the bearer"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite fixes the handshake callback error"
    )]
    async fn host_screen_checks_the_environment_then_upgrades_with_the_bearer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let tcp = accept_after_discovery(&listener, "env-a", &mut Vec::new()).await;
            tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
                assert_eq!(req.uri().path(), "/api/screen/ws");
                assert!(req.headers()["authorization"] == "Bearer test-host");
                Ok(res)
            })
            .await
            .unwrap()
        });
        let session = connect_host_screen(&base, "test-host", "env-a")
            .await
            .unwrap();
        let _socket = server.await.unwrap();
        session.commands.close();
    }

    #[test]
    fn screen_probe_outcome_maps_status_and_errors_to_reasons() {
        let usable = ScreenStatusResponse {
            available: true,
            enabled: true,
            socket_present: true,
            protocol_version: Some(1),
        };
        assert_eq!(
            ScreenProbeOutcome::from_result(Ok(usable)),
            ScreenProbeOutcome::Usable(usable)
        );
        for off in [
            ScreenStatusResponse {
                available: true,
                enabled: false,
                socket_present: false,
                protocol_version: Some(1),
            },
            ScreenStatusResponse {
                available: false,
                enabled: false,
                socket_present: false,
                protocol_version: Some(1),
            },
        ] {
            assert_eq!(
                ScreenProbeOutcome::from_result(Ok(off)),
                ScreenProbeOutcome::Rejected(ScreenProbeRejection::ScreenSharingOff)
            );
        }
        assert_eq!(
            ScreenProbeOutcome::from_result(Err(ScreenClientError::Unavailable)),
            ScreenProbeOutcome::Rejected(ScreenProbeRejection::NoScreenView)
        );
        for auth in [
            ScreenClientError::HostUnauthorized,
            ScreenClientError::Forbidden,
            ScreenClientError::NoBearer,
        ] {
            assert_eq!(
                ScreenProbeOutcome::from_result(Err(auth)),
                ScreenProbeOutcome::Rejected(ScreenProbeRejection::NotAuthorized)
            );
        }
        assert_eq!(
            ScreenProbeOutcome::from_result(Err(ScreenClientError::Timeout)),
            ScreenProbeOutcome::Rejected(ScreenProbeRejection::TimedOut)
        );
    }
    use screen_transport::{Feedback, Frame as MediaFrame, PAYLOAD};
    use tokio::{
        net::UdpSocket,
        time::{Instant, timeout},
    };

    struct UdpStream {
        ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        udp: UdpSocket,
        session: ScreenSession,
        frame: MediaFrame,
    }

    impl UdpStream {
        async fn open() -> Self {
            let mut stream = Self::offer().await;
            stream.ready().await;
            stream
        }

        async fn offer() -> Self {
            Self::offer_for(ScreenIdentity::Instance(8)).await
        }

        async fn offer_for(target: ScreenIdentity<'_>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let udp = UdpSocket::bind(addr).await.unwrap();
            let base = Url::parse(&format!("http://{addr}/")).unwrap();
            let accept = async {
                match target {
                    ScreenIdentity::Instance(id) => descriptor(&listener, id).await,
                    ScreenIdentity::Node(_) => {
                        serve_descriptor(&listener, r#"{"version":1,"node":"mini"}"#).await
                    }
                }
                let (tcp, _) = listener.accept().await.unwrap();
                tcp.set_nodelay(true).unwrap();
                tokio_tungstenite::accept_async(tcp).await.unwrap()
            };
            let connect = async {
                match target {
                    ScreenIdentity::Instance(id) => connect_screen(&base, "test", id).await,
                    ScreenIdentity::Node(name) => connect_node_screen(&base, "test", name).await,
                }
            };
            let (mut ws, session) = tokio::join!(accept, connect);
            let offer = Offer::new([173; 24]);
            let hello = offer.hello(r#"{"type":"hello","protocol_version":1,"control_granted":true,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"secure_input":false,"screen_locked":false}"#).unwrap();
            ws.send(Message::text(hello)).await.unwrap();
            let mut bind = [0; 128];
            let (len, peer) = timeout(Duration::from_secs(2), udp.recv_from(&mut bind))
                .await
                .unwrap()
                .unwrap();
            assert!(bind[..len] == offer.bind());
            udp.connect(peer).await.unwrap();
            let frame = MediaFrame {
                session: offer.session,
                epoch: 1,
                first: 1,
                id: 1,
                sent_ms: 7,
            };
            let mut stream = Self {
                ws,
                udp,
                session: session.unwrap(),
                frame,
            };
            let event = stream.event().await;
            assert!(matches!(
                event,
                ScreenClientEvent::Control(ScreenServerMessage::Hello { .. })
            ));
            assert!(!format!("{event:?}").contains("173"));
            stream.config(1).await;
            stream.record(b"avcc").await;
            stream
                .ws
                .send(Message::binary(b"\x02initial".to_vec()))
                .await
                .unwrap();
            stream.video(b"\x02initial").await;
            stream
        }

        async fn event(&mut self) -> ScreenClientEvent {
            timeout(Duration::from_secs(2), self.session.events.recv())
                .await
                .unwrap()
                .unwrap()
        }

        async fn config(&mut self, epoch: u64) {
            self.frame.epoch = epoch;
            self.ws.send(Message::text(serde_json::json!({"type":"config","epoch":epoch,"display_id":1,"logical_width":1440,"logical_height":900,"encoded_width":1440,"encoded_height":900,"scale":1.0}).to_string())).await.unwrap();
            assert!(
                matches!(self.event().await,ScreenClientEvent::Control(ScreenServerMessage::Config{epoch:e,..}) if e==epoch)
            );
        }

        async fn record(&mut self, data: &[u8]) {
            let bytes = [&[1], data].concat();
            self.ws.send(Message::binary(bytes.clone())).await.unwrap();
            self.video(&bytes).await;
        }

        async fn ready(&mut self) {
            let barrier = Barrier::UdpReady {
                epoch: self.frame.epoch,
                first: self.frame.first,
            };
            self.ws
                .send(Message::text(serde_json::to_string(&barrier).unwrap()))
                .await
                .unwrap();
        }

        async fn video(&mut self, bytes: &[u8]) {
            assert_eq!(
                self.event().await,
                ScreenClientEvent::Video {
                    tag: ScreenTag::from_byte(bytes[0]).unwrap(),
                    payload: Bytes::copy_from_slice(&bytes[1..])
                }
            );
        }

        async fn fragment(&self, id: u64, bytes: &[u8], index: u16, resent: bool) {
            let mut buf = [0; MAX_PACKET];
            let packet = MediaFrame { id, ..self.frame }
                .packet(bytes, index, resent, &mut buf)
                .unwrap();
            self.udp.send(packet).await.unwrap();
        }

        async fn text(&mut self) -> String {
            timeout(Duration::from_secs(2), self.ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap()
                .to_string()
        }

        async fn feedback(&mut self) -> Feedback {
            serde_json::from_str(&self.text().await)
                .expect("receiver feedback, no keyframe request")
        }

        async fn report(&mut self, last: u64) {
            loop {
                if let Feedback::UdpReport { session, frame } = self.feedback().await {
                    assert_eq!((session, frame), (self.frame.session, last));
                    return;
                }
            }
        }
    }

    #[tokio::test]
    async fn node_screen_uses_verified_peer_for_udp_video() {
        let mut s = UdpStream::offer_for(ScreenIdentity::Node("mini")).await;
        s.ready().await;
        s.fragment(1, b"\x03node", 0, false).await;
        s.video(b"\x03node").await;
        assert!(s.session.commands.take_transport_stats().udp);
    }

    #[tokio::test]
    async fn udp_no_ready_keeps_ws_video_and_input_and_ignores_unbound_media() {
        let mut s = UdpStream::offer().await;
        s.fragment(1, b"\x02unbound", 0, false).await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        s.ws.send(Message::binary(b"\x03still ws".to_vec()))
            .await
            .unwrap();
        s.video(b"\x03still ws").await;
        s.session
            .commands
            .send(ScreenClientMessage::ReleaseAll)
            .unwrap();
        assert_eq!(
            s.text().await,
            encode_text(&ScreenClientMessage::ReleaseAll)
        );
        assert_eq!(
            s.session.commands.take_transport_stats(),
            ScreenTransportStats::default()
        );
    }

    #[tokio::test]
    async fn udp_retries_missing_fragment_and_rejects_non_media_and_conflicting_headers() {
        let mut s = UdpStream::open().await;
        s.fragment(1, b"\x01injected record", 0, false).await;
        let bytes = vec![2; PAYLOAD + 7];
        s.fragment(1, &bytes, 0, false).await;
        s.frame.sent_ms += 1;
        s.fragment(1, &bytes, 1, false).await;
        s.frame.sent_ms -= 1;
        for _ in 0..2 {
            assert_eq!(
                s.feedback().await,
                Feedback::UdpNack {
                    session: s.frame.session,
                    frame: 1,
                    missing: Some([1, 1])
                }
            );
        }
        assert!(s.session.events.try_recv().is_err());
        s.fragment(1, &bytes, 1, true).await;
        s.video(&bytes).await;
        s.report(1).await;
    }

    #[tokio::test]
    async fn udp_hello_fragment_repair_duplicates_and_report() {
        let mut s = UdpStream::open().await;
        let mut bytes = vec![3; 2 * PAYLOAD + 12];
        bytes[PAYLOAD + 12] = 9;
        for i in [2, 0, 2] {
            s.fragment(1, &bytes, i, false).await;
        }
        assert_eq!(
            s.feedback().await,
            Feedback::UdpNack {
                session: s.frame.session,
                frame: 1,
                missing: Some([1, 1])
            }
        );
        assert!(s.session.events.try_recv().is_err());
        s.fragment(1, &bytes, 1, true).await;
        s.video(&bytes).await;
        s.report(1).await;
        assert_eq!(
            s.session.commands.take_transport_stats(),
            ScreenTransportStats {
                udp: true,
                packets_resent: 1,
                frames_needing_keyframe: 0
            }
        );
        assert_eq!(s.session.commands.take_transport_stats().packets_resent, 0);
    }

    #[tokio::test]
    async fn udp_whole_frame_gap_holds_complete_deltas_in_order() {
        let mut s = UdpStream::open().await;
        s.fragment(3, b"\x03third", 0, false).await;
        s.fragment(2, b"\x03second", 0, false).await;
        assert_eq!(
            s.feedback().await,
            Feedback::UdpNack {
                session: s.frame.session,
                frame: 1,
                missing: None
            }
        );
        assert!(s.session.events.try_recv().is_err());
        s.fragment(1, b"\x03first", 0, true).await;
        for expected in [b"\x03first".as_slice(), b"\x03second", b"\x03third"] {
            s.video(expected).await;
        }
        s.report(3).await;
    }

    #[tokio::test]
    async fn udp_unrecoverable_gap_requests_once_then_waits_for_a_keyframe() {
        let mut s = UdpStream::open().await;
        let start = Instant::now();
        for id in 4..8 {
            s.fragment(id, b"\x03blocked", 0, false).await;
        }
        let mut nacks = 0;
        loop {
            let text = s.text().await;
            if text == encode_text(&ScreenClientMessage::RequestKeyframe) {
                break;
            }
            assert!(matches!(
                serde_json::from_str::<Feedback>(&text),
                Ok(Feedback::UdpNack { .. })
            ));
            nacks += 1;
        }
        assert!(nacks >= 3);
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert!(start.elapsed() < Duration::from_millis(250));
        s.fragment(8, b"\x03still blocked", 0, false).await;
        assert!(
            timeout(Duration::from_millis(160), s.ws.next())
                .await
                .is_err()
        );
        assert!(s.session.events.try_recv().is_err());
        s.fragment(9, b"\x02recovered", 0, false).await;
        s.video(b"\x02recovered").await;
        assert_eq!(
            s.session
                .commands
                .take_transport_stats()
                .frames_needing_keyframe,
            1
        );
    }

    #[tokio::test]
    async fn udp_early_media_waits_for_matching_epoch_and_repeated_decoder_record() {
        let mut s = UdpStream::open().await;
        let previous = s.frame;
        s.frame.session ^= 1;
        s.fragment(1, b"\x02wrong viewer", 0, false).await;
        s.frame = MediaFrame {
            epoch: 2,
            first: 2,
            ..previous
        };
        s.fragment(2, b"\x02new", 0, false).await;
        s.config(2).await;
        s.frame = previous;
        s.fragment(1, b"\x02stale", 0, false).await;
        s.frame = MediaFrame {
            epoch: 2,
            first: 2,
            ..previous
        };
        s.record(b"hvcc").await;
        assert!(s.session.events.try_recv().is_err());
        s.ready().await;
        s.video(b"\x02new").await;
        s.frame.first = 3;
        s.fragment(3, b"\x02next", 0, false).await;
        s.record(b"hvcc-again").await;
        s.ready().await;
        s.video(b"\x02next").await;
    }

    #[tokio::test]
    async fn udp_fallback_discards_late_packets_and_dependent_ws_deltas() {
        let mut s = UdpStream::open().await;
        s.fragment(1, b"\x03ok", 0, false).await;
        s.video(b"\x03ok").await;
        s.ws.send(Message::text(
            serde_json::to_string(&Barrier::UdpStop).unwrap(),
        ))
        .await
        .unwrap();
        s.ws.send(Message::binary(b"\x03unsafe".to_vec()))
            .await
            .unwrap();
        s.ws.send(Message::binary(b"\x02back".to_vec()))
            .await
            .unwrap();
        s.video(b"\x02back").await;
        s.fragment(2, b"\x03late", 0, false).await;
        s.ws.send(Message::binary(b"\x03safe".to_vec()))
            .await
            .unwrap();
        s.video(b"\x03safe").await;
        assert!(!s.session.commands.take_transport_stats().udp);
    }
}
