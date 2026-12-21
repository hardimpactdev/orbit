//! The screen view: a Mac's desktop, relayed from `Factory Portal.app` to
//! Commander.
//!
//! - `GET /api/screen/status`: whether this server can serve it, whether `screen.json` turns
//!   it on, and whether the helper's socket is there. Needs `terminal:read`.
//! - `GET /api/screen/ws`: the stream. A `media` ticket (`wsTicket`) or a bearer header with
//!   `terminal:read` opens it; `terminal:operate` may also control the Mac. It answers `404`
//!   where the screen view is unavailable (off macOS) and `403` while `screen.json` has it off.
//!
//! One helper connection serves every client ([`ScreenHub`]). The hub dials the helper's Unix
//! socket for the first client and drops it after the last, so the helper captures only while
//! someone watches. Frames and messages follow `conn_ws::screen`.
//!
//! - **Control lease.** One client controls at a time. A client with `terminal:operate` takes
//!   the lease when it connects or sends `claim_control`; the newest wins. Each change tells
//!   both clients with a fresh `hello` and sends `release_all` to the helper, so no key or
//!   button stays held. Input and clipboard messages from any other client are dropped here,
//!   and so is a `configure` that changes the Mac's display (`mode`, `logical_width`,
//!   `logical_height`): only the controller reshapes the desktop. A `configure` that only
//!   bounds the encoded size or rate is not input.
//!   A clipboard reply goes only to the controller that asked for it: one asked for before a
//!   handoff or a disconnect goes to no one.
//! - **Backpressure.** Each client has a bounded queue. When it is full, delta frames are
//!   dropped until the next IDR and the helper is asked for one; the newest queued `avcC`
//!   stays ahead of that IDR. The helper's reader never waits for a client. A client that
//!   falls behind on control messages is closed. Keyframe requests, from any client or the
//!   hub, may be lost and are coalesced while one is unanswered, so no viewer can fill the
//!   helper's queue with them.
//! - **Revocation.** A revoked or expired session closes its socket with code `4401`.
//! - **Switch-off.** While a helper link is up, the hub reads `screen.json` every second. When
//!   it turns the screen view off (or cannot be read), the hub closes every client with code
//!   `4403` and hangs up on the helper, which releases every held key and button when its
//!   client leaves.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, rejection::WebSocketUpgradeRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use conn_ws::screen::{
    MAX_SCREEN_CLIPBOARD_BYTES, SCREEN_LENGTH_PREFIX_BYTES, SCREEN_PROTOCOL_VERSION,
    ScreenClientMessage, ScreenServerMessage, ScreenTag, encode_uds_json, parse_uds_length,
    split_tagged,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::{Notify, mpsc},
};

use crate::{
    AppState,
    auth::Principal,
    screen_config::{self, ScreenPaths},
    session::{
        CLOSE_SERVICE_RESTART, CLOSE_SERVICE_RESTART_REASON, RESTART_CLOSE_TIMEOUT, Shutdown,
        wait_shutdown,
    },
};

/// The least a caller needs to watch.
const READ_SCOPE: &str = "terminal:read";
/// What a caller needs to control the Mac.
const CONTROL_SCOPE: &str = "terminal:operate";
/// The close code of a revoked or expired session.
pub(crate) const CLOSE_REVOKED: u16 = 4401;
const CLOSE_REVOKED_REASON: &str = "access revoked";
/// The helper went away; the client may reconnect.
const CLOSE_HELPER_GONE: u16 = 1011;
/// The client did not read its control messages.
const CLOSE_TOO_SLOW: u16 = 1008;
/// `screen.json` turned the screen view off while the client watched.
pub(crate) const CLOSE_SCREEN_DISABLED: u16 = 4403;
const CLOSE_SCREEN_DISABLED_REASON: &str = "screen sharing turned off";
/// How often a live link reads `screen.json`.
const CONFIG_POLL: Duration = Duration::from_secs(1);
/// How long an unanswered keyframe request holds back the next one.
const KEYFRAME_REQUEST_HOLD: Duration = Duration::from_secs(1);
/// Clipboard requests that may wait for the helper's reply.
const MAX_PENDING_CLIPBOARD: usize = 8;
/// The largest client message: a 1 MiB clipboard text, JSON-escaped.
const MAX_CLIENT_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// Video frames a client may have waiting before deltas are dropped.
const MAX_QUEUED_VIDEO_FRAMES: usize = 8;
/// Video bytes a client may have waiting before deltas are dropped.
const MAX_QUEUED_VIDEO_BYTES: usize = 8 * 1024 * 1024;
/// Control messages a client may have waiting before it is closed.
const MAX_QUEUED_CONTROL: usize = 64;
/// Frames that may wait for the helper's socket.
const HELPER_QUEUE: usize = 256;
/// Clients one server serves at once.
const MAX_CLIENTS: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// What may wait in a WebSocket's send buffer, about two large IDR frames.
const SEND_HIGH_WATER_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn router() -> Router<AppState> {
    // Literal paths, so tools/bump-report.mjs sees the routes.
    Router::new()
        .route("/api/screen/status", get(status))
        .route("/api/screen/ws", get(ws))
}

/// What `screen.json` and the platform allow right now.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    available: bool,
    enabled: bool,
    socket: Option<PathBuf>,
    socket_present: bool,
}

/// The one helper connection and the clients it serves. A field of `Deps`.
#[derive(Debug)]
pub struct ScreenHub {
    paths: ScreenPaths,
    /// Whether this server serves the screen view: macOS, or a test that brings its own helper.
    available: bool,
    state: Mutex<HubState>,
    /// Held while a client joins, so two first viewers never both dial the helper: it serves
    /// one connection at a time and would drop the first for the second.
    dial: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct HubState {
    next_id: u64,
    link: Option<Link>,
}

/// A live helper connection.
#[derive(Debug)]
struct Link {
    /// Tells this link's late events from a later link's.
    generation: u64,
    to_helper: mpsc::Sender<Vec<u8>>,
    clients: Vec<Client>,
    controller: Option<u64>,
    /// The helper's last `hello`, `config` and `avcC`, for clients that join later.
    hello: Option<ScreenServerMessage>,
    config: Option<Utf8Bytes>,
    avc_config: Option<Bytes>,
    /// Who asked for each `get_clipboard` the helper has not answered yet, oldest first. The
    /// helper answers in order; `None` marks a request whose asker lost the lease.
    clipboard_requests: VecDeque<Option<u64>>,
    /// When the unanswered keyframe request went out. Later ones wait for its IDR, which
    /// every client gets.
    keyframe_asked: Option<Instant>,
    /// A critical message did not fit the helper's queue: the link must go.
    broken: bool,
    /// `None` once the task hangs up by itself.
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        // Drops the socket: the helper stops capturing and releases its input.
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[derive(Debug)]
struct Client {
    id: u64,
    can_control: bool,
    queue: Arc<ClientQueue>,
}

/// Why a client could not join.
#[derive(Debug)]
enum JoinError {
    Full,
    Dial(std::io::Error),
}

impl ScreenHub {
    /// The production hub: paths from the environment, available on macOS only.
    #[must_use]
    pub fn from_env() -> Arc<Self> {
        Self::new(ScreenPaths::from_env(), screen_config::platform_supported())
    }

    pub(crate) fn new(paths: ScreenPaths, available: bool) -> Arc<Self> {
        Arc::new(Self {
            paths,
            available,
            state: Mutex::new(HubState::default()),
            dial: tokio::sync::Mutex::new(()),
        })
    }

    /// Reads `screen.json` and looks for the socket. Blocking.
    fn settings(&self) -> Settings {
        let off = Settings {
            available: self.available,
            enabled: false,
            socket: None,
            socket_present: false,
        };
        if !self.available {
            return off;
        }
        let Some(path) = self.paths.config.as_deref() else {
            return off;
        };
        let config = match screen_config::load(path) {
            Ok(config) => config,
            Err(error) => {
                eprintln!(
                    "conn-server: screen config {} unreadable, screen view off: {error}",
                    path.display()
                );
                return off;
            }
        };
        let socket = self.paths.socket(&config);
        Settings {
            available: true,
            enabled: config.enabled,
            socket_present: socket.as_deref().is_some_and(screen_config::is_socket),
            socket,
        }
    }

    /// Adds a client, dialing the helper first if no one else watches.
    async fn join(
        self: &Arc<Self>,
        can_control: bool,
        socket: PathBuf,
    ) -> Result<ClientHandle, JoinError> {
        let _dialing = self.dial.lock().await;
        let watching = self.lock().link.as_ref().map(|l| l.clients.len());
        let dialed = match watching {
            Some(clients) if clients >= MAX_CLIENTS => return Err(JoinError::Full),
            Some(_) => None,
            None => {
                let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&socket))
                    .await
                    .map_err(|_| {
                        JoinError::Dial(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "Factory Portal did not accept",
                        ))
                    })?
                    .map_err(JoinError::Dial)?;
                Some(stream)
            }
        };
        let queue = Arc::new(ClientQueue::default());
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        // Only a join, under `dial`, makes a link; the one seen above may have ended since.
        if state.link.is_none() {
            let Some(stream) = dialed else {
                return Err(JoinError::Dial(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "Factory Portal went away",
                )));
            };
            let (to_helper, from_hub) = mpsc::channel(HELPER_QUEUE);
            let generation = id;
            let task = tokio::spawn(upstream(self.clone(), generation, stream, from_hub));
            state.link = Some(Link {
                generation,
                to_helper,
                clients: Vec::new(),
                controller: None,
                hello: None,
                config: None,
                avc_config: None,
                clipboard_requests: VecDeque::new(),
                keyframe_asked: None,
                broken: false,
                task: Some(task),
            });
        }
        let Some(link) = state.link.as_mut() else {
            return Err(JoinError::Full);
        };
        if link.clients.len() >= MAX_CLIENTS {
            return Err(JoinError::Full);
        }
        link.clients.push(Client {
            id,
            can_control,
            queue: queue.clone(),
        });
        // A late joiner gets the state so far, then waits for an IDR to start decoding.
        if can_control {
            link.hand_control_to(id);
        } else if let Some(hello) = link.hello_text(false) {
            queue.push_text(hello);
        }
        if let Some(config) = &link.config {
            queue.push_text(config.clone());
        }
        if let Some(avc) = link.avc_config.clone() {
            queue.push_video(ScreenTag::AvcConfig, avc);
            link.request_keyframe();
        }
        let broken = link.broken;
        state.drop_broken_link();
        if broken {
            return Err(JoinError::Dial(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Factory Portal is not reading",
            )));
        }
        drop(state);
        Ok(ClientHandle {
            hub: self.clone(),
            id,
            queue,
        })
    }

    fn leave(&self, id: u64) {
        let mut state = self.lock();
        let Some(link) = state.link.as_mut() else {
            return;
        };
        link.clients.retain(|c| c.id != id);
        if link.controller == Some(id) {
            link.controller = None;
            link.forget_clipboard_requests();
            link.send(&ScreenClientMessage::ReleaseAll, Delivery::Critical);
        }
        if link.clients.is_empty() {
            // The last viewer left: hang up, so the helper stops capturing.
            state.link = None;
        } else {
            state.drop_broken_link();
        }
    }

    /// Acts on one message from client `id`.
    fn on_client(&self, id: u64, message: ScreenClientMessage) {
        let mut state = self.lock();
        let Some(link) = state.link.as_mut() else {
            return;
        };
        let Some(client) = link.clients.iter().find(|c| c.id == id) else {
            return;
        };
        let can_control = client.can_control;
        let queue = client.queue.clone();
        let controls = link.controller == Some(id);
        match message {
            ScreenClientMessage::Ping { ts } => {
                queue.push_text(server_text(&ScreenServerMessage::Pong { ts }));
            }
            ScreenClientMessage::ClaimControl if can_control => {
                if !controls {
                    link.hand_control_to(id);
                }
            }
            // A viewer's input, or a `configure` that would change the display, is dropped
            // without a word: it may not act on the Mac.
            message if message.needs_control() && !can_control => {}
            message if message.needs_control() && !controls => {
                queue.push_text(error_text(
                    "control_not_held",
                    "another client controls the screen; send claim_control first",
                ));
            }
            ScreenClientMessage::SetClipboard { text }
                if text.len() > MAX_SCREEN_CLIPBOARD_BYTES =>
            {
                queue.push_text(error_text(
                    "clipboard_too_large",
                    "clipboard text is above 1 MiB",
                ));
            }
            // Only the controller (or anyone, while no one controls) picks the stream size.
            // A display change needed the lease above; this is an encoding-only `configure`.
            ScreenClientMessage::Configure { .. } if link.controller.is_some() && !controls => {}
            ScreenClientMessage::RequestKeyframe => link.request_keyframe(),
            ScreenClientMessage::GetClipboard => {
                if link.clipboard_requests.len() >= MAX_PENDING_CLIPBOARD {
                    queue.push_text(error_text(
                        "clipboard_busy",
                        "earlier clipboard requests are still waiting",
                    ));
                } else {
                    link.clipboard_requests.push_back(Some(id));
                    link.send(&ScreenClientMessage::GetClipboard, Delivery::Critical);
                }
            }
            message => link.send(&message, Delivery::Critical),
        }
        state.drop_broken_link();
    }

    /// Acts on one JSON message from the helper.
    fn on_helper_json(&self, generation: u64, text: &[u8]) {
        let message: ScreenServerMessage = match serde_json::from_slice(text) {
            Ok(message) => message,
            Err(error) => {
                eprintln!("conn-server: Factory Portal sent an unreadable message: {error}");
                return;
            }
        };
        let mut state = self.lock();
        let Some(link) = state.link.as_mut().filter(|l| l.generation == generation) else {
            return;
        };
        match &message {
            ScreenServerMessage::Hello { .. } => {
                link.hello = Some(message);
                for client in &link.clients {
                    let granted = link.controller == Some(client.id);
                    if let Some(hello) = link.hello_text(granted) {
                        client.queue.push_text(hello);
                    }
                }
            }
            ScreenServerMessage::Config { .. } => {
                let text = server_text(&message);
                link.config = Some(text.clone());
                // A new epoch may change dimensions or codec; drop the older decoder record
                // so a late joiner never sees it paired with the new config.
                link.avc_config = None;
                for client in &link.clients {
                    client.queue.push_text(text.clone());
                }
            }
            // Clipboard text goes to the controller that asked for it, and to no one else.
            ScreenServerMessage::Clipboard { .. } => {
                let asker = link.clipboard_requests.pop_front().flatten();
                if let Some(client) = link
                    .clients
                    .iter()
                    .find(|c| Some(c.id) == asker && asker == link.controller)
                {
                    client.queue.push_text(server_text(&message));
                }
            }
            ScreenServerMessage::ClipboardAck => {
                if let Some(client) = link.clients.iter().find(|c| Some(c.id) == link.controller) {
                    client.queue.push_text(server_text(&message));
                }
            }
            ScreenServerMessage::Error { .. } => {
                let text = server_text(&message);
                for client in &link.clients {
                    client.queue.push_text(text.clone());
                }
            }
            // The server answers pings itself.
            ScreenServerMessage::Pong { .. } => {}
        }
    }

    /// Fans one video frame (`[tag][payload]`) out to every client.
    fn on_helper_video(&self, generation: u64, tag: ScreenTag, frame: Bytes) {
        let mut state = self.lock();
        let Some(link) = state.link.as_mut().filter(|l| l.generation == generation) else {
            return;
        };
        match tag {
            ScreenTag::AvcConfig => link.avc_config = Some(frame.clone()),
            // The IDR that answers every request so far.
            ScreenTag::KeyFrame => link.keyframe_asked = None,
            ScreenTag::DeltaFrame | ScreenTag::Json => {}
        }
        let mut need_key = false;
        for client in &link.clients {
            need_key |= client.queue.push_video(tag, frame.clone()) == Pushed::NeedKeyframe;
        }
        if need_key {
            link.request_keyframe();
        }
    }

    /// Ends link `generation` and closes every client with `code`. With `detach`, the link's
    /// task is left to hang up by itself. False when that link is already gone.
    fn close_link(&self, generation: u64, code: u16, reason: &'static str, detach: bool) -> bool {
        let mut state = self.lock();
        if !state
            .link
            .as_ref()
            .is_some_and(|l| l.generation == generation)
        {
            return false;
        }
        let Some(mut link) = state.link.take() else {
            return false;
        };
        if detach {
            link.task = None;
        }
        for client in &link.clients {
            client.queue.close(code, reason);
        }
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        crate::lock(&self.state)
    }
}

impl HubState {
    /// A link whose helper queue overflowed may have lost a key release: hang up, so the
    /// helper releases everything itself.
    fn drop_broken_link(&mut self) {
        if self.link.as_ref().is_some_and(|l| l.broken)
            && let Some(link) = self.link.take()
        {
            for client in &link.clients {
                client
                    .queue
                    .close(CLOSE_HELPER_GONE, "Factory Portal stalled");
            }
        }
    }
}

/// Whether a message to the helper may be lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    /// A keyframe request: a later one does the same.
    Lossy,
    /// Input: losing it could leave a key held, so a full queue breaks the link.
    Critical,
}

impl Link {
    /// Asks the helper for an IDR unless an earlier request is still unanswered: that IDR
    /// reaches every client anyway. Requests may be lost, so a viewer cannot fill the queue.
    fn request_keyframe(&mut self) {
        if self
            .keyframe_asked
            .is_some_and(|at| at.elapsed() < KEYFRAME_REQUEST_HOLD)
        {
            return;
        }
        self.keyframe_asked = Some(Instant::now());
        self.send(&ScreenClientMessage::RequestKeyframe, Delivery::Lossy);
    }

    /// The lease moved: no clipboard reply asked for so far goes to anyone.
    fn forget_clipboard_requests(&mut self) {
        self.clipboard_requests.iter_mut().for_each(|r| *r = None);
    }

    fn send(&mut self, message: &ScreenClientMessage, delivery: Delivery) {
        let Ok(frame) = encode_uds_json(message) else {
            return;
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.to_helper.try_send(frame)
            && delivery == Delivery::Critical
        {
            eprintln!("conn-server: Factory Portal is not reading; hanging up");
            self.broken = true;
        }
    }

    /// Gives client `id` the lease and tells the previous holder.
    fn hand_control_to(&mut self, id: u64) {
        let previous = self.controller.replace(id);
        self.forget_clipboard_requests();
        // Whatever the last controller held is released before the new one acts.
        self.send(&ScreenClientMessage::ReleaseAll, Delivery::Critical);
        for client in &self.clients {
            let granted = client.id == id;
            if (granted || Some(client.id) == previous)
                && let Some(hello) = self.hello_text(granted)
            {
                client.queue.push_text(hello);
            }
        }
    }

    /// The helper's `hello` with `control_granted` for one client.
    fn hello_text(&self, granted: bool) -> Option<Utf8Bytes> {
        let mut hello = self.hello.clone()?;
        if let ScreenServerMessage::Hello {
            control_granted, ..
        } = &mut hello
        {
            *control_granted = granted;
        }
        Some(server_text(&hello))
    }
}

fn server_text(message: &ScreenServerMessage) -> Utf8Bytes {
    // These plain enums always serialize.
    serde_json::to_string(message).unwrap_or_default().into()
}

fn error_text(code: &str, message: &str) -> Utf8Bytes {
    server_text(&ScreenServerMessage::Error {
        code: code.into(),
        message: message.into(),
    })
}

/// One client's place in the hub; leaving it removes the client.
#[derive(Debug)]
struct ClientHandle {
    hub: Arc<ScreenHub>,
    id: u64,
    queue: Arc<ClientQueue>,
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.hub.leave(self.id);
    }
}

/// What a client will be sent, in order.
#[derive(Clone, Debug, PartialEq)]
enum Outbound {
    Text(Utf8Bytes),
    Video { tag: ScreenTag, frame: Bytes },
}

/// The result of queuing a video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pushed {
    Queued,
    /// Dropped while waiting for an IDR.
    Dropped,
    /// Dropped, and the client now waits for an IDR: ask the helper for one.
    NeedKeyframe,
}

/// A bounded, ordered queue of what one client is sent. The hub pushes without waiting;
/// the client's writer takes from it.
#[derive(Debug, Default)]
struct ClientQueue {
    state: Mutex<QueueState>,
    ready: Notify,
}

#[derive(Debug, Default)]
struct QueueState {
    items: VecDeque<Outbound>,
    video_frames: usize,
    video_bytes: usize,
    control: usize,
    /// Deltas are useless until the next IDR.
    awaiting_keyframe: bool,
    closed: Option<(u16, &'static str)>,
}

impl QueueState {
    fn full_of_video(&self, next: usize) -> bool {
        self.video_frames >= MAX_QUEUED_VIDEO_FRAMES
            || self.video_bytes.saturating_add(next) > MAX_QUEUED_VIDEO_BYTES
    }

    /// Drops queued video: a newer IDR or `avcC` replaces it. With `keep_config`, the newest
    /// queued `avcC` stays, so the IDR that follows can be decoded.
    fn purge_video(&mut self, keep_config: bool) {
        let newest_config = keep_config
            .then(|| {
                self.items.iter().rposition(|item| {
                    matches!(
                        item,
                        Outbound::Video {
                            tag: ScreenTag::AvcConfig,
                            ..
                        }
                    )
                })
            })
            .flatten();
        let mut index = 0;
        self.video_frames = 0;
        self.video_bytes = 0;
        self.items.retain(|item| {
            let keep = match item {
                Outbound::Text(_) => true,
                Outbound::Video { frame, .. } if Some(index) == newest_config => {
                    self.video_frames += 1;
                    self.video_bytes = self.video_bytes.saturating_add(frame.len());
                    true
                }
                Outbound::Video { .. } => false,
            };
            index += 1;
            keep
        });
    }
}

impl ClientQueue {
    fn push_text(&self, text: Utf8Bytes) {
        let mut state = crate::lock(&self.state);
        if state.closed.is_some() {
            return;
        }
        if state.control >= MAX_QUEUED_CONTROL {
            state.closed = Some((CLOSE_TOO_SLOW, "client too slow"));
        } else {
            state.control += 1;
            state.items.push_back(Outbound::Text(text));
        }
        drop(state);
        self.ready.notify_one();
    }

    fn push_video(&self, tag: ScreenTag, frame: Bytes) -> Pushed {
        let mut state = crate::lock(&self.state);
        if state.closed.is_some() {
            return Pushed::Dropped;
        }
        match tag {
            ScreenTag::DeltaFrame if state.awaiting_keyframe => return Pushed::Dropped,
            ScreenTag::DeltaFrame if state.full_of_video(frame.len()) => {
                state.awaiting_keyframe = true;
                return Pushed::NeedKeyframe;
            }
            ScreenTag::DeltaFrame | ScreenTag::Json => {}
            ScreenTag::KeyFrame => {
                state.awaiting_keyframe = false;
                if state.full_of_video(frame.len()) {
                    state.purge_video(true);
                }
            }
            ScreenTag::AvcConfig => {
                // A new decoder configuration: older frames are stale, an IDR follows.
                state.purge_video(false);
                state.awaiting_keyframe = true;
            }
        }
        state.video_frames += 1;
        state.video_bytes = state.video_bytes.saturating_add(frame.len());
        state.items.push_back(Outbound::Video { tag, frame });
        drop(state);
        self.ready.notify_one();
        Pushed::Queued
    }

    fn close(&self, code: u16, reason: &'static str) {
        crate::lock(&self.state)
            .closed
            .get_or_insert((code, reason));
        self.ready.notify_one();
    }

    /// The next item, or the close code once the queue is closed.
    async fn next(&self) -> Result<Outbound, (u16, &'static str)> {
        loop {
            {
                let mut state = crate::lock(&self.state);
                if let Some(closed) = state.closed {
                    return Err(closed);
                }
                if let Some(item) = state.items.pop_front() {
                    match &item {
                        Outbound::Text(_) => state.control = state.control.saturating_sub(1),
                        Outbound::Video { frame, .. } => {
                            state.video_frames = state.video_frames.saturating_sub(1);
                            state.video_bytes = state.video_bytes.saturating_sub(frame.len());
                        }
                    }
                    return Ok(item);
                }
            }
            // One consumer: a notification before this wait leaves a permit, so none is lost.
            self.ready.notified().await;
        }
    }
}

/// Reads frames from the helper and writes the hub's frames to it, until either side ends.
async fn upstream(
    hub: Arc<ScreenHub>,
    generation: u64,
    stream: UnixStream,
    mut from_hub: mpsc::Receiver<Vec<u8>>,
) {
    let (mut reader, mut writer) = stream.into_split();
    let read = async {
        loop {
            let mut prefix = [0u8; SCREEN_LENGTH_PREFIX_BYTES];
            if reader.read_exact(&mut prefix).await.is_err() {
                return;
            }
            let len = match parse_uds_length(prefix) {
                Ok(len) => len,
                Err(error) => {
                    eprintln!("conn-server: Factory Portal sent a bad frame: {error}");
                    return;
                }
            };
            let mut body = vec![0u8; len];
            if reader.read_exact(&mut body).await.is_err() {
                return;
            }
            let tag = match split_tagged(&body) {
                Ok((tag, _)) => tag,
                Err(error) => {
                    eprintln!("conn-server: Factory Portal sent a bad frame: {error}");
                    return;
                }
            };
            if tag == ScreenTag::Json {
                hub.on_helper_json(generation, body.get(1..).unwrap_or_default());
            } else {
                // The frame without its prefix is the WebSocket message as it is.
                hub.on_helper_video(generation, tag, Bytes::from(body));
            }
        }
    };
    let write = async {
        while let Some(frame) = from_hub.recv().await {
            if writer.write_all(&frame).await.is_err() {
                return;
            }
        }
    };
    let switched_off = tokio::select! {
        () = read => false,
        () = write => false,
        () = until_switched_off(&hub) => true,
    };
    if !switched_off {
        hub.close_link(
            generation,
            CLOSE_HELPER_GONE,
            "Factory Portal disconnected",
            false,
        );
        return;
    }
    // The clients go first, so no input follows; then the socket closes. No `release_all` is
    // written: the select may have cut a frame off mid-write, and the helper releases every
    // held key and button whenever its client disconnects.
    hub.close_link(
        generation,
        CLOSE_SCREEN_DISABLED,
        CLOSE_SCREEN_DISABLED_REASON,
        true,
    );
    drop(writer);
    drop(reader);
}

/// Returns once `screen.json` no longer turns the screen view on: off, unreadable or invalid.
async fn until_switched_off(hub: &Arc<ScreenHub>) {
    loop {
        tokio::time::sleep(CONFIG_POLL).await;
        let hub = hub.clone();
        let enabled = tokio::task::spawn_blocking(move || hub.settings().enabled)
            .await
            .unwrap_or(false);
        if !enabled {
            return;
        }
    }
}

/// `GET /api/screen/status`.
async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth_state = state.clone();
    let principal = match tokio::task::spawn_blocking(move || {
        crate::http::authenticated_blocking(&auth_state, &headers)
    })
    .await
    {
        Ok(Ok(principal)) => principal,
        Ok(Err(response)) => return *response,
        Err(error) => {
            eprintln!("conn-server: screen status auth task failed: {error}");
            return crate::http::internal_reason("auth_verification_failed");
        }
    };
    if !may_watch(&principal) {
        return crate::http::scope_required(READ_SCOPE);
    }
    let settings = match settings(&state).await {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    Json(json!({
        "available": settings.available,
        "enabled": settings.available && settings.enabled,
        "socketPresent": settings.socket_present,
        "protocolVersion": SCREEN_PROTOCOL_VERSION,
    }))
    .into_response()
}

/// `terminal:operate` includes watching.
fn may_watch(principal: &Principal) -> bool {
    principal.has_scope(READ_SCOPE) || principal.has_scope(CONTROL_SCOPE)
}

async fn settings(state: &AppState) -> Result<Settings, Response> {
    let Some(hub) = state.deps.screen.clone() else {
        return Ok(Settings {
            available: false,
            enabled: false,
            socket: None,
            socket_present: false,
        });
    };
    tokio::task::spawn_blocking(move || hub.settings())
        .await
        .map_err(|error| {
            eprintln!("conn-server: screen settings task failed: {error}");
            crate::http::internal_reason("screen_settings_failed")
        })
}

/// `GET /api/screen/ws`.
async fn ws(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return (StatusCode::BAD_REQUEST, "Bad Request").into_response();
    };
    let principal = match crate::http::authenticate_upgrade(&state, &query, &headers, "media").await
    {
        Ok(Some(principal)) => principal,
        Ok(None) => {
            let reason =
                if query.contains_key("wsTicket") || headers.contains_key(header::AUTHORIZATION) {
                    "invalid_credential"
                } else {
                    "missing_credential"
                };
            return crate::http::auth_invalid(reason);
        }
        Err(response) => return *response,
    };
    if !may_watch(&principal) {
        return crate::http::scope_required(READ_SCOPE);
    }
    let settings = match settings(&state).await {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let (Some(hub), true) = (state.deps.screen.clone(), settings.available) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !settings.enabled {
        return crate::http::error(
            StatusCode::FORBIDDEN,
            "ScreenDisabledError",
            "screen_disabled",
            "screen_disabled",
        );
    }
    let Some(socket) = settings.socket else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let can_control = principal.has_scope(CONTROL_SCOPE);
    // Joined before the upgrade, so a missing helper fails the handshake, not an open socket.
    let handle = match hub.join(can_control, socket).await {
        Ok(handle) => handle,
        Err(JoinError::Full) => {
            return crate::http::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "ScreenBusyError",
                "screen_busy",
                "too_many_viewers",
            );
        }
        Err(JoinError::Dial(error)) => {
            eprintln!("conn-server: Factory Portal unreachable: {error}");
            return crate::http::error(
                StatusCode::BAD_GATEWAY,
                "ScreenHelperUnavailableError",
                "screen_helper_unavailable",
                "helper_not_running",
            );
        }
    };
    let auth = state.auth.clone();
    let session_id = principal.session_id;
    let shutdown = state.deps.shutdown.clone();
    let ws_guard = shutdown.as_ref().map(Shutdown::track);
    let mut shutdown_rx = shutdown.as_ref().map(Shutdown::watch);
    upgrade
        .max_message_size(MAX_CLIENT_MESSAGE_BYTES)
        .max_write_buffer_size(SEND_HIGH_WATER_BYTES + conn_ws::screen::MAX_SCREEN_FRAME_BYTES)
        .write_buffer_size(0)
        .on_upgrade(move |socket| async move {
            let _ws_guard = ws_guard;
            let _connected = auth.connect(&session_id);
            let stop = async {
                tokio::select! {
                    () = crate::http::revoked(&auth, &session_id) => {
                        (CLOSE_REVOKED, CLOSE_REVOKED_REASON)
                    }
                    () = wait_shutdown(&mut shutdown_rx) => {
                        (CLOSE_SERVICE_RESTART, CLOSE_SERVICE_RESTART_REASON)
                    }
                }
            };
            pump(socket, &handle, stop).await;
            // Leaves the hub: the lease goes and, after the last viewer, the helper link.
            drop(handle);
        })
}

/// Relays one client until it leaves, its queue closes or `stop` names a close code.
async fn pump(
    socket: WebSocket,
    handle: &ClientHandle,
    stop: impl Future<Output = (u16, &'static str)>,
) {
    let (mut client_tx, mut client_rx) = socket.split();
    let close = {
        let down = async {
            loop {
                match handle.queue.next().await {
                    Ok(Outbound::Text(text)) => {
                        if client_tx.send(Message::Text(text)).await.is_err() {
                            return None;
                        }
                    }
                    Ok(Outbound::Video { frame, .. }) => {
                        if client_tx.send(Message::Binary(frame)).await.is_err() {
                            return None;
                        }
                    }
                    Err(close) => return Some(close),
                }
            }
        };
        let up = async {
            while let Some(Ok(message)) = client_rx.next().await {
                match message {
                    Message::Text(text) => match serde_json::from_str(text.as_str()) {
                        Ok(message) => handle.hub.on_client(handle.id, message),
                        Err(_) => handle.queue.push_text(error_text(
                            "invalid_message",
                            "not a screen client message",
                        )),
                    },
                    Message::Binary(_) => handle.queue.push_text(error_text(
                        "invalid_message",
                        "clients send JSON text messages",
                    )),
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        };
        tokio::select! {
            close = down => close,
            () = up => None,
            close = stop => Some(close),
        }
    };
    if let Some((code, reason)) = close {
        let _ = tokio::time::timeout(
            RESTART_CLOSE_TIMEOUT,
            client_tx.send(Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            }))),
        )
        .await;
    }
}

#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;
