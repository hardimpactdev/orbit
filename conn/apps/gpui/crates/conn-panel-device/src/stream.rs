//! One device's live screen from its Mac: video (H.264 through VideoToolbox, else MJPEG), the input WebSocket, the
//! foreground app and event log streams, and screenshots, on `conn_ui::RT`.
//!
//! Every connection opens with a token of its own, which the Hub signs right before ([`DeviceSource::access`]): a
//! stream that reconnects never reuses one. What only watches asks for `read`; the input socket asks for `operate`.
//!
//! Video frames are read and decoded off the GPUI main thread, converted to premultiplied 32-bit BGRA for
//! `gpui_kit::RenderImage`, and handed to `DevicePanel` through a single slot, so stale frames are dropped and nothing
//! repaints without a new one. What the stream is doing, also that it has a picture, goes over the events alone: the panel
//! can read a picture before or after them ([`ToPanel`]).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use conn_client::device_hub::{
    AvccChunk, DeviceEventLogEntry, DeviceForegroundInfo, DeviceHubAccess, DeviceHubError,
    DeviceInputCommand, DeviceInputEvent, DeviceOrientation, DevicePlatform, HttpClient,
    annex_b_to_avcc, capture_device_screenshot, list_devices, normalize_avcc_to_4byte_lengths,
    open_device, parse_avcc_record, parse_semu_packet, prime_ios_helper, run_device_input_ws,
    stream_avcc_chunks, stream_device_event_log, stream_device_foreground, stream_mjpeg_frames,
};
use conn_orbit::fleet::{DeviceAccess, DeviceGrantError, OrbitFleetClient};
use gpui_kit::{Bounds, Pixels, Point};

use super::fleet::REFUSED_STREAM;
use super::macs::running_as;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use conn_video::fit::{self, FrameRect};
pub(super) use conn_video::{DecodedFrame, DecodedFrameSlot};
use conn_video::{VideoToolboxDecoder, rotate_bgra};

/// The first and the longest wait between two attempts. Short in tests, so a retry leaves most of their
/// [`PICTURE_TIMEOUT`] to a slow machine.
const RETRY_DELAY: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 1_000 });
const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);

/// How long the panel waits for a decoded picture, over every attempt made for it. A screen that stands still sends none
/// later, so the wait ends with the first one and begins again once that connection is lost.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });
const NO_VIDEO: &str = "No video received from the device. Reconnect to try again.";

/// Capacity of the outgoing device input command channel.
const INPUT_COMMAND_CAPACITY: usize = 128;

/// Access units waiting for the decoder.
const H264_DECODE_QUEUE_CAPACITY: usize = 8;

/// Why a connection to a Mac cannot go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// Another attempt may work.
    Retry(String),
    /// The Mac is away. The panel connects again once the Hub shows it online.
    Offline(String),
    /// The device does not run under this ID any more. The panel looks for it in the Mac's list.
    Moved(String),
    /// The same request will be refused again.
    Stop(String),
}

impl Failure {
    pub(super) fn into_text(self) -> String {
        match self {
            Self::Retry(text) | Self::Offline(text) | Self::Moved(text) | Self::Stop(text) => text,
        }
    }
}

impl From<DeviceHubError> for Failure {
    fn from(error: DeviceHubError) -> Self {
        let retry = error.is_retryable();
        let text = error.to_string();
        let mut chars = text.chars();
        let text = chars.next().map_or_else(String::new, |first| {
            format!("{}{}.", first.to_uppercase(), chars.as_str())
        });
        if retry {
            Self::Retry(text)
        } else {
            Self::Stop(text)
        }
    }
}

/// A Mac's relay, reached with the Hub's permission.
#[derive(Clone)]
pub(super) struct DeviceSource {
    pub(super) node: String,
    pub(super) hub: OrbitFleetClient,
    pub(super) http: HttpClient,
    /// The Hub refuses this device now ([`DeviceFleet::refused`](super::macs::DeviceFleet::refused)).
    pub(super) refused: Arc<AtomicBool>,
    /// A connection made with this source was lost, so the next one is a retry.
    pub(super) lost: Arc<AtomicBool>,
    /// A local relay instead of the one the Hub names.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) relay: Option<url::Url>,
}

impl DeviceSource {
    /// Whether the Hub refuses this device now. What the user asked for is tried once then, and never again by itself.
    pub(super) fn is_refused(&self) -> bool {
        self.refused.load(Ordering::Acquire)
    }

    /// The permission for one connection, asked for now. After a refusal there is none for a retry.
    pub(super) async fn access(&self, access: DeviceAccess) -> Result<DeviceHubAccess, Failure> {
        if self.is_refused() && self.lost.load(Ordering::Acquire) {
            return Err(Failure::Stop(REFUSED_STREAM.to_owned()));
        }
        let node = &self.node;
        let grant =
            self.hub
                .node_device_token(node, access)
                .await
                .map_err(|error| match error {
                    DeviceGrantError::AccessRemoved => {
                        Failure::Stop(format!("This device has no access to {node}."))
                    }
                    DeviceGrantError::Unavailable => {
                        Failure::Stop(format!("Simulators are off on {node}."))
                    }
                    DeviceGrantError::Offline => Failure::Offline(offline_text(node)),
                    DeviceGrantError::Retry => {
                        Failure::Retry("Could not reach the Hub.".to_owned())
                    }
                    DeviceGrantError::InvalidGrant => {
                        Failure::Stop("The Hub's answer could not be used.".to_owned())
                    }
                })?;
        #[cfg(any(test, feature = "test-support"))]
        let grant = conn_orbit::fleet::DeviceGrant {
            url: self.relay.clone().unwrap_or(grant.url),
            token: grant.token,
        };
        DeviceHubAccess::new(grant.url, grant.token)
            .map_err(|_| Failure::Stop("The Hub's answer could not be used.".to_owned()))
    }
}

impl DeviceSource {
    /// Refuses an emulator whose ID stands for another virtual device by now, or for none. Asked before anything goes to
    /// the device by its ID. A simulator's UDID is its own.
    pub(super) async fn verify(&self, key: &DeviceKey) -> Result<(), Failure> {
        if key.platform == DevicePlatform::Ios {
            return Ok(());
        }
        let devices = list_devices(self.access(DeviceAccess::Read).await?).await?;
        running_as(&devices, key.platform, &key.device_id, &key.name)
            .filter(|device| device.id == key.device_id)
            .map(drop)
            .ok_or_else(|| Failure::Moved(format!("{} is not running there any more.", key.name)))
    }
}

pub(super) fn offline_text(node: &str) -> String {
    format!("{node} is offline. It reconnects when the Mac returns.")
}

/// The growing wait between attempts.
struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self {
        Self(RETRY_DELAY)
    }
}

impl Backoff {
    /// Waits before `source` is used for another attempt.
    async fn wait(&mut self, source: &DeviceSource) {
        source.lost.store(true, Ordering::Release);
        tokio::time::sleep(self.0).await;
        self.0 = (self.0 * 2).min(MAX_RETRY_DELAY);
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Connection/playback state of the live device screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StreamStatus {
    Connecting(Option<String>),
    Streaming,
    /// Ended because the Mac is away.
    Offline(String),
    /// Ended because the device has another ID now, or stopped.
    Moved(String),
    Error(String),
}

impl StreamStatus {
    /// Whether the stream ended with it. A picture decoded before that changes nothing any more.
    pub(super) const fn is_final(&self) -> bool {
        matches!(self, Self::Offline(_) | Self::Moved(_) | Self::Error(_))
    }
}

/// Screen geometry reported by the engine or inferred from decoded frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScreenInfo {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) orientation: DeviceOrientation,
}

/// The device a stream shows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct DeviceKey {
    pub(super) node: String,
    pub(super) device_id: String,
    /// What an emulator is known by. Its ID can pass to another one.
    pub(super) name: String,
    pub(super) platform: DevicePlatform,
}

/// Non-frame events sent from the stream's tasks to `DevicePanel`.
#[derive(Clone, Debug)]
pub(super) enum StreamUiEvent {
    Status(StreamStatus),
    InputConnected {
        connected: bool,
        detail: Option<String>,
    },
    ScreenConfig(ScreenInfo),
    ForegroundApp(Option<DeviceForegroundInfo>),
}

/// Latest raw JPEG frame slot feeding the MJPEG decoder.
struct RawFrameSlot {
    latest: Mutex<Option<Vec<u8>>>,
    notify: Notify,
}

impl RawFrameSlot {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    fn push(&self, frame: Vec<u8>) {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(frame);
        }
        self.notify.notify_one();
    }

    fn take(&self) -> Option<Vec<u8>> {
        self.latest.lock().ok().and_then(|mut guard| guard.take())
    }
}

/// Messages sent from the Android `serve-emu` WebSocket to its H.264 decoder.
enum AndroidVideoMsg {
    SessionReset,
    Packet(Vec<u8>),
}

/// Owns the running task of one device's stream, input and foreground app; stops everything on [`Self::stop`] or
/// [`Drop`].
pub(super) struct StreamSessionHandle {
    pub(super) key: DeviceKey,
    cancel: Arc<AtomicBool>,
    input_tx: mpsc::Sender<DeviceInputCommand>,
    task: AbortHandle,
}

impl std::fmt::Debug for StreamSessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamSessionHandle")
            .field("key", &self.key)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl StreamSessionHandle {
    /// Closes every connection. The decoders end with the channels that fed them.
    pub(super) fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.task.abort();
    }

    /// Whether [`Self::stop`] ran.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Queues an input command to the active input WebSocket without blocking the UI thread.
    pub(super) fn send_input(&self, command: DeviceInputCommand) {
        let _ = self.input_tx.try_send(command);
    }
}

impl Drop for StreamSessionHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Receivers consumed by `DevicePanel` on the GPUI executor.
pub(super) struct StreamSessionReceivers {
    pub(super) decoded_slot: Arc<DecodedFrameSlot>,
    pub(super) frame_wake_rx: mpsc::Receiver<()>,
    pub(super) events_rx: mpsc::Receiver<StreamUiEvent>,
}

/// Handle for the on-demand iOS event log.
pub(super) struct EventLogHandle {
    pub(super) key: DeviceKey,
    task: AbortHandle,
}

impl Drop for EventLogHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Batch emitted by the device event log reader.
#[derive(Clone, Debug)]
pub(super) struct EventLogBatch {
    pub(super) entries: Vec<DeviceEventLogEntry>,
    pub(super) reset: bool,
}

/// What a stream tells `DevicePanel`. Pictures and events come over channels of their own, which the panel reads in any
/// order, so a picture says nothing about the status: `Streaming` is an event too, in line with the others.
#[derive(Clone)]
struct ToPanel {
    decoded_slot: Arc<DecodedFrameSlot>,
    /// Capacity 1: several decoded frames coalesce into a single GPUI wakeup.
    frame_wake_tx: mpsc::Sender<()>,
    events_tx: mpsc::Sender<StreamUiEvent>,
    /// `Streaming` was sent, and no `Connecting` since.
    streaming: Arc<AtomicBool>,
}

impl ToPanel {
    async fn status(&self, status: StreamStatus) {
        let connects = matches!(status, StreamStatus::Connecting(_));
        let _ = self.events_tx.send(StreamUiEvent::Status(status)).await;
        self.sent(connects);
    }

    /// [`Self::status`] on a decoder's thread.
    fn status_blocking(&self, status: StreamStatus) {
        let connects = matches!(status, StreamStatus::Connecting(_));
        let _ = self.events_tx.blocking_send(StreamUiEvent::Status(status));
        self.sent(connects);
    }

    /// After the send, never before: a picture in between would put its `Streaming` ahead of this `Connecting`, and the
    /// pictures that follow would not say it again.
    fn sent(&self, connects: bool) {
        if connects {
            self.streaming.store(false, Ordering::SeqCst);
        }
    }

    async fn picture(&self, frame: DecodedFrame) {
        if self.store(frame) {
            self.status(StreamStatus::Streaming).await;
        }
    }

    /// [`Self::picture`] on a decoder's thread.
    fn picture_blocking(&self, frame: DecodedFrame) {
        if self.store(frame) {
            self.status_blocking(StreamStatus::Streaming);
        }
    }

    /// Answers whether the panel still has to be told that the stream has a picture.
    fn store(&self, frame: DecodedFrame) -> bool {
        self.decoded_slot.store(frame);
        let _ = self.frame_wake_tx.try_send(());
        !self.streaming.swap(true, Ordering::SeqCst)
    }
}

/// What the parts of one stream share.
struct Session {
    source: DeviceSource,
    key: DeviceKey,
    cancel: Arc<AtomicBool>,
    /// [`PICTURE_TIMEOUT`], except in tests of what else ends a stream.
    picture_timeout: Duration,
    rotation_deg: Arc<AtomicI16>,
    /// Whether the video connection of now had a picture decoded.
    got_picture: Arc<AtomicBool>,
    panel: ToPanel,
    input_tx: mpsc::Sender<DeviceInputCommand>,
}

impl Session {
    async fn input(&self, connected: bool, detail: Option<String>) {
        let event = StreamUiEvent::InputConnected { connected, detail };
        let _ = self.panel.events_tx.send(event).await;
    }

    /// Shows `failure` as the video's status. Waits and answers whether to try again.
    async fn recover(&self, failure: Failure, backoff: &mut Backoff) -> bool {
        match self.wait_out(failure, backoff).await {
            None => true,
            Some(ended) => {
                self.panel.status(ended).await;
                false
            }
        }
    }

    /// Waits before another attempt, or answers the status `failure` ends the stream with.
    async fn wait_out(&self, failure: Failure, backoff: &mut Backoff) -> Option<StreamStatus> {
        match failure {
            Failure::Retry(text) => {
                self.panel
                    .status(StreamStatus::Connecting(Some(text)))
                    .await;
                backoff.wait(&self.source).await;
                None
            }
            Failure::Offline(text) => Some(StreamStatus::Offline(text)),
            Failure::Moved(text) => Some(StreamStatus::Moved(text)),
            Failure::Stop(text) => Some(StreamStatus::Error(text)),
        }
    }

    fn picture_deadline(&self) -> Instant {
        Instant::now() + self.picture_timeout
    }

    /// Resolves at `deadline`, whatever the attempt of now is doing, unless it had a picture decoded by then. Poll the
    /// attempt first (`biased`): on a busy Mac both can be ready at once, and an attempt that ended knows the reason.
    async fn no_picture_by(&self, deadline: Instant) {
        tokio::time::sleep_until(deadline).await;
        if self.got_picture.load(Ordering::Relaxed) {
            std::future::pending().await
        }
    }

    /// An attempt at the video is over. One that had a picture starts the wait for the next one anew; one that had none
    /// leaves `deadline` as it is, however often and quickly it fails.
    /// Answers whether it had one.
    fn end_attempt(&self, deadline: &mut Instant, backoff: &mut Backoff) -> bool {
        let had_picture = self.got_picture.swap(false, Ordering::Relaxed);
        if had_picture {
            *deadline = self.picture_deadline();
            backoff.reset();
        }
        had_picture
    }

    /// The video ended without the picture it was asked for, so another format is another attempt. Answers whether it is
    /// made: after a refusal the stream ends here, and Reconnect starts over.
    async fn tries_another_format(&self) -> bool {
        self.source.lost.store(true, Ordering::Release);
        if self.source.is_refused() {
            self.panel
                .status(StreamStatus::Error(NO_VIDEO.to_owned()))
                .await;
            return false;
        }
        true
    }
}

/// Starts the live stream, input socket and foreground app of the running device `key`. It is connecting until its first
/// status says otherwise.
pub(super) fn start_stream_session(
    source: DeviceSource,
    key: DeviceKey,
) -> (StreamSessionHandle, StreamSessionReceivers) {
    start_stream_session_within(source, key, PICTURE_TIMEOUT)
}

/// [`start_stream_session`] with its own wait for a picture.
pub(super) fn start_stream_session_within(
    source: DeviceSource,
    key: DeviceKey,
    picture_timeout: Duration,
) -> (StreamSessionHandle, StreamSessionReceivers) {
    let cancel = Arc::new(AtomicBool::new(false));
    let decoded_slot = Arc::new(DecodedFrameSlot::default());
    let (frame_wake_tx, frame_wake_rx) = mpsc::channel(1);
    let (events_tx, events_rx) = mpsc::channel(64);
    let (input_tx, input_rx) = mpsc::channel(INPUT_COMMAND_CAPACITY);
    let session = Session {
        source,
        key: key.clone(),
        cancel: Arc::clone(&cancel),
        picture_timeout,
        rotation_deg: Arc::default(),
        got_picture: Arc::default(),
        panel: ToPanel {
            decoded_slot: Arc::clone(&decoded_slot),
            frame_wake_tx,
            events_tx,
            streaming: Arc::default(),
        },
        input_tx: input_tx.clone(),
    };
    let handle = StreamSessionHandle {
        key,
        cancel,
        input_tx,
        task: conn_ui::RT
            .spawn(run_session(session, input_rx))
            .abort_handle(),
    };
    let receivers = StreamSessionReceivers {
        decoded_slot,
        frame_wake_rx,
        events_rx,
    };
    (handle, receivers)
}

async fn run_session(session: Session, commands: mpsc::Receiver<DeviceInputCommand>) {
    let decodes_h264 = VideoToolboxDecoder::is_supported();
    match session.key.platform {
        DevicePlatform::Ios => {
            if attach(&session).await {
                let _ = tokio::join!(
                    run_input_ws_loop(&session, commands, None),
                    run_foreground_loop(&session),
                    run_ios_video(&session, decodes_h264),
                );
            }
        }
        // The emulator's video comes over its input socket.
        DevicePlatform::Android if decodes_h264 => {
            let (video_tx, video_rx) = mpsc::channel(H264_DECODE_QUEUE_CAPACITY);
            let (ended, ()) = tokio::join!(
                run_input_ws_loop(&session, commands, Some(video_tx)),
                run_android_h264_decoder_loop(&session, video_rx),
            );
            // The decoder is done by now, so nothing it still had queued comes after the reason.
            if let Some(ended) = ended {
                session.panel.status(ended).await;
            }
        }
        DevicePlatform::Android => {
            let text = "Android emulator video requires macOS VideoToolbox H.264 decoding.";
            session
                .panel
                .status(StreamStatus::Error(text.to_owned()))
                .await;
        }
    }
}

/// How many attempts in a row may fail to attach before the panel says so and leaves the next one to the user. One that is
/// under way may take the minutes the Mac gives it.
const MAX_ATTACH_FAILURES: u32 = 4;

/// Has the Mac's engine attach to the simulator, which its streams need. Answers whether it did.
async fn attach(session: &Session) -> bool {
    let mut backoff = Backoff::default();
    let mut failures = 0;
    loop {
        let failure = match session.source.access(DeviceAccess::Read).await {
            Ok(access) => match open_device(access, &session.key.device_id, false).await {
                Ok(()) => return true,
                Err(error) => error.into(),
            },
            Err(failure) => failure,
        };
        failures += 1;
        let failure = match failure {
            Failure::Retry(text) if failures == MAX_ATTACH_FAILURES => Failure::Stop(text),
            failure => failure,
        };
        if !session.recover(failure, &mut backoff).await {
            return false;
        }
    }
}

async fn run_ios_video(session: &Session, decodes_h264: bool) {
    if !decodes_h264 || run_avcc_loop(session).await {
        run_mjpeg(session).await;
    }
}

/// Starts the on-demand event log of an iOS simulator.
pub(super) fn start_event_log_stream(
    source: DeviceSource,
    key: DeviceKey,
) -> (EventLogHandle, mpsc::Receiver<EventLogBatch>) {
    let (tx, rx) = mpsc::channel(32);
    let device_id = key.device_id.clone();
    let task = conn_ui::RT.spawn(async move {
        let mut backoff = Backoff::default();
        loop {
            let ended = match source.access(DeviceAccess::Read).await {
                Ok(access) => {
                    stream_device_event_log(&source.http, access, &device_id, |entries, reset| {
                        backoff.reset();
                        tx.try_send(EventLogBatch { entries, reset }).is_ok()
                    })
                    .await
                    .map_err(Failure::from)
                }
                Err(failure) => Err(failure),
            };
            if tx.is_closed()
                || matches!(ended, Err(ref failure) if !matches!(failure, Failure::Retry(_)))
            {
                return;
            }
            backoff.wait(&source).await;
        }
    });
    let handle = EventLogHandle {
        key,
        task: task.abort_handle(),
    };
    (handle, rx)
}

/// Takes a PNG screenshot and writes it to `~/Downloads/<device>-<timestamp>.png`.
pub(super) async fn capture_and_save_screenshot(
    source: DeviceSource,
    key: DeviceKey,
    device_name: String,
) -> Result<PathBuf, String> {
    conn_ui::RT
        .spawn(async move {
            let bytes = fetch_screenshot(&source, &key).await?;
            tokio::task::spawn_blocking(move || save_screenshot_bytes(&device_name, &bytes))
                .await
                .map_err(|err| format!("screenshot save task failed: {err}"))?
        })
        .await
        .map_err(|err| format!("screenshot task failed: {err}"))?
}

/// The Mac may refuse a token in the seconds after Simulators went on: one more attempt has another.
async fn fetch_screenshot(source: &DeviceSource, key: &DeviceKey) -> Result<Vec<u8>, String> {
    let mut retried = false;
    loop {
        source.verify(key).await.map_err(Failure::into_text)?;
        let access = source
            .access(DeviceAccess::Read)
            .await
            .map_err(Failure::into_text)?;
        match capture_device_screenshot(&source.http, access, key.platform, &key.device_id).await {
            Ok(bytes) => return Ok(bytes),
            Err(DeviceHubError::Unauthorized) if !retried && !source.is_refused() => {
                retried = true;
                tokio::time::sleep(RETRY_DELAY).await;
            }
            Err(error) => return Err(Failure::from(error).into_text()),
        }
    }
}

fn save_screenshot_bytes(device_name: &str, png_bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = screenshot_output_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("Could not prepare screenshot folder: {err}"))?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = dir.join(screenshot_filename(device_name, now_ms));
    std::fs::write(&path, png_bytes)
        .map_err(|err| format!("Could not write screenshot file: {err}"))?;
    Ok(path)
}

fn screenshot_output_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let downloads = PathBuf::from(home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    std::env::temp_dir()
}

/// Formats a screenshot filename matching Conn's `DeviceWorkspace.tsx:73`.
#[must_use]
pub(super) fn screenshot_filename(device_name: &str, timestamp_ms: u128) -> String {
    let sanitized: String = device_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let prefix = if sanitized.is_empty() {
        "device"
    } else {
        sanitized.as_str()
    };
    format!("{prefix}-{timestamp_ms}.png")
}

/// Decodes one pass of `serve-sim`'s AVCC stream on a blocking thread, until its channel closes. Sets `unusable` when this
/// Mac cannot decode it.
fn decode_avcc(
    session: &Session,
    mut chunk_rx: mpsc::Receiver<AvccChunk>,
    unusable: &Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    let cancel = Arc::clone(&session.cancel);
    let rotation_deg = Arc::clone(&session.rotation_deg);
    let panel = session.panel.clone();
    let got_picture = Arc::clone(&session.got_picture);
    let unusable = Arc::clone(unusable);
    tokio::task::spawn_blocking(move || {
        let mut decoder: Option<VideoToolboxDecoder> = None;
        let mut nal_length_size: u8 = 4;
        let mut awaiting_keyframe = true;
        let mut decoded_h264 = false;

        while let Some(chunk) = chunk_rx.blocking_recv() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            match chunk {
                AvccChunk::Seed(jpeg) => {
                    if !decoded_h264 {
                        let rot = rotation_deg.load(Ordering::Relaxed);
                        if let Some(frame) = decode_jpeg_to_bgra(&jpeg, rot) {
                            got_picture.store(true, Ordering::Relaxed);
                            panel.picture_blocking(frame);
                        }
                    }
                }
                AvccChunk::Description(avcc) => {
                    awaiting_keyframe = true;
                    match parse_avcc_record(&avcc).and_then(|cfg| {
                        nal_length_size = cfg.nal_length_size;
                        VideoToolboxDecoder::new(&cfg.sps, &cfg.pps).ok()
                    }) {
                        Some(dec) => decoder = Some(dec),
                        None => {
                            unusable.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                AvccChunk::Keyframe(ref data) | AvccChunk::Delta(ref data) => {
                    let is_key = matches!(chunk, AvccChunk::Keyframe(_));
                    if awaiting_keyframe {
                        if !is_key {
                            continue;
                        }
                        awaiting_keyframe = false;
                    }
                    let Some(dec) = decoder.as_mut() else {
                        continue;
                    };
                    let Some(normalized) = normalize_avcc_to_4byte_lengths(data, nal_length_size)
                    else {
                        continue;
                    };
                    match dec.decode_avcc(&normalized) {
                        Ok(Some(frame)) => {
                            decoded_h264 = true;
                            got_picture.store(true, Ordering::Relaxed);
                            let rot = rotation_deg.load(Ordering::Relaxed);
                            panel.picture_blocking(rotate_bgra(frame, rot));
                        }
                        Ok(None) => {}
                        Err(_) => {
                            unusable.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
        }
    })
}

/// Streams `serve-sim` AVCC H.264 frames and decodes them with macOS VideoToolbox.
///
/// Returns `true` if the caller should use MJPEG instead: this Mac cannot decode the stream, or the engine offers none or
/// sends no picture.
async fn run_avcc_loop(session: &Session) -> bool {
    let mut backoff = Backoff::default();
    let mut deadline = session.picture_deadline();
    loop {
        if Instant::now() >= deadline {
            return session.tries_another_format().await;
        }
        let access = match session.source.access(DeviceAccess::Read).await {
            Ok(access) => access,
            Err(failure) => {
                if session.recover(failure, &mut backoff).await {
                    continue;
                }
                return false;
            }
        };
        let (chunk_tx, chunk_rx) = mpsc::channel(H264_DECODE_QUEUE_CAPACITY);
        let unusable = Arc::new(AtomicBool::new(false));
        let decoder = decode_avcc(session, chunk_rx, &unusable);
        let mut fell_behind = false;
        let stream = stream_avcc_chunks(
            &session.source.http,
            access,
            &session.key.device_id,
            |chunk| match chunk_tx.try_send(chunk) {
                Ok(()) => !unusable.load(Ordering::Relaxed),
                Err(error) => {
                    // A full queue: a new connection starts with a keyframe.
                    fell_behind = matches!(error, mpsc::error::TrySendError::Full(_));
                    false
                }
            },
        );
        let ended = tokio::select! {
            ended = stream => Some(ended),
            () = session.no_picture_by(deadline) => None,
        };
        drop(chunk_tx);
        let _ = decoder.await;
        let had_picture = session.end_attempt(&mut deadline, &mut backoff);
        let unusable = unusable.load(Ordering::Relaxed);
        if unusable && ended.is_some() && !had_picture {
            // Found out at once, as with an engine that has no such stream: still the same attempt.
            return true;
        }
        let Some(ended) = ended.filter(|_| !unusable) else {
            return session.tries_another_format().await;
        };
        let failure = match ended {
            Ok(()) => Failure::Retry(
                if fell_behind {
                    "Video decoder fell behind. Reconnecting…"
                } else {
                    "Connecting video…"
                }
                .to_owned(),
            ),
            // An engine without `stream.avcc`.
            Err(DeviceHubError::HttpStatus(404 | 405 | 501)) => return true,
            Err(error) => error.into(),
        };
        if !session.recover(failure, &mut backoff).await {
            return false;
        }
    }
}

/// Runs the dedicated Android `serve-emu` H.264 Annex-B decoder on a blocking thread.
async fn run_android_h264_decoder_loop(session: &Session, mut rx: mpsc::Receiver<AndroidVideoMsg>) {
    let cancel = Arc::clone(&session.cancel);
    let panel = session.panel.clone();
    let input_tx = session.input_tx.clone();
    let got_picture = Arc::clone(&session.got_picture);
    let _ = tokio::task::spawn_blocking(move || {
        let mut decoder: Option<VideoToolboxDecoder> = None;
        let mut last_sps: Vec<Vec<u8>> = Vec::new();
        let mut last_pps: Vec<Vec<u8>> = Vec::new();
        let mut awaiting_keyframe = true;
        let mut last_dims: Option<(u32, u32)> = None;
        let mut last_keyframe_req = std::time::Instant::now()
            .checked_sub(Duration::from_secs(5))
            .unwrap_or_else(std::time::Instant::now);

        while let Some(msg) = rx.blocking_recv() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            match msg {
                AndroidVideoMsg::SessionReset => {
                    decoder = None;
                    last_sps.clear();
                    last_pps.clear();
                    awaiting_keyframe = true;
                    let _ = input_tx.try_send(DeviceInputCommand::AndroidResetVideo);
                }
                AndroidVideoMsg::Packet(raw) => {
                    let semu = parse_semu_packet(&raw);
                    let parsed = annex_b_to_avcc(semu.data);
                    let is_key = semu.is_key.unwrap_or(parsed.is_key);

                    let mut params_changed = false;
                    if !parsed.sps.is_empty() && parsed.sps != last_sps {
                        last_sps = parsed.sps;
                        params_changed = true;
                    }
                    if !parsed.pps.is_empty() && parsed.pps != last_pps {
                        last_pps = parsed.pps;
                        params_changed = true;
                    }

                    if (decoder.is_none() || params_changed)
                        && !last_sps.is_empty()
                        && !last_pps.is_empty()
                    {
                        match VideoToolboxDecoder::new(&last_sps, &last_pps) {
                            Ok(dec) => {
                                decoder = Some(dec);
                                awaiting_keyframe = true;
                            }
                            Err(err) => {
                                panel.status_blocking(StreamStatus::Error(format!(
                                    "Video decoder: {err}"
                                )));
                                decoder = None;
                                continue;
                            }
                        }
                    }

                    let Some(dec) = decoder.as_mut() else {
                        if !is_key && last_keyframe_req.elapsed() >= Duration::from_millis(500) {
                            last_keyframe_req = std::time::Instant::now();
                            let _ = input_tx.try_send(DeviceInputCommand::AndroidResetVideo);
                        }
                        continue;
                    };

                    if parsed.avcc_sample.is_empty() {
                        continue;
                    }
                    if awaiting_keyframe {
                        if !is_key {
                            if last_keyframe_req.elapsed() >= Duration::from_millis(500) {
                                last_keyframe_req = std::time::Instant::now();
                                let _ = input_tx.try_send(DeviceInputCommand::AndroidResetVideo);
                            }
                            continue;
                        }
                        awaiting_keyframe = false;
                    }

                    match dec.decode_avcc(&parsed.avcc_sample) {
                        Ok(Some(frame)) => {
                            let dims = (frame.width, frame.height);
                            if last_dims != Some(dims) {
                                last_dims = Some(dims);
                                let orientation = if frame.width > frame.height {
                                    DeviceOrientation::LandscapeLeft
                                } else {
                                    DeviceOrientation::Portrait
                                };
                                let _ = panel.events_tx.try_send(StreamUiEvent::ScreenConfig(
                                    ScreenInfo {
                                        width: frame.width,
                                        height: frame.height,
                                        orientation,
                                    },
                                ));
                            }
                            got_picture.store(true, Ordering::Relaxed);
                            panel.picture_blocking(frame);
                        }
                        Ok(None) => {}
                        Err(_) => {
                            decoder = None;
                            awaiting_keyframe = true;
                            panel.status_blocking(StreamStatus::Connecting(Some(
                                "Video decoder restarted.".to_owned(),
                            )));
                            let _ = input_tx.try_send(DeviceInputCommand::AndroidResetVideo);
                        }
                    }
                }
            }
        }
    })
    .await;
}

/// Keeps the input socket open. An emulator's carries its video too, so `video` is where that goes, and what ends the socket
/// for good is the status its stream ends with. That is answered, not shown: the decoder may still have work queued. Without
/// a picture by the deadline it gives up, whether an attempt hangs, fails at once or waits for the next.
async fn run_input_ws_loop(
    session: &Session,
    mut commands: mpsc::Receiver<DeviceInputCommand>,
    video: Option<mpsc::Sender<AndroidVideoMsg>>,
) -> Option<StreamStatus> {
    let key = &session.key;
    let mut backoff = Backoff::default();
    let mut deadline = session.picture_deadline();
    let gave_up = || StreamStatus::Error(NO_VIDEO.to_owned());
    loop {
        let connected = AtomicBool::new(false);
        let attempt = async {
            if key.platform == DevicePlatform::Ios {
                let access = session.source.access(DeviceAccess::Read).await?;
                prime_ios_helper(&session.source.http, access, &key.device_id).await?;
            }
            // Another emulator can have the port by now, and would get the input.
            session.source.verify(key).await?;
            let access = session.source.access(DeviceAccess::Operate).await?;
            let (events_tx, mut events_rx) = mpsc::channel::<DeviceInputEvent>(32);
            let forward = async {
                while let Some(event) = events_rx.recv().await {
                    if matches!(
                        event,
                        DeviceInputEvent::Connected {
                            connected: true,
                            ..
                        }
                    ) {
                        connected.store(true, Ordering::Relaxed);
                    }
                    forward_input_event(session, video.as_ref(), event).await;
                }
            };
            let run = async {
                // Ends `forward` with the socket.
                let events_tx = events_tx;
                run_device_input_ws(
                    access,
                    key.platform,
                    &key.device_id,
                    video.is_some(),
                    &mut commands,
                    &events_tx,
                )
                .await
            };
            let (ended, ()) = tokio::join!(run, forward);
            ended.map_err(Failure::from)
        };
        let attempt = async {
            tokio::select! {
                biased;
                ended = Box::pin(attempt) => ended,
                () = session.no_picture_by(deadline), if video.is_some() => {
                    Err(Failure::Stop(NO_VIDEO.to_owned()))
                }
            }
        };
        let failure = match attempt.await {
            // The panel let go of the stream.
            Ok(()) => return None,
            Err(failure) => failure,
        };
        if let Some(video) = &video {
            let _ = video.try_send(AndroidVideoMsg::SessionReset);
            session.input(false, None).await;
            session.end_attempt(&mut deadline, &mut backoff);
            let ended = tokio::select! {
                // What ends the stream for good is answered at once, also past the deadline.
                biased;
                ended = session.wait_out(failure, &mut backoff) => ended,
                () = tokio::time::sleep_until(deadline) => Some(gave_up()),
            };
            if ended.is_some() {
                return ended;
            }
            continue;
        }
        if connected.load(Ordering::Relaxed) {
            backoff.reset();
        }
        let retry = matches!(failure, Failure::Retry(_));
        session.input(false, Some(failure.into_text())).await;
        if !retry {
            return None;
        }
        backoff.wait(&session.source).await;
    }
}

async fn forward_input_event(
    session: &Session,
    video: Option<&mpsc::Sender<AndroidVideoMsg>>,
    event: DeviceInputEvent,
) {
    match event {
        DeviceInputEvent::Connected { connected, detail } => {
            session.input(connected, detail).await;
        }
        DeviceInputEvent::ScreenConfig(config) => {
            let info = ScreenInfo {
                width: config.width,
                height: config.height,
                orientation: config.orientation,
            };
            session.rotation_deg.store(
                screen_rotation_degrees(session.key.platform, Some(info)),
                Ordering::Relaxed,
            );
            let _ = session
                .panel
                .events_tx
                .send(StreamUiEvent::ScreenConfig(info))
                .await;
        }
        DeviceInputEvent::AndroidVideoSession => {
            if let Some(video) = video {
                let _ = video.try_send(AndroidVideoMsg::SessionReset);
            }
        }
        DeviceInputEvent::AndroidVideoPacket(raw) => {
            if let Some(video) = video
                && let Err(mpsc::error::TrySendError::Full(_)) =
                    video.try_send(AndroidVideoMsg::Packet(raw))
            {
                // The decoder is behind: skip to a fresh keyframe.
                let _ = session
                    .input_tx
                    .try_send(DeviceInputCommand::AndroidResetVideo);
            }
        }
    }
}

async fn run_foreground_loop(session: &Session) {
    let mut backoff = Backoff::default();
    loop {
        let ended = match session.source.access(DeviceAccess::Read).await {
            Ok(access) => stream_device_foreground(
                &session.source.http,
                access,
                &session.key.device_id,
                |app| {
                    backoff.reset();
                    let _ = session
                        .panel
                        .events_tx
                        .try_send(StreamUiEvent::ForegroundApp(app));
                    true
                },
            )
            .await
            .map_err(Failure::from),
            Err(failure) => Err(failure),
        };
        // The video says why.
        if matches!(ended, Err(ref failure) if !matches!(failure, Failure::Retry(_))) {
            return;
        }
        backoff.wait(&session.source).await;
    }
}

async fn run_mjpeg(session: &Session) {
    let raw_slot = RawFrameSlot::new();
    tokio::select! {
        () = run_mjpeg_reader_loop(session, &raw_slot) => {}
        () = run_jpeg_decoder_loop(session, &raw_slot) => {}
    }
}

/// Decodes the newest JPEG, for as long as the reader runs.
async fn run_jpeg_decoder_loop(session: &Session, raw_slot: &RawFrameSlot) {
    loop {
        let Some(raw) = raw_slot.take() else {
            raw_slot.notify.notified().await;
            continue;
        };
        let rotation = session.rotation_deg.load(Ordering::Relaxed);
        let decoded = tokio::task::spawn_blocking(move || decode_jpeg_to_bgra(&raw, rotation));
        if let Ok(Some(frame)) = decoded.await {
            session.got_picture.store(true, Ordering::Relaxed);
            session.panel.picture(frame).await;
        }
    }
}

async fn run_mjpeg_reader_loop(session: &Session, raw_slot: &RawFrameSlot) {
    let mut backoff = Backoff::default();
    let mut deadline = session.picture_deadline();
    loop {
        if Instant::now() >= deadline {
            return session
                .panel
                .status(StreamStatus::Error(NO_VIDEO.to_owned()))
                .await;
        }
        let failure = match session.source.access(DeviceAccess::Read).await {
            Ok(access) => {
                let stream = stream_mjpeg_frames(
                    &session.source.http,
                    access,
                    &session.key.device_id,
                    |jpeg| {
                        raw_slot.push(jpeg);
                        true
                    },
                );
                tokio::select! {
                    biased;
                    ended = stream => ended.map_or_else(Failure::from, |()| {
                        Failure::Retry("Connecting video…".to_owned())
                    }),
                    () = session.no_picture_by(deadline) => Failure::Stop(NO_VIDEO.to_owned()),
                }
            }
            Err(failure) => failure,
        };
        session.end_attempt(&mut deadline, &mut backoff);
        if !session.recover(failure, &mut backoff).await {
            return;
        }
    }
}

/// Decodes a JPEG payload into a premultiplied BGRA [`DecodedFrame`], optionally rotating
/// 90° CW (`90`), 90° CCW (`-90`), or 180° (`180`) to match `DeviceStreamView`'s iOS rotation.
#[must_use]
pub(super) fn decode_jpeg_to_bgra(jpeg: &[u8], rotation_deg: i16) -> Option<DecodedFrame> {
    let decoded = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .or_else(|_| image::load_from_memory(jpeg))
        .ok()?;
    let oriented = match rotation_deg {
        90 => decoded.rotate90(),
        -90 | 270 => decoded.rotate270(),
        180 | -180 => decoded.rotate180(),
        _ => decoded,
    };
    let mut rgba = oriented.to_rgba8();
    // GPUI `RenderImage` stores premultiplied 32-bit BGRA pixels inside `image::RgbaImage`.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let width = rgba.width();
    let height = rgba.height();
    Some(DecodedFrame {
        width,
        height,
        bgra: rgba.into_raw(),
    })
}

/// Display rotation in degrees for raw portrait `serve-sim` framebuffers (`screenRotation` in
/// `DeviceStreamView.tsx`).
#[must_use]
pub(super) const fn screen_rotation_degrees(
    platform: DevicePlatform,
    screen: Option<ScreenInfo>,
) -> i16 {
    let Some(screen) = screen else {
        return 0;
    };
    if !matches!(platform, DevicePlatform::Ios) || screen.width > screen.height {
        return 0;
    }
    match screen.orientation {
        DeviceOrientation::LandscapeLeft => 90,
        DeviceOrientation::LandscapeRight => -90,
        DeviceOrientation::PortraitUpsideDown => 180,
        DeviceOrientation::Portrait => 0,
    }
}

/// Displayed aspect ratio (`width / height`) matching `screenAspect` in `DeviceStreamView.tsx`.
#[must_use]
pub(super) fn screen_aspect(
    platform: DevicePlatform,
    screen: Option<ScreenInfo>,
    frame_size: Option<(u32, u32)>,
) -> f32 {
    if let Some(screen) = screen
        && screen.width > 0
        && screen.height > 0
    {
        let landscape = matches!(
            screen.orientation,
            DeviceOrientation::LandscapeLeft | DeviceOrientation::LandscapeRight
        );
        let (w, h) = if landscape {
            (
                screen.width.max(screen.height) as f32,
                screen.width.min(screen.height) as f32,
            )
        } else {
            (
                screen.width.min(screen.height) as f32,
                screen.width.max(screen.height) as f32,
            )
        };
        return w / h;
    }
    if let Some((w, h)) = frame_size
        && w > 0
        && h > 0
    {
        return w as f32 / h as f32;
    }
    match platform {
        DevicePlatform::Ios => 9.0 / 19.5,
        DevicePlatform::Android => 9.0 / 20.0,
    }
}

/// The window rectangle of `bounds`, for `conn_video::fit`.
fn frame_rect(bounds: Bounds<Pixels>) -> FrameRect {
    FrameRect {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
    }
}

/// Maps a GPUI window pointer coordinate into normalized `[0.0, 1.0]` coordinates inside the
/// aspect-fitted device frame. When `clamp_outside` is `false`, returns `None` for clicks in the
/// letterbox/pillarbox margins.
#[must_use]
pub(super) fn map_window_point_to_screen(
    pos: Point<Pixels>,
    viewport: Bounds<Pixels>,
    aspect: f32,
    clamp_outside: bool,
) -> Option<(f64, f64)> {
    fit::map_window_point_to_screen(
        f32::from(pos.x),
        f32::from(pos.y),
        frame_rect(viewport),
        aspect,
        clamp_outside,
    )
}

#[cfg(test)]
mod tests {
    use gpui_kit::{point, px, size};
    use image::codecs::jpeg::JpegEncoder;
    use image::{Rgb, RgbImage};

    use super::*;

    fn encode_test_jpeg(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let img = RgbImage::from_pixel(width, height, Rgb([r, g, b]));
        let mut out = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut out, 100);
        let _ = enc.encode_image(&img);
        out
    }

    #[test]
    fn decodes_jpeg_to_bgra_and_rotates_landscape() {
        let jpeg = encode_test_jpeg(16, 32, 250, 10, 20);
        let Some(frame) = decode_jpeg_to_bgra(&jpeg, 0) else {
            panic!("synthetic JPEG must decode");
        };
        assert_eq!(
            (frame.width, frame.height),
            (16, 32),
            "unrotated dimensions must match input JPEG"
        );
        assert_eq!(
            frame.bgra.len(),
            16 * 32 * 4,
            "BGRA buffer must hold 4 bytes per pixel"
        );
        assert!(
            frame.bgra[2] > 200 && frame.bgra[0] < 60 && frame.bgra[3] == 255,
            "expected BGRA with high R at index 2, got {:?}",
            &frame.bgra[..4]
        );

        let Some(rotated) = decode_jpeg_to_bgra(&jpeg, 90) else {
            panic!("90-degree rotated JPEG must decode");
        };
        assert_eq!(
            (rotated.width, rotated.height),
            (32, 16),
            "90-degree rotation must transpose portrait dimensions to landscape"
        );
    }

    #[test]
    fn computes_screen_aspect_rotation_and_pointer_mapping() {
        let portrait = ScreenInfo {
            width: 390,
            height: 844,
            orientation: DeviceOrientation::Portrait,
        };
        assert_eq!(
            screen_rotation_degrees(DevicePlatform::Ios, Some(portrait)),
            0,
            "portrait iOS needs no rotation"
        );
        let landscape = ScreenInfo {
            width: 390,
            height: 844,
            orientation: DeviceOrientation::LandscapeLeft,
        };
        assert_eq!(
            screen_rotation_degrees(DevicePlatform::Ios, Some(landscape)),
            90,
            "raw portrait serve-sim buffer in landscape_left must rotate 90deg"
        );
        let aspect = screen_aspect(DevicePlatform::Ios, Some(landscape), None);
        assert!(
            aspect > 2.0,
            "landscape aspect must be width/height > 1, got {aspect}"
        );

        let viewport = Bounds {
            origin: point(px(100.0), px(50.0)),
            size: size(px(400.0), px(400.0)),
        };
        assert!(
            map_window_point_to_screen(point(px(150.0), px(250.0)), viewport, 0.5, false).is_none(),
            "click in left pillarbox margin must be ignored when not clamping"
        );
        let center = map_window_point_to_screen(point(px(300.0), px(250.0)), viewport, 0.5, false)
            .expect("center click inside fitted frame");
        assert!(
            (center.0 - 0.5).abs() < 1e-6 && (center.1 - 0.5).abs() < 1e-6,
            "center of fitted frame must map to (0.5, 0.5), got {center:?}"
        );
        let clamped = map_window_point_to_screen(point(px(120.0), px(500.0)), viewport, 0.5, true)
            .expect("clamped drag outside frame");
        assert_eq!(
            clamped,
            (0.0, 1.0),
            "drag outside frame must clamp to [0, 1]"
        );
    }

    #[test]
    fn sanitizes_screenshot_filename_like_conn() {
        assert_eq!(
            screenshot_filename("iPhone 16 Pro (iOS 18)", 1_700_000_000_000),
            "iPhone-16-Pro--iOS-18--1700000000000.png",
            "screenshot filename must sanitize non-alphanumeric characters to hyphens"
        );
    }
}
