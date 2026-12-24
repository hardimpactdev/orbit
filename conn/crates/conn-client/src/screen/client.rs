//! Remote Control for VMs and host Macs.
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
use screen_transport::{MAX_PACKET, Offer, ServiceText};
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};
use url::Url;
use yawc::{Frame, OpCode, WebSocketError};

use super::protocol::{
    CLOSE_REPLACED, CLOSE_REVOKED, CLOSE_SCREEN_DISABLED, MAX_SCREEN_FRAME_BYTES, PointerKind,
    ScreenClientMessage, ScreenServerMessage, ScreenTag, encode_text, split_tagged,
};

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
/// How long a recovery keyframe may go unanswered before it is asked for again.
const RECOVERY_RETRY: Duration = Duration::from_secs(1);
/// Requests after the first that may go unanswered before the session ends to reconnect.
const RECOVERY_RETRIES: u8 = 3;
/// Why a session ended after every recovery keyframe request went unanswered.
pub const RECOVERY_FAILED: &str = "keyframe recovery failed";

/// Why a Remote Control connection failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScreenClientError {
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
    /// A pointer coordinate or scroll delta is NaN or infinite. JSON has no such number, so it
    /// would arrive as an absent field; the socket stays open.
    #[error("a pointer coordinate or scroll delta is not a finite number")]
    NotFinite,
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
    bytes_received: AtomicU64,
    video_bytes: AtomicU64,
    udp_fallbacks: AtomicU64,
    /// Why video last fell back to the WebSocket, since the previous sample.
    udp_fallback_reason: Mutex<Option<&'static str>>,
    /// Deltas are dropped until a keyframe: the consumer fell behind, UDP stopped, or a UDP loss
    /// exhausted its repair window.
    recovering: AtomicBool,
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
    /// Wire bytes received: WebSocket message payloads and whole UDP datagrams.
    pub bytes_received: u64,
    /// Of those, media: WebSocket binary messages and UDP datagrams, not control text.
    pub video_bytes: u64,
    /// Times video fell back to the WebSocket: a `udp_stop`, a failed bind or a UDP socket
    /// error.
    pub udp_fallbacks: u64,
    /// Why the newest of those fallbacks happened, as a fixed label: `socket_error`,
    /// `udp_stop` or `bind_failed`.
    pub udp_fallback_reason: Option<&'static str>,
    /// At the sample: deltas are dropped until a keyframe arrives.
    pub recovering: bool,
}

impl Outbox {
    /// Counts one fallback to the WebSocket and why.
    fn fell_back(&self, reason: &'static str) {
        self.udp_fallbacks.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.udp_fallback_reason.lock() {
            *last = Some(reason);
        }
    }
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
            bytes_received: self.shared.bytes_received.swap(0, Ordering::Relaxed),
            video_bytes: self.shared.video_bytes.swap(0, Ordering::Relaxed),
            udp_fallbacks: self.shared.udp_fallbacks.swap(0, Ordering::Relaxed),
            udp_fallback_reason: self
                .shared
                .udp_fallback_reason
                .lock()
                .ok()
                .and_then(|mut reason| reason.take()),
            recovering: self.shared.recovering.load(Ordering::Relaxed),
        }
    }

    /// Queues `message`. A pointer move replaces a move not sent yet.
    ///
    /// # Errors
    /// [`ScreenSendError::Closed`] once the socket is gone, [`ScreenSendError::Full`] when the
    /// writer is far behind, [`ScreenSendError::NotFinite`] for a pointer with a NaN or
    /// infinite number, which is dropped.
    pub fn send(&self, message: ScreenClientMessage) -> Result<(), ScreenSendError> {
        if self.shared.closed.load(Ordering::Acquire) || self.tx.is_closed() {
            return Err(ScreenSendError::Closed);
        }
        if !has_finite_numbers(&message) {
            return Err(ScreenSendError::NotFinite);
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

/// Whether every number in `message` survives JSON: `serde_json` writes a NaN or infinite
/// float as `null`, which the helper reads as an absent field, so a broken scroll sample would
/// still start or end a gesture.
fn has_finite_numbers(message: &ScreenClientMessage) -> bool {
    match message {
        ScreenClientMessage::Pointer {
            x,
            y,
            dx,
            dy,
            fixed_dx,
            fixed_dy,
            ..
        } => {
            x.is_finite()
                && y.is_finite()
                && dx.is_none_or(f32::is_finite)
                && dy.is_none_or(f32::is_finite)
                && fixed_dx.is_none_or(f64::is_finite)
                && fixed_dy.is_none_or(f64::is_finite)
        }
        _ => true,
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
        let mut recovery = Recovery::default();
        // The helper's `hello` reports `pause`, so a `pause` this client sends parks video.
        let mut pausable = false;
        let reason = 'session: loop {
            // Every iteration publishes the state the previous one left, before any wait.
            let recovering =
                skipping_deltas || media.as_ref().is_some_and(udp::Receiver::waiting_key);
            shared.recovering.store(recovering, Ordering::Relaxed);
            recovery.track(recovering, tokio::time::Instant::now());
            let event = if let Some(bytes) = media.as_mut().and_then(udp::Receiver::pop) {
                last_inbound = tokio::time::Instant::now();
                match decode_ws_message(OpCode::Binary, bytes) {
                    Ok(Some(event)) => event,
                    _ => continue,
                }
            } else {
                tokio::select! {
                    received = async {
                        match &media {
                            Some(rx) => rx.socket.recv(&mut packet).await,
                            None => std::future::pending().await,
                        }
                    }, if media.is_some() => {
                        let Some(rx) = &mut media else { continue };
                        let drained = rx.drain(received, &mut packet, |len, resent| {
                            shared.bytes_received.fetch_add(len as u64, Ordering::Relaxed);
                            shared.video_bytes.fetch_add(len as u64, Ordering::Relaxed);
                            if resent {
                                shared.packets_resent.fetch_add(1, Ordering::Relaxed);
                            }
                        });
                        if let Err(error) = drained {
                            // A connected UDP socket may receive ICMP port-unreachable.
                            tracing::warn!(%error, "conn-client screen: UDP fallback to WebSocket: the UDP socket failed");
                            media = None;
                            shared.udp.store(false, Ordering::Relaxed);
                            shared.fell_back("socket_error");
                        }
                        continue;
                    }
                    () = async {
                        match recovery.due() {
                            Some(due) => tokio::time::sleep_until(due).await,
                            None => std::future::pending().await,
                        }
                    }, if recovery.due().is_some() && writer_open => {
                        if !recovery.fire(tokio::time::Instant::now()) {
                            tracing::warn!("conn-client screen: {RECOVERY_FAILED} after {RECOVERY_RETRIES} retries; reconnecting");
                            break ScreenCloseReason::local(RECOVERY_FAILED);
                        }
                        let text = encode_text(&ScreenClientMessage::RequestKeyframe);
                        if let Err(err) = send_unless_aborted(&mut ws_write, Frame::text(text), &shared.abort).await {
                            break err.reason();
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
                        shared.bytes_received.fetch_add(payload.len() as u64, Ordering::Relaxed);
                        if opcode == OpCode::Binary {
                            shared.video_bytes.fetch_add(payload.len() as u64, Ordering::Relaxed);
                        }
                        let event = if opcode == OpCode::Text {
                            // One parse: a UDP barrier for the receiver or a helper message.
                            match ServiceText::parse(&payload) {
                                Ok(ServiceText::Barrier(barrier)) => {
                                    // Without a bound receiver there is nothing to fence.
                                    if barrier == screen_transport::Barrier::UdpStop {
                                        if media.take().is_some() {
                                            tracing::warn!("conn-client screen: UDP fallback to WebSocket: the service sent udp_stop");
                                            skipping_deltas = true;
                                            shared.udp.store(false, Ordering::Relaxed);
                                            shared.fell_back("udp_stop");
                                        }
                                    } else if media.as_mut().is_some_and(|rx| rx.ready(barrier)) {
                                        shared.udp.store(true, Ordering::Relaxed);
                                    }
                                    continue;
                                }
                                Ok(ServiceText::Server(message)) => {
                                    if let ScreenServerMessage::Hello { pause, .. } = &message {
                                        pausable = *pause;
                                    }
                                    if matches!(message, ScreenServerMessage::Hello { .. })
                                        && peer.is_some()
                                        && let Some(offer) = Offer::parse_hello(&payload)
                                        && let Some(addr) = peer.take()
                                    {
                                        media = udp::Receiver::bind(addr, offer)
                                            .await
                                            .inspect_err(|error| tracing::warn!(%error, "conn-client screen: UDP fallback to WebSocket: cannot bind UDP"))
                                            .ok();
                                        if media.is_none() {
                                            shared.fell_back("bind_failed");
                                        }
                                    }
                                    ScreenClientEvent::Control(message)
                                }
                                Err(_) => {
                                    tracing::warn!("conn-client screen: dropped an invalid message");
                                    continue;
                                }
                            }
                        } else {
                            match decode_ws_message(opcode, payload) {
                                Ok(Some(event)) => event,
                                Ok(None) => continue,
                                Err(_) => {
                                    tracing::warn!("conn-client screen: dropped an invalid message");
                                    continue;
                                }
                            }
                        };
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
                        match message {
                            ScreenClientMessage::Pause if pausable => recovery.pause(),
                            ScreenClientMessage::Resume if pausable => recovery.resume(),
                            _ => {}
                        }
                        continue;
                    }
                    // A consumer that stopped reading without closing (it gave up on this socket)
                    // takes the socket with it, even while the service only answers pings. After
                    // `close` the queued commands still go out first; `abort` has its own branch.
                    () = events_tx.closed(), if !shared.closed.load(Ordering::Acquire) => {
                        if shared.closed.load(Ordering::Acquire) {
                            continue;
                        }
                        break ScreenCloseReason::local("the consumer went away");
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
                    recovery.track(false, tokio::time::Instant::now());
                    match deliver_unless_aborted(&events_tx, event, &shared.abort).await {
                        Ok(delivered) => delivered,
                        Err(reason) => break reason,
                    }
                }
                _ => match deliver_unless_aborted(&events_tx, event, &shared.abort).await {
                    Ok(delivered) => delivered,
                    Err(reason) => break reason,
                },
            };
            if !delivered {
                break ScreenCloseReason::local("the consumer went away");
            }
        };
        shared.closed.store(true, Ordering::Release);
        shared.recovering.store(false, Ordering::Relaxed);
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

/// The viewer's side of keyframe recovery. The request that starts a wait goes from where the
/// loss was seen; while no keyframe arrives it is asked again every [`RECOVERY_RETRY`], up to
/// [`RECOVERY_RETRIES`] times, and then the session ends so the viewer reconnects.
///
/// A paused helper sends no video and the service asks it for no keyframe, so no wait runs
/// while paused, not even for a loss seen just before or during the pause. Resuming starts a
/// fresh wait with the whole budget, which the resumed keyframe normally ends at once.
#[derive(Debug, Default)]
struct Recovery {
    /// When the keyframe was last asked for, and how many times again.
    asked: Option<(tokio::time::Instant, u8)>,
    /// A `pause` went to a helper that honours it, and no `resume` since.
    paused: bool,
}

impl Recovery {
    /// Starts the clock when video begins waiting and forgets it once video moves again.
    fn track(&mut self, recovering: bool, now: tokio::time::Instant) {
        if !recovering || self.paused {
            self.asked = None;
        } else if self.asked.is_none() {
            self.asked = Some((now, 0));
        }
    }

    fn due(&self) -> Option<tokio::time::Instant> {
        self.asked.map(|(at, _)| at + RECOVERY_RETRY)
    }

    fn pause(&mut self) {
        self.paused = true;
        self.asked = None;
    }

    fn resume(&mut self) {
        self.paused = false;
        self.asked = None;
    }

    /// True to ask again now; false once every retry went unanswered.
    fn fire(&mut self, now: tokio::time::Instant) -> bool {
        match self.asked {
            Some((_, retries)) if retries < RECOVERY_RETRIES => {
                self.asked = Some((now, retries + 1));
                true
            }
            _ => false,
        }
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

/// Hands `event` to the consumer, waiting for room, unless `abort` fires first: an abort
/// never waits on a consumer that stopped reading. False once the consumer is gone.
async fn deliver_unless_aborted(
    events: &mpsc::Sender<ScreenClientEvent>,
    event: ScreenClientEvent,
    abort: &Notify,
) -> Result<bool, ScreenCloseReason> {
    tokio::select! {
        sent = events.send(event) => Ok(sent.is_ok()),
        () = abort.notified() => Err(ScreenCloseReason::local(ABORTED)),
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
            fixed_dx: None,
            fixed_dy: None,
            is_continuous: None,
            scroll_phase: None,
            momentum_phase: None,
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
    async fn scroll_phases_keep_their_order_and_are_never_merged() {
        use crate::screen::protocol::{MomentumPhase, ScrollPhase};
        let scroll = |phase, momentum, dy: f32, fixed_dy| ScreenClientMessage::Pointer {
            epoch: 1,
            kind: PointerKind::Scroll,
            x: 0.5,
            y: 0.5,
            button: None,
            click_count: None,
            dx: Some(0.0),
            dy: Some(dy),
            precise: None,
            mods: 0,
            fixed_dx: Some(0.0),
            fixed_dy,
            is_continuous: Some(true),
            scroll_phase: Some(phase),
            momentum_phase: momentum,
        };
        let sent = [
            scroll(ScrollPhase::Began, None, 0.0, Some(0.0)),
            scroll(ScrollPhase::Changed, None, 0.0, Some(0.25)),
            scroll(ScrollPhase::Changed, None, 0.0, Some(0.25)),
            scroll(ScrollPhase::Changed, None, 3.0, Some(3.5)),
            scroll(ScrollPhase::Ended, None, 0.0, Some(0.0)),
            scroll(
                ScrollPhase::None,
                Some(MomentumPhase::Begin),
                6.0,
                Some(6.0),
            ),
            scroll(ScrollPhase::None, Some(MomentumPhase::End), 0.0, Some(0.0)),
        ];
        let (sender, mut reader) = command_channel();
        sender.send(pointer(PointerKind::Move, 0.1)).unwrap();
        for (index, message) in sent.iter().enumerate() {
            sender.send(message.clone()).unwrap();
            if index == 2 {
                // A move in the middle of a gesture goes between, not over, the scrolls.
                sender.send(pointer(PointerKind::Move, 0.7)).unwrap();
            }
        }
        assert_eq!(x_of(&reader.next().await.unwrap()), 0.1, "the move first");
        for (index, message) in sent.iter().enumerate() {
            assert_eq!(
                &reader.next().await.unwrap(),
                message,
                "scroll {index} arrives in order, even with no movement"
            );
            if index == 2 {
                assert_eq!(x_of(&reader.next().await.unwrap()), 0.7, "then the move");
            }
        }
        sender.close();
        assert!(reader.next().await.is_none(), "nothing else was queued");
    }

    #[tokio::test]
    async fn non_finite_numbers_are_refused_before_encoding_and_the_socket_stays_open() {
        use crate::screen::protocol::ScrollPhase;
        let scroll = |x: f32, dy: f32, fixed_dx: f64, fixed_dy: f64| ScreenClientMessage::Pointer {
            epoch: 1,
            kind: PointerKind::Scroll,
            x,
            y: 0.5,
            button: None,
            click_count: None,
            dx: Some(0.0),
            dy: Some(dy),
            precise: None,
            mods: 0,
            fixed_dx: Some(fixed_dx),
            fixed_dy: Some(fixed_dy),
            is_continuous: Some(true),
            scroll_phase: Some(ScrollPhase::Began),
            momentum_phase: None,
        };
        let (sender, mut reader) = command_channel();
        for refused in [
            scroll(0.5, 0.0, 0.0, f64::NAN),
            scroll(0.5, 0.0, f64::INFINITY, 0.0),
            scroll(0.5, f32::NEG_INFINITY, 0.0, 0.0),
            scroll(f32::NAN, 0.0, 0.0, 0.0),
            pointer(PointerKind::Move, f32::INFINITY),
        ] {
            assert_eq!(
                sender.send(refused.clone()),
                Err(ScreenSendError::NotFinite),
                "{refused:?} is refused"
            );
        }
        assert!(
            !sender.is_closed(),
            "a refused sample leaves the socket open"
        );
        let valid = scroll(0.5, 0.0, 0.0, 0.25);
        sender.send(valid.clone()).unwrap();
        assert_eq!(
            reader.next().await.unwrap(),
            valid,
            "the next valid event goes out, and nothing refused went before it"
        );
        sender.close();
        assert!(reader.next().await.is_none(), "nothing else was queued");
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
            (Some(crate::screen::CLOSE_HELPER_GONE), None),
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
    async fn a_consumer_that_leaves_closes_a_socket_that_only_answers_pings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            descriptor(&listener, 8).await;
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(Message::text(r#"{"type":"hello","protocol_version":1,"control_granted":true,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"secure_input":false,"screen_locked":false}"#)).await.unwrap();
            // No video: only pongs, until the viewer goes.
            while let Some(Ok(message)) = ws.next().await {
                if let Message::Text(text) = message
                    && text.contains("\"ping\"")
                {
                    let _ = ws.send(Message::text(r#"{"type":"pong"}"#)).await;
                }
            }
        });
        let base = Url::parse(&format!("http://{addr}/")).unwrap();
        let mut session = connect_screen(&base, "tok", 8).await.unwrap();
        assert!(matches!(
            session.events.recv().await,
            Some(ScreenClientEvent::Control(
                ScreenServerMessage::Hello { .. }
            ))
        ));
        // The viewer gave up on this socket (no video in time) without closing it.
        drop(session.events);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the server sees the socket go")
            .unwrap();
        drop(session.commands);
    }

    /// Disconnect queues input and `release_all`, closes, and drops the event receiver before
    /// the writer runs again: everything queued still goes out, in order, before the close.
    #[tokio::test(flavor = "current_thread")]
    async fn close_drains_queued_input_even_after_the_consumer_left() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            descriptor(&listener, 8).await;
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut texts = Vec::new();
            let mut closed = false;
            while let Some(Ok(message)) = ws.next().await {
                match message {
                    Message::Text(text) if !text.contains("\"ping\"") => {
                        texts.push(text.to_string())
                    }
                    Message::Close(_) => closed = true,
                    _ => {}
                }
            }
            (texts, closed)
        });
        let base = Url::parse(&format!("http://{addr}/")).unwrap();
        let session = connect_screen(&base, "tok", 8).await.unwrap();
        let key = |phase| ScreenClientMessage::Key {
            epoch: 1,
            phase,
            key: "a".into(),
            mods: 0,
        };
        // Enough input that the writer needs many turns: each is a chance for an early exit.
        let mut queued = Vec::new();
        for _ in 0..40 {
            queued.push(key(super::super::protocol::KeyPhase::Down));
            queued.push(key(super::super::protocol::KeyPhase::Up));
        }
        queued.push(ScreenClientMessage::ReleaseAll);
        // All before the session task runs again on this single-threaded runtime.
        for message in queued.clone() {
            session.commands.send(message).unwrap();
        }
        session.commands.close();
        drop(session.events);
        let (texts, closed) = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the socket closes")
            .unwrap();
        let expected: Vec<_> = queued.iter().map(encode_text).collect();
        assert_eq!(texts, expected, "every queued command, in order");
        assert!(closed, "a close frame follows them");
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

    #[tokio::test(start_paused = true)]
    async fn recovery_asks_three_more_times_a_second_apart_then_gives_up() {
        let mut recovery = Recovery::default();
        let start = tokio::time::Instant::now();
        recovery.track(false, start);
        assert_eq!(recovery.due(), None, "a healthy stream asks for nothing");
        recovery.track(true, start);
        for retry in 1..=RECOVERY_RETRIES {
            let due = recovery.due().unwrap();
            assert_eq!(due - start, RECOVERY_RETRY * u32::from(retry));
            // Still waiting: the clock is not restarted.
            recovery.track(true, due - Duration::from_millis(1));
            assert!(recovery.fire(due), "retry {retry}");
        }
        assert!(
            !recovery.fire(recovery.due().unwrap()),
            "reconnect once all are spent"
        );
        // A keyframe ends the wait; the next loss starts a fresh count.
        recovery.track(false, start);
        recovery.track(true, start);
        assert!(recovery.fire(start + RECOVERY_RETRY));
    }

    use screen_transport::{Barrier, Feedback, Frame as MediaFrame, PAYLOAD};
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
            // The service's TCP and UDP share one port. Another test may hold the UDP side of a
            // free TCP port, so take the first port free for both.
            let (listener, udp) = loop {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                if let Ok(udp) = UdpSocket::bind(listener.local_addr().unwrap()).await {
                    break (listener, udp);
                }
            };
            let addr = listener.local_addr().unwrap();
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
        let stats = s.session.commands.take_transport_stats();
        assert_eq!(
            (
                stats.udp,
                stats.packets_resent,
                stats.frames_needing_keyframe,
                stats.udp_fallbacks
            ),
            (false, 0, 0, 0),
            "still on the WebSocket without a fallback: {stats:?}"
        );
        assert!(
            stats.bytes_received > 0,
            "WebSocket video counts as received bytes"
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
        let stats = s.session.commands.take_transport_stats();
        // Three distinct datagrams, one resend and the WebSocket config, record and keyframe.
        assert!(
            stats.bytes_received > (2 * PAYLOAD) as u64,
            "datagrams count as received bytes: {stats:?}"
        );
        assert_eq!(
            stats,
            ScreenTransportStats {
                udp: true,
                packets_resent: 1,
                frames_needing_keyframe: 0,
                bytes_received: stats.bytes_received,
                video_bytes: stats.video_bytes,
                udp_fallbacks: 0,
                udp_fallback_reason: None,
                recovering: false,
            }
        );
        let next = s.session.commands.take_transport_stats();
        assert_eq!((next.packets_resent, next.bytes_received), (0, 0));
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
        // Two samples while the receiver waits for the keyframe, nothing presented: both say
        // so, the first with the blocked media it received.
        let waiting = s.session.commands.take_transport_stats();
        assert!(waiting.recovering && waiting.video_bytes > 0, "{waiting:?}");
        assert_eq!(waiting.frames_needing_keyframe, 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let still = s.session.commands.take_transport_stats();
        assert!(
            still.recovering,
            "the wait outlives the one-shot loss counter: {still:?}"
        );
        assert_eq!((still.frames_needing_keyframe, still.video_bytes), (0, 0));
        s.fragment(9, b"\x02recovered", 0, false).await;
        s.video(b"\x02recovered").await;
        let recovered = s.session.commands.take_transport_stats();
        assert!(
            !recovered.recovering,
            "the keyframe ends the wait: {recovered:?}"
        );
    }

    #[tokio::test]
    async fn a_full_event_queue_reports_recovery_until_the_keyframe() {
        let mut s = UdpStream::offer().await;
        // Nobody reads the events: the queue fills and later deltas are dropped.
        for n in 0..=EVENT_CAPACITY {
            s.ws.send(Message::binary(vec![0x03, u8::try_from(n % 256).unwrap()]))
                .await
                .unwrap();
        }
        assert_eq!(
            s.text().await,
            encode_text(&ScreenClientMessage::RequestKeyframe),
            "the overflow asks for a keyframe"
        );
        let first = s.session.commands.take_transport_stats();
        assert!(first.recovering && first.video_bytes > 0, "{first:?}");
        assert!(
            s.session.commands.take_transport_stats().recovering,
            "still waiting"
        );
        while s.session.events.try_recv().is_ok() {}
        s.ws.send(Message::binary(b"\x02key".to_vec()))
            .await
            .unwrap();
        s.video(b"\x02key").await;
        assert!(!s.session.commands.take_transport_stats().recovering);
    }

    /// Deltas dropped for a full event queue just before and during a pause start no recovery
    /// clock: the paused helper is asked for no keyframe, so the retries would end the session
    /// four seconds in. Resuming starts a fresh wait, and video goes on on the same socket.
    #[tokio::test]
    async fn a_paused_session_suspends_recovery_and_resumes_on_the_same_socket() {
        let mut s = UdpStream::offer().await;
        s.ws.send(Message::text(r#"{"type":"hello","protocol_version":1,"control_granted":true,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"secure_input":false,"screen_locked":false,"pause":true}"#))
            .await
            .unwrap();
        assert!(matches!(
            s.event().await,
            ScreenClientEvent::Control(ScreenServerMessage::Hello { pause: true, .. })
        ));
        let overflow = async |s: &mut UdpStream| {
            // Nobody reads the events: the queue fills and later deltas are dropped.
            for n in 0..=EVENT_CAPACITY {
                s.ws.send(Message::binary(vec![0x03, u8::try_from(n % 256).unwrap()]))
                    .await
                    .unwrap();
            }
            assert_eq!(
                s.text().await,
                encode_text(&ScreenClientMessage::RequestKeyframe),
                "the overflow asks for a keyframe"
            );
            while s.session.events.try_recv().is_ok() {}
        };
        // A loss as the viewer switches away from a busy stream, and another one while paused.
        overflow(&mut s).await;
        s.session.commands.send(ScreenClientMessage::Pause).unwrap();
        assert_eq!(s.text().await, encode_text(&ScreenClientMessage::Pause));
        // A keyframe the helper sent before it paused ends that wait; its trailing deltas
        // overflow again.
        s.ws.send(Message::binary(b"\x02trailing".to_vec()))
            .await
            .unwrap();
        s.video(b"\x02trailing").await;
        overflow(&mut s).await;

        // Past the whole retry budget: no request goes out and the session stays.
        tokio::time::pause();
        for _ in 0..2 * (RECOVERY_RETRIES + 1) {
            tokio::time::advance(RECOVERY_RETRY).await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        }
        tokio::time::resume();
        assert!(
            s.session.events.try_recv().is_err(),
            "the session did not close"
        );
        s.session
            .commands
            .send(ScreenClientMessage::Resume)
            .unwrap();
        assert_eq!(
            s.text().await,
            encode_text(&ScreenClientMessage::Resume),
            "no keyframe retries went out while paused"
        );

        // Resumed, the wait runs again with its whole budget.
        tokio::time::pause();
        tokio::time::advance(RECOVERY_RETRY).await;
        tokio::time::resume();
        assert_eq!(
            s.text().await,
            encode_text(&ScreenClientMessage::RequestKeyframe),
            "the first of a fresh set of retries"
        );
        s.ws.send(Message::binary(b"\x02resumed".to_vec()))
            .await
            .unwrap();
        s.video(b"\x02resumed").await;
        assert!(!s.session.commands.take_transport_stats().recovering);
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

    /// A burst of datagrams drains in bounded turns: input queued behind it still goes out.
    /// Exact delivery across the 64-datagram boundary is `udp::a_queued_burst_drains_64_a_turn_and_loses_nothing`.
    #[tokio::test]
    async fn udp_burst_never_starves_input() {
        let s = UdpStream::open().await;
        let junk = [0_u8; 600];
        for _ in 0..(udp::UDP_BATCH * 8) {
            s.udp.send(&junk).await.unwrap();
        }
        let mut s = s;
        s.session
            .commands
            .send(ScreenClientMessage::ReleaseAll)
            .unwrap();
        assert_eq!(
            timeout(Duration::from_millis(500), s.text()).await.unwrap(),
            encode_text(&ScreenClientMessage::ReleaseAll)
        );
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
        let stats = s.session.commands.take_transport_stats();
        assert!(!stats.udp);
        assert_eq!(stats.udp_fallbacks, 1, "the stop is one fallback");
        assert_eq!(stats.udp_fallback_reason, Some("udp_stop"), "and says why");
    }
}
