//! The screen view's HTTP and WebSocket client: `GET /api/screen/status` and
//! `GET /api/screen/ws`, authenticated with the connection's bearer.
//!
//! [`connect_screen`] opens the socket and splits it into a [`ScreenSession`]: an event
//! receiver ([`ScreenClientEvent`]: control messages, `avcC` records and access units, then
//! one final [`ScreenClientEvent::Closed`]) and a cloneable [`ScreenCommandSender`].
//!
//! Pointer moves are coalesced: the sender keeps only the newest `move` in one slot, so hover
//! traffic never queues behind clicks and keys, and a click is never sent before a move that
//! happened earlier. Every other message keeps its order.
//!
//! When the caller names the environment it expects, the server's descriptor
//! (`/.well-known/t3/environment`) must name it before the bearer is sent, so a VM that went
//! away and whose address now answers for another server never sees the token.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};
use url::Url;
use yawc::{Frame, OpCode, WebSocketError};

use super::protocol::{
    MAX_SCREEN_FRAME_BYTES, PointerKind, ScreenClientMessage, ScreenServerMessage, ScreenTag,
    encode_text, split_tagged,
};
use crate::Connection;

/// How long a status probe may take. Discovery probes every running environment, so a dead
/// one must not hold the list up.
pub const SCREEN_STATUS_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the WebSocket handshake, including the environment check, may take.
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

/// Why a status probe or a connection failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScreenClientError {
    #[error("no bearer token for this environment yet")]
    NoBearer,
    #[error("invalid screen url: {0}")]
    InvalidUrl(String),
    #[error("the screen view is not available on this server")]
    Unavailable,
    #[error("screen sharing is turned off on this server, or this session may not watch it")]
    Forbidden,
    #[error("the server refused this session's credentials")]
    Unauthorized,
    #[error("the Mac's screen helper is not running")]
    HelperUnavailable,
    #[error("too many viewers are watching this screen")]
    Busy,
    #[error("expected environment {expected}, but {actual} answered")]
    EnvironmentMismatch { expected: String, actual: String },
    #[error("could not confirm the server is environment {expected}")]
    EnvironmentUnverified { expected: String },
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
            403 => Self::Forbidden,
            404 => Self::Unavailable,
            502 => Self::HelperUnavailable,
            503 => Self::Busy,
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

    /// The session was revoked or expired: reconnecting with the same bearer fails.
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
    /// The newest pointer move not sent yet.
    pending_move: Mutex<Option<Sequenced>>,
    move_ready: Notify,
    closed: AtomicBool,
    /// Wakes the writer to close the socket.
    close: Notify,
}

impl ScreenCommandSender {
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
        // The move before this command goes into the queue ahead of it, so the Mac sees the
        // pointer arrive before the click; only moves after the last command stay coalesced.
        if let Some(pending) = slot.take() {
            self.tx.try_send(pending).map_err(send_error)?;
        }
        self.tx.try_send(item).map_err(send_error)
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

/// Decodes one WebSocket message from `/api/screen/ws`. `Ok(None)` for messages that carry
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

/// The `ws(s)://…/api/screen/ws` URL for a server's HTTP base.
///
/// # Errors
/// [`ScreenClientError::InvalidUrl`] for a base that is not `http(s)`.
pub fn screen_ws_url(http_base_url: &Url) -> Result<Url, ScreenClientError> {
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

/// `GET /api/screen/status` with `bearer_token`, within [`SCREEN_STATUS_TIMEOUT`].
///
/// # Errors
/// A [`ScreenClientError`] for a refused credential, an HTTP error, a timeout or a body that
/// is not a status.
pub async fn fetch_screen_status(
    http: &reqwest::Client,
    http_base_url: &Url,
    bearer_token: &str,
) -> Result<ScreenStatusResponse, ScreenClientError> {
    if bearer_token.trim().is_empty() {
        return Err(ScreenClientError::NoBearer);
    }
    let url = http_base_url
        .join("api/screen/status")
        .map_err(|err| ScreenClientError::InvalidUrl(err.to_string()))?;
    let request = async {
        let response = http
            .get(url)
            .bearer_auth(bearer_token)
            .header(reqwest::header::CACHE_CONTROL, "no-store")
            .send()
            .await
            .map_err(|err| ScreenClientError::Connection(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ScreenClientError::from_status(status.as_u16()));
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
/// current Tokio runtime. With `expected_environment`, the server must name that environment
/// first. Call it inside a Tokio runtime; [`Connection::connect_screen`] works from anywhere.
///
/// # Errors
/// A [`ScreenClientError`] when the environment check, the URL or the handshake fails.
pub async fn connect_screen(
    http_base_url: &Url,
    bearer_token: &str,
    expected_environment: Option<&str>,
) -> Result<ScreenSession, ScreenClientError> {
    if bearer_token.trim().is_empty() {
        return Err(ScreenClientError::NoBearer);
    }
    let ws_url = screen_ws_url(http_base_url)?;
    let auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer_token}"))
        .map_err(|_| ScreenClientError::Unauthorized)?;
    let handshake = async {
        if let Some(expected) = expected_environment {
            verify_environment(http_base_url, expected).await?;
        }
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
                WebSocketError::InvalidStatusCode(status) => ScreenClientError::from_status(status),
                other => ScreenClientError::Connection(other.to_string()),
            })
    };
    let ws = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
        .await
        .map_err(|_| ScreenClientError::Timeout)??;
    Ok(spawn_session(ws))
}

fn spawn_session(ws: yawc::TcpWebSocket) -> ScreenSession {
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
        let reason = loop {
            tokio::select! {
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
                    let event = match decode_ws_message(opcode, frame.into_payload()) {
                        Ok(Some(event)) => event,
                        Ok(None) => continue,
                        Err(err) => {
                            tracing::warn!("conn-client screen: dropped a message: {err}");
                            continue;
                        }
                    };
                    let delivered = match &event {
                        ScreenClientEvent::Video { tag: ScreenTag::DeltaFrame, .. } => {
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
                        ScreenClientEvent::Video { tag: ScreenTag::KeyFrame, .. } => {
                            skipping_deltas = false;
                            events_tx.send(event).await.is_ok()
                        }
                        _ => events_tx.send(event).await.is_ok(),
                    };
                    if !delivered {
                        break ScreenCloseReason::local("the consumer went away");
                    }
                }
                message = outbox.next(), if writer_open => {
                    let Some(message) = message else {
                        writer_open = false;
                        let _ = ws_write.send(Frame::close(yawc::close::CloseCode::Normal, "")).await;
                        continue;
                    };
                    let text = encode_text(&message);
                    if let Err(err) = ws_write.send(Frame::text(text)).await {
                        break ScreenCloseReason::local(format!("send failed: {err}"));
                    }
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
                    if let Err(err) = ws_write.send(Frame::text(text)).await {
                        break ScreenCloseReason::local(format!("send failed: {err}"));
                    }
                }
            }
        };
        shared.closed.store(true, Ordering::Release);
        let _ = events_tx.send(ScreenClientEvent::Closed(reason)).await;
    });

    ScreenSession {
        events: events_rx,
        commands,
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
    pub fn http_base_url(&self) -> &Url {
        &self.http_base_url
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

    /// The environment id the server names in its descriptor (`/.well-known/t3/environment`),
    /// read without credentials, or `None` when it does not answer in time. Safe to await from
    /// GPUI.
    pub async fn server_environment_id(&self) -> Option<String> {
        let base = self.http_base_url.clone();
        self.on_runtime(async move {
            let discovery = tokio::time::timeout(
                CONNECT_TIMEOUT,
                crate::driver::fetch_environment_discovery(&base),
            )
            .await
            .map_err(|_| ScreenClientError::Timeout)?;
            Ok(discovery.map(|d| d.environment_id))
        })
        .await
        .ok()
        .flatten()
    }

    /// [`fetch_screen_status`] on this connection's server. Safe to await from GPUI.
    ///
    /// # Errors
    /// See [`fetch_screen_status`].
    pub async fn fetch_screen_status(&self) -> Result<ScreenStatusResponse, ScreenClientError> {
        let token = self.current_bearer().ok_or(ScreenClientError::NoBearer)?;
        let http = self.http.clone();
        let base = self.http_base_url.clone();
        self.on_runtime(async move { fetch_screen_status(&http, &base, &token).await })
            .await
    }

    /// [`connect_screen`] on this connection's server, checking `expected_environment` (or,
    /// when `None`, the environment this connection was started for). Safe to await from GPUI;
    /// the socket runs on this connection's runtime.
    ///
    /// # Errors
    /// See [`connect_screen`].
    pub async fn connect_screen(
        &self,
        expected_environment: Option<String>,
    ) -> Result<ScreenSession, ScreenClientError> {
        let token = self.current_bearer().ok_or(ScreenClientError::NoBearer)?;
        let base = self.http_base_url.clone();
        let expected = expected_environment.or_else(|| self.expected_environment());
        self.on_runtime(async move { connect_screen(&base, &token, expected.as_deref()).await })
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
    fn builds_ws_urls_and_checks_environments() {
        let url = screen_ws_url(&Url::parse("https://vm.example:4100/").unwrap()).unwrap();
        assert_eq!(
            url.as_str(),
            "wss://vm.example:4100/api/screen/ws",
            "https -> wss"
        );
        assert!(
            screen_ws_url(&Url::parse("file:///tmp").unwrap()).is_err(),
            "only http(s) bases"
        );
        assert!(
            check_environment("env-a", "env-a").is_ok(),
            "the same environment passes"
        );
        assert_eq!(
            check_environment("env-a", "env-b"),
            Err(ScreenClientError::EnvironmentMismatch {
                expected: "env-a".to_owned(),
                actual: "env-b".to_owned()
            }),
            "another environment is refused"
        );
        assert_eq!(
            ScreenClientError::from_status(502),
            ScreenClientError::HelperUnavailable,
            "502 means the helper is not running"
        );
    }

    #[tokio::test]
    async fn fetches_status_with_the_bearer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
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
        let status = fetch_screen_status(&reqwest::Client::new(), &base, "tok-1")
            .await
            .unwrap();
        assert!(status.is_usable(), "available and enabled");
        assert_eq!(status.protocol_version, Some(1), "protocol version");
        let request = server.await.unwrap();
        assert!(
            request.starts_with("get /api/screen/status"),
            "hits the status route: {request}"
        );
        assert!(
            request.contains("authorization: bearer tok-1"),
            "sends the bearer"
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
            let (tcp, _) = listener.accept().await.unwrap();
            let mut auth = None;
            let mut ws =
                tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
                    assert_eq!(req.uri().path(), "/api/screen/ws", "the screen route");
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
        let mut session = connect_screen(&base, "tok-2", None).await.unwrap();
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
}
