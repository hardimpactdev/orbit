//! One viewer, one helper link.
//!
//! Started from Conn Server's `ScreenHub` (`conn-server/src/routes/screen.rs`), without its
//! multi-viewer fan-out, control lease and shared-encoder keyframe coordination:
//!
//! - **One viewer at a time.** The Hub approved it, so it controls: its `hello` always has
//!   `control_granted: true`, and `claim_control` changes nothing. A second viewer replaces the
//!   first: the first's socket closes cleanly with [`CLOSE_REPLACED`], so a viewer that reconnects
//!   takes over its own stale session. The helper link stays up across the handoff; the new
//!   viewer gets the cached `hello`, `config` and decoder record, and the helper is asked for a
//!   keyframe. Each new viewer first makes the helper release every held key and button.
//! - **The helper link lives only while a viewer is connected.** The hub dials the helper's socket
//!   for the first viewer and hangs up after the last, so the helper captures only while someone
//!   watches, and the service never holds the helper while Conn Server's copy may need it.
//! - **Backpressure.** The viewer has a bounded queue. When it is full, delta frames are dropped
//!   until the next keyframe and the helper is asked for one; the newest queued decoder record
//!   stays ahead of that keyframe. The helper's reader never waits for the viewer. A viewer that
//!   falls behind on control messages is closed. Keyframe requests may be lost and are coalesced
//!   while one is unanswered.
//! - **Pause.** A viewer parks the stream with `pause` and wakes it with `resume`, which the hub
//!   passes on only to a helper whose `hello` reports `pause`; any other gets the viewer a
//!   `pause_unsupported` error instead. A paused helper keeps the link and its display but sends
//!   no video, so the hub asks it for no keyframe, and the viewer's queue carries
//!   [`Outbound::Paused`] in order, so its carrier stops waiting for reports of frames sent
//!   before. A viewer that takes over a paused helper
//!   resumes it, so it gets a fresh `config`, decoder record and keyframe at once.
//! - **Clipboard.** A clipboard reply goes only to the viewer that asked for it. One asked for by
//!   a replaced viewer goes to no one.
//! - **Switch-off.** When `config.json` turns the screen view off, the hub closes the viewer with
//!   [`CLOSE_SCREEN_DISABLED`] and hangs up on the helper, which releases every held key and
//!   button when its client leaves. The watcher tells the hub; nothing polls.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use axum::{body::Bytes, extract::ws::Utf8Bytes};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::{Notify, mpsc, watch},
};

use screen_transport::{
    CLOSE_HELPER_GONE, CLOSE_REPLACED, CLOSE_REPLACED_REASON, CLOSE_SCREEN_DISABLED,
    CLOSE_SCREEN_DISABLED_REASON, CLOSE_TOO_SLOW, MAX_SCREEN_CLIPBOARD_BYTES,
    SCREEN_LENGTH_PREFIX_BYTES, ScreenClientMessage, ScreenServerMessage, ScreenTag,
    encode_uds_json, parse_uds_length, split_tagged,
};

use crate::watch::Snapshot;
/// How long an unanswered keyframe request holds back the next one, and how often an
/// unanswered one is asked again.
const KEYFRAME_REQUEST_HOLD: Duration = Duration::from_secs(1);
/// The helper socket's receive buffer.
pub(crate) const HELPER_SOCKET_BUFFER: usize = 1024 * 1024;
/// Requests after the first that may go unanswered before the viewer is closed to reconnect.
pub(crate) const KEYFRAME_RETRIES: u8 = 3;
/// Why a viewer is closed after its keyframe requests went unanswered. It reconnects.
pub(crate) const KEYFRAME_RECOVERY_FAILED: &str = "keyframe recovery failed";
/// Clipboard requests that may wait for the helper's reply.
const MAX_PENDING_CLIPBOARD: usize = 8;
/// Video frames the viewer may have waiting before deltas are dropped.
pub(crate) const MAX_QUEUED_VIDEO_FRAMES: usize = 8;
/// Video bytes the viewer may have waiting before deltas are dropped.
const MAX_QUEUED_VIDEO_BYTES: usize = 8 * 1024 * 1024;
/// Control messages the viewer may have waiting before it is closed.
pub(crate) const MAX_QUEUED_CONTROL: usize = 64;
/// Frames that may wait for the helper's socket.
pub(crate) const HELPER_QUEUE: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The helper link and its one viewer.
#[derive(Debug)]
pub struct Hub {
    state: Mutex<HubState>,
    /// Held while a viewer joins, so two viewers never both dial the helper: it serves one
    /// connection at a time and would drop the first for the second.
    dial: tokio::sync::Mutex<()>,
    /// A viewer dial or an unexpected disconnect can reveal a change without a file event.
    pub(crate) helper_changed: Notify,
    /// The files' snapshot: the switch-off signal for a live link.
    snapshot: watch::Receiver<Snapshot>,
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
    viewer: Viewer,
    /// The helper's last `hello`, `config` and decoder record, for a viewer that takes over.
    hello: Option<ScreenServerMessage>,
    config: Option<Utf8Bytes>,
    avc_config: Option<Bytes>,
    /// Which viewer asked for each `get_clipboard` the helper has not answered yet, oldest first.
    /// The helper answers in order; `None` marks a request whose viewer was replaced.
    clipboard_requests: VecDeque<Option<u64>>,
    /// When the unanswered keyframe request went out.
    keyframe_asked: Option<Instant>,
    /// How many times the unanswered request was asked again.
    keyframe_retries: u8,
    /// The viewer paused the helper, which sends no video until `resume`.
    paused: bool,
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
struct Viewer {
    id: u64,
    queue: Arc<ClientQueue>,
}

/// Why a viewer could not join.
#[derive(Debug)]
pub enum JoinError {
    Dial(std::io::Error),
}

impl Hub {
    #[must_use]
    pub fn new(snapshot: watch::Receiver<Snapshot>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HubState::default()),
            dial: tokio::sync::Mutex::new(()),
            helper_changed: Notify::new(),
            snapshot,
        })
    }

    /// Serialize a connect-only readiness check with viewer admission. A second connection
    /// would evict a live viewer, whose own helper connection already answers the question.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) async fn helper_answers(&self, socket: &Path) -> bool {
        let dialing = self.dial.lock().await;
        if self.lock().link.is_some() {
            // An unlinked socket can keep serving the existing stream while new dials fail.
            use std::os::unix::fs::FileTypeExt as _;
            drop(dialing);
            let path = socket.to_owned();
            return tokio::task::spawn_blocking(move || {
                path.metadata().is_ok_and(|m| m.file_type().is_socket())
            })
            .await
            .unwrap_or(false);
        }
        matches!(
            tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(socket)).await,
            Ok(Ok(_))
        )
    }

    /// Makes a new viewer the only one: it replaces the current viewer, or the hub dials the
    /// helper at `socket` when no one watches.
    ///
    /// # Errors
    /// The helper did not accept, or stopped reading.
    pub async fn join(self: &Arc<Self>, socket: &Path) -> Result<ViewerHandle, JoinError> {
        let _dialing = self.dial.lock().await;
        let dialed = if self.lock().link.is_some() {
            None
        } else {
            self.helper_changed.notify_one();
            let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(socket))
                .await
                .map_err(|_| {
                    JoinError::Dial(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the helper did not accept",
                    ))
                })?
                .map_err(JoinError::Dial)?;
            Some(stream)
        };
        let queue = Arc::new(ClientQueue::default());
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        let viewer = Viewer {
            id,
            queue: queue.clone(),
        };
        match (state.link.as_mut(), dialed) {
            (Some(link), _) => {
                // The current viewer goes; this one takes its place on the same link.
                let old = std::mem::replace(&mut link.viewer, viewer);
                old.queue.close(CLOSE_REPLACED, CLOSE_REPLACED_REASON);
                link.take_over();
            }
            (None, Some(stream)) => {
                let (to_helper, from_hub) = mpsc::channel(HELPER_QUEUE);
                let generation = id;
                let task = tokio::spawn(upstream(self.clone(), generation, stream, from_hub));
                let mut link = Link {
                    generation,
                    to_helper,
                    viewer,
                    hello: None,
                    config: None,
                    avc_config: None,
                    clipboard_requests: VecDeque::new(),
                    keyframe_asked: None,
                    keyframe_retries: 0,
                    paused: false,
                    broken: false,
                    task: Some(task),
                };
                link.take_over();
                state.link = Some(link);
            }
            // The link seen above ended since; only a join, under `dial`, makes one.
            (None, None) => {
                return Err(JoinError::Dial(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "the helper went away",
                )));
            }
        }
        let broken = state.link.as_ref().is_some_and(|l| l.broken);
        state.drop_broken_link();
        if broken {
            return Err(JoinError::Dial(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the helper is not reading",
            )));
        }
        drop(state);
        Ok(ViewerHandle {
            hub: self.clone(),
            id,
            queue,
        })
    }

    fn leave(&self, id: u64) {
        let mut state = self.lock();
        if state.link.as_ref().is_some_and(|l| l.viewer.id == id) {
            // The viewer left: hang up, so the helper stops capturing and releases its input.
            state.link = None;
        }
    }

    /// Acts on one message from viewer `id`.
    fn on_client(&self, id: u64, message: ScreenClientMessage) {
        let mut state = self.lock();
        let Some(link) = state.link.as_mut().filter(|l| l.viewer.id == id) else {
            return;
        };
        let queue = link.viewer.queue.clone();
        match message {
            ScreenClientMessage::Ping { ts } => {
                queue.push_text(server_text(&ScreenServerMessage::Pong { ts }));
            }
            // The only viewer always controls.
            ScreenClientMessage::ClaimControl => {}
            ScreenClientMessage::SetClipboard { text }
                if text.len() > MAX_SCREEN_CLIPBOARD_BYTES =>
            {
                queue.push_text(error_text(
                    "clipboard_too_large",
                    "clipboard text is above 1 MiB",
                ));
            }
            ScreenClientMessage::RequestKeyframe => link.request_keyframe(),
            ScreenClientMessage::Pause | ScreenClientMessage::Resume if !link.pauses() => {
                queue.push_text(error_text(
                    "pause_unsupported",
                    "the helper cannot pause the stream",
                ));
            }
            ScreenClientMessage::Pause => link.pause(),
            ScreenClientMessage::Resume => link.resume(),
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
                crate::log!("remote-control: the helper sent an unreadable message: {error}");
                return;
            }
        };
        let mut state = self.lock();
        let Some(link) = state.link.as_mut().filter(|l| l.generation == generation) else {
            return;
        };
        let queue = &link.viewer.queue;
        match &message {
            ScreenServerMessage::Hello { .. } => {
                link.hello = Some(message);
                if let Some(hello) = link.hello_text() {
                    link.viewer.queue.push_text(hello);
                }
            }
            ScreenServerMessage::Config { .. } => {
                let text = server_text(&message);
                link.config = Some(text.clone());
                // A new epoch may change dimensions or codec; drop the older decoder record so a
                // viewer that takes over never sees it paired with the new config.
                link.avc_config = None;
                queue.push_text(text);
            }
            // Clipboard text goes to the viewer that asked for it, and to no one else.
            ScreenServerMessage::Clipboard { .. } => {
                let asker = link.clipboard_requests.pop_front().flatten();
                if asker == Some(link.viewer.id) {
                    queue.push_text(server_text(&message));
                }
            }
            ScreenServerMessage::ClipboardAck | ScreenServerMessage::Error { .. } => {
                queue.push_text(server_text(&message));
            }
            // The service answers pings itself.
            ScreenServerMessage::Pong { .. } => {}
        }
    }

    /// Queues one video frame (`[tag][payload]`) for the viewer.
    fn on_helper_video(&self, generation: u64, tag: ScreenTag, frame: Bytes) {
        let mut state = self.lock();
        let Some(link) = state.link.as_mut().filter(|l| l.generation == generation) else {
            return;
        };
        match tag {
            ScreenTag::AvcConfig => link.avc_config = Some(frame.clone()),
            // The keyframe that answers every request so far.
            ScreenTag::KeyFrame => {
                link.keyframe_asked = None;
                link.keyframe_retries = 0;
            }
            ScreenTag::DeltaFrame | ScreenTag::Json => {}
        }
        if link.viewer.queue.push_video(tag, frame) == Pushed::NeedKeyframe {
            link.request_keyframe();
        }
    }

    /// Ends link `generation` and closes its viewer with `code`. With `detach`, the link's task
    /// is left to hang up by itself. False when that link is already gone.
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
        link.viewer.queue.close(code, reason);
        true
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        lock(&self.state)
    }

    /// Whether a helper link is up.
    #[cfg(test)]
    pub(crate) fn linked(&self) -> bool {
        self.lock().link.is_some()
    }

    /// Whether the link was marked broken.
    #[cfg(test)]
    pub(crate) fn broken(&self) -> bool {
        self.lock().link.as_ref().is_some_and(|l| l.broken)
    }
}

impl HubState {
    /// A link whose helper queue overflowed may have lost a key release: hang up, so the helper
    /// releases everything itself.
    fn drop_broken_link(&mut self) {
        if self.link.as_ref().is_some_and(|l| l.broken)
            && let Some(link) = self.link.take()
        {
            link.viewer
                .queue
                .close(CLOSE_HELPER_GONE, "the helper stalled");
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
    /// The current viewer just arrived: release whatever an earlier one held, forget earlier
    /// clipboard requests, and send what the helper said so far, then a fresh keyframe. A paused
    /// helper is resumed instead: its own fresh `config`, decoder record and keyframe follow,
    /// and may already be for a new epoch.
    fn take_over(&mut self) {
        self.clipboard_requests.iter_mut().for_each(|r| *r = None);
        self.send(&ScreenClientMessage::ReleaseAll, Delivery::Critical);
        let queue = self.viewer.queue.clone();
        if let Some(hello) = self.hello_text() {
            queue.push_text(hello);
        }
        if self.paused {
            self.resume();
            return;
        }
        if let Some(config) = &self.config {
            queue.push_text(config.clone());
        }
        if let Some(avc) = self.avc_config.clone() {
            queue.push_video(ScreenTag::AvcConfig, avc);
            // Not coalesced: an earlier request's keyframe may already be past.
            self.keyframe_asked = None;
            self.request_keyframe();
        }
    }

    /// Asks the helper for a keyframe unless an earlier request is still unanswered. Requests may
    /// be lost, so a viewer cannot fill the queue with them.
    fn request_keyframe(&mut self) {
        // A paused helper sends no video and ignores the request; `resume` sends a keyframe.
        if self.paused {
            return;
        }
        match self.keyframe_asked {
            Some(at) if at.elapsed() < KEYFRAME_REQUEST_HOLD => return,
            // Spent: neither a viewer's request nor a full queue renews the wait; the pump
            // closes the viewer.
            Some(_) if self.keyframe_retries >= KEYFRAME_RETRIES => return,
            Some(_) => self.keyframe_retries += 1,
            None => self.keyframe_retries = 0,
        }
        self.keyframe_asked = Some(Instant::now());
        self.send(&ScreenClientMessage::RequestKeyframe, Delivery::Lossy);
    }

    /// Asks again for a keyframe still unanswered after [`KEYFRAME_REQUEST_HOLD`], up to
    /// [`KEYFRAME_RETRIES`] times. False once those are spent too: the stream cannot recover
    /// on this link. Nothing happens while no request is outstanding, so an idle desktop stays
    /// quiet.
    fn retry_keyframe(&mut self) -> bool {
        match self.keyframe_asked {
            Some(at) if at.elapsed() >= KEYFRAME_REQUEST_HOLD => {
                if self.keyframe_retries >= KEYFRAME_RETRIES {
                    return false;
                }
                self.request_keyframe();
                true
            }
            _ => true,
        }
    }

    /// Whether the helper's `hello` reports `pause`.
    fn pauses(&self) -> bool {
        matches!(
            self.hello,
            Some(ScreenServerMessage::Hello { pause: true, .. })
        )
    }

    /// Parks the stream. A keyframe asked for before goes unanswered, and must not close the
    /// viewer for it.
    fn pause(&mut self) {
        self.paused = true;
        self.keyframe_asked = None;
        self.keyframe_retries = 0;
        self.send(&ScreenClientMessage::Pause, Delivery::Critical);
        self.viewer.queue.push_paused();
    }

    fn resume(&mut self) {
        self.paused = false;
        self.send(&ScreenClientMessage::Resume, Delivery::Critical);
    }

    fn send(&mut self, message: &ScreenClientMessage, delivery: Delivery) {
        let Ok(frame) = encode_uds_json(message) else {
            return;
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.to_helper.try_send(frame)
            && delivery == Delivery::Critical
        {
            crate::log!("remote-control: the helper is not reading; hanging up");
            self.broken = true;
        }
    }

    /// The helper's `hello`, granting control: the one viewer controls.
    fn hello_text(&self) -> Option<Utf8Bytes> {
        let mut hello = self.hello.clone()?;
        if let ScreenServerMessage::Hello {
            control_granted, ..
        } = &mut hello
        {
            *control_granted = true;
        }
        Some(server_text(&hello))
    }
}

pub(crate) fn server_text(message: &ScreenServerMessage) -> Utf8Bytes {
    // These plain enums always serialize.
    serde_json::to_string(message).unwrap_or_default().into()
}

pub(crate) fn error_text(code: &str, message: &str) -> Utf8Bytes {
    server_text(&ScreenServerMessage::Error {
        code: code.into(),
        message: message.into(),
    })
}

/// The viewer's place in the hub; dropping it hangs up the helper unless another viewer took
/// over.
#[derive(Debug)]
pub struct ViewerHandle {
    hub: Arc<Hub>,
    id: u64,
    queue: Arc<ClientQueue>,
}

impl ViewerHandle {
    /// Assigned in join order, even when upgrade callbacks run out of order.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The next item for the viewer, or the close code once its queue is closed.
    pub async fn next(&self) -> Result<Outbound, (u16, &'static str)> {
        self.queue.next().await
    }

    /// Interrupts a blocked write or a paced burst as soon as the viewer loses its slot.
    pub(crate) async fn closed(&self) -> (u16, &'static str) {
        self.queue.closed.notified().await;
        lock(&self.queue.state)
            .closed
            .expect("only a closed queue signals closure")
    }

    /// Retries an unanswered keyframe request. False once every retry went unanswered: the
    /// viewer should close and reconnect.
    pub(crate) fn retry_keyframe(&self) -> bool {
        let mut state = self.hub.lock();
        state
            .link
            .as_mut()
            .filter(|l| l.viewer.id == self.id)
            .is_none_or(Link::retry_keyframe)
    }

    /// The last requested keyframe may have gone down the failed carrier.
    pub(crate) fn fallback_keyframe(&self) {
        let mut state = self.hub.lock();
        if let Some(link) = state.link.as_mut().filter(|l| l.viewer.id == self.id) {
            link.keyframe_asked = None;
            link.request_keyframe();
        }
    }

    /// Passes one message from the viewer on.
    pub fn on_client(&self, message: ScreenClientMessage) {
        self.hub.on_client(self.id, message);
    }

    /// Answers the viewer directly, such as for a message it sent that is not valid.
    pub fn reply(&self, text: Utf8Bytes) {
        self.queue.push_text(text);
    }

    #[cfg(test)]
    pub(crate) fn queue(&self) -> &ClientQueue {
        &self.queue
    }
}

impl Drop for ViewerHandle {
    fn drop(&mut self) {
        self.hub.leave(self.id);
    }
}

/// What the viewer will be sent, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Outbound {
    Text(Utf8Bytes),
    Video {
        tag: ScreenTag,
        frame: Bytes,
    },
    /// The viewer paused the helper: frames before this may never be reported, since no later
    /// frame shows the viewer a lost last one. The viewer is sent nothing for it.
    Paused,
}

/// The result of queuing a video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pushed {
    Queued,
    /// Dropped while waiting for a keyframe.
    Dropped,
    /// Dropped, and the viewer now waits for a keyframe: ask the helper for one.
    NeedKeyframe,
}

/// A bounded, ordered queue of what the viewer is sent. The hub pushes without waiting; the
/// viewer's writer takes from it.
#[derive(Debug, Default)]
pub(crate) struct ClientQueue {
    pub(crate) state: Mutex<QueueState>,
    ready: Notify,
    closed: Notify,
}

#[derive(Debug, Default)]
pub(crate) struct QueueState {
    items: VecDeque<Outbound>,
    pub(crate) video_frames: usize,
    pub(crate) video_bytes: usize,
    control: usize,
    /// Deltas are useless until the next keyframe.
    pub(crate) awaiting_keyframe: bool,
    closed: Option<(u16, &'static str)>,
}

impl QueueState {
    fn full_of_video(&self, next: usize) -> bool {
        self.video_frames >= MAX_QUEUED_VIDEO_FRAMES
            || self.video_bytes.saturating_add(next) > MAX_QUEUED_VIDEO_BYTES
    }

    /// Drops queued video: a newer keyframe or decoder record replaces it. With `keep_config`,
    /// the newest queued decoder record stays, so the keyframe that follows can be decoded.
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
                Outbound::Text(_) | Outbound::Paused => true,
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
    pub(crate) fn push_text(&self, text: Utf8Bytes) {
        self.push_control(Outbound::Text(text));
    }

    /// Marks the pause in order with the frames around it.
    pub(crate) fn push_paused(&self) {
        self.push_control(Outbound::Paused);
    }

    /// A control item; a viewer that leaves too many unread is closed.
    fn push_control(&self, item: Outbound) {
        let mut state = lock(&self.state);
        if state.closed.is_some() {
            return;
        }
        if state.control >= MAX_QUEUED_CONTROL {
            state.closed = Some((CLOSE_TOO_SLOW, "client too slow"));
            self.closed.notify_one();
        } else {
            state.control += 1;
            state.items.push_back(item);
        }
        drop(state);
        self.ready.notify_one();
    }

    pub(crate) fn push_video(&self, tag: ScreenTag, frame: Bytes) -> Pushed {
        let mut state = lock(&self.state);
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
                // A new decoder configuration: older frames are stale, a keyframe follows.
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

    pub(crate) fn close(&self, code: u16, reason: &'static str) {
        lock(&self.state).closed.get_or_insert((code, reason));
        self.closed.notify_one();
        self.ready.notify_one();
    }

    /// The next item, or the close code once the queue is closed.
    pub(crate) async fn next(&self) -> Result<Outbound, (u16, &'static str)> {
        loop {
            {
                let mut state = lock(&self.state);
                if let Some(closed) = state.closed {
                    return Err(closed);
                }
                if let Some(item) = state.items.pop_front() {
                    match &item {
                        Outbound::Text(_) | Outbound::Paused => {
                            state.control = state.control.saturating_sub(1);
                        }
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

/// Reads frames from the helper and writes the hub's frames to it, until either side ends or the
/// screen view is turned off.
async fn upstream(
    hub: Arc<Hub>,
    generation: u64,
    stream: UnixStream,
    mut from_hub: mpsc::Receiver<Vec<u8>>,
) {
    // Keyframes are megabytes: the 8 KiB default makes the helper's writes block in slices.
    if let Err(error) = socket2::SockRef::from(&stream).set_recv_buffer_size(HELPER_SOCKET_BUFFER) {
        crate::log!("remote-control: cannot raise the helper socket buffer: {error}");
    }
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
                    crate::log!("remote-control: the helper sent a bad frame: {error}");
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
                    crate::log!("remote-control: the helper sent a bad frame: {error}");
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
    let mut snapshot = hub.snapshot.clone();
    let switched_off = tokio::select! {
        () = read => false,
        () = write => false,
        () = until_switched_off(&mut snapshot) => true,
    };
    if !switched_off {
        hub.close_link(
            generation,
            CLOSE_HELPER_GONE,
            "the helper disconnected",
            false,
        );
        hub.helper_changed.notify_one();
        return;
    }
    // The viewer goes first, so no input follows; then the socket closes. No `release_all` is
    // written: the select may have cut a frame off mid-write, and the helper releases every held
    // key and button whenever its client disconnects.
    hub.close_link(
        generation,
        CLOSE_SCREEN_DISABLED,
        CLOSE_SCREEN_DISABLED_REASON,
        true,
    );
    drop(writer);
    drop(reader);
}

/// Returns once `config.json` no longer turns the screen view on: off, unreadable or invalid.
async fn until_switched_off(snapshot: &mut watch::Receiver<Snapshot>) {
    // A closed channel means the watcher stopped: keep the current state.
    let _ = snapshot.wait_for(|s| !s.enabled()).await;
    if !snapshot.borrow().enabled() {
        return;
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;
