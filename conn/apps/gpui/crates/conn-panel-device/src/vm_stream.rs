//! Mac VM screens, without GPUI: which environments may have one, the live session behind
//! the viewport, and the keyboard rules that decide what goes to the VM.
//!
//! This is separate from the mobile device hub on purpose. A Mac VM screen is
//! `conn_client::screen` (`GET /api/screen/status`, `GET /api/screen/ws`) on the VM's own
//! environment; it has no `DevicePlatform`, host or `/api/device-hub` route.
//!
//! - **Discovery.** The app hands the panel [`ScreenCandidate`]s: the open thread's
//!   connection and every connected linked Orbit environment. [`probe_candidates`] asks each
//!   for its screen status within 1.5 s, in parallel, and keeps the ones that are available
//!   and enabled.
//!   A candidate without a trusted environment id is not probed: the bearer goes nowhere.
//! - **Session.** [`start_vm_stream`] runs on the candidate's own connection runtime. Every
//!   handshake, reconnects included, first checks that the server names the environment id
//!   the app trusts for it (from its authenticated server config), so a VM that went away is
//!   never replaced by whatever answers at its address, and it never falls back to another
//!   host. Without that id the session does not start. Video goes through `conn-video`'s
//!   zero-copy decoder into `420f` `IOSurface` frames that the viewport paints as they are; a
//!   recoverable decode error (such as `kVTInvalidSessionErr` after the host slept) resets
//!   the decoder, waits for the next IDR and asks for one. Only deltas are dropped when the
//!   decoder falls behind: an `avcC` or IDR waits for room. Each frame carries the epoch of
//!   the `config` it was sent under ([`VmFrame`]): the viewport drops frames older than its
//!   configuration and sends no input until a frame of the current epoch is on screen
//!   ([`is_stale_frame`], [`input_epoch`]), so a click never lands on a layout it was not
//!   aimed at.
//! - **Display size.** Always 2× Retina. [`VmDisplayMode::Dynamic`] asks the helper for a
//!   display the size of the viewport ([`dynamic_size`]), so the Mac lays out its desktop for
//!   the panel; [`VmDisplayMode::Fit`] streams the Mac's own display and fits it in.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_client::Connection;
use conn_client::device_hub::{
    AvccConfig, HvccConfig, normalize_avcc_to_4byte_lengths, parse_avcc_record, parse_hvcc_record,
};
use conn_client::screen::{
    KeyPhase, MAX_SCREEN_CLIPBOARD_BYTES, ScreenClientError, ScreenClientEvent,
    ScreenClientMessage, ScreenCodec, ScreenCommandSender, ScreenDisplayMode, ScreenProbeOutcome,
    ScreenServerMessage, ScreenStatusResponse, ScreenTag, ScreenTccStatus, mods,
};
use conn_video::{SurfaceFrame, VideoToolboxDecoder};
use gpui_kit::Keystroke;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

/// Access units waiting for the decoder before deltas are dropped.
const DECODE_QUEUE: usize = 8;
/// Status and control events waiting for the panel.
const EVENT_QUEUE: usize = 64;
/// The shortest gap between two keyframe requests.
const KEYFRAME_REQUEST_GAP: Duration = Duration::from_millis(500);
/// How often Commander re-sends `request_keyframe` while dropping deltas and waiting for an IDR.
const SKIPPING_KEYFRAME_RETRY: Duration = Duration::from_secs(1);
/// The longest wait between two reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// The stream size Fit asks for, in pixels: a 1440×900 pt display at 2×.
pub(super) const FIT_RETINA_SIZE: (u32, u32) = (2880, 1800);
/// Target frame rate Commander requests from the screen helper.
pub(super) const TARGET_FPS: u32 = 60;
/// Video codecs Commander advertises in `configure`, in preference order.
pub(super) const SUPPORTED_CODECS: &[ScreenCodec] = &[ScreenCodec::Hevc, ScreenCodec::H264];
/// The display widths Dynamic asks for, in points (the helper clamps to the same range).
pub(super) const DYNAMIC_WIDTH: std::ops::RangeInclusive<u32> = 480..=1920;
/// The display heights Dynamic asks for, in points.
pub(super) const DYNAMIC_HEIGHT: std::ops::RangeInclusive<u32> = 480..=1500;
/// How long the viewport must keep a new size before Dynamic asks for it.
pub(super) const RESIZE_DEBOUNCE: Duration = Duration::from_millis(200);
/// The smallest change, in points on either side, that Dynamic asks for: layout jitter of a
/// pixel or two never resizes the Mac's display.
pub(super) const RESIZE_THRESHOLD: u32 = 8;

/// How the Mac's display fills the viewport. Both stream at 2× Retina.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum VmDisplayMode {
    /// The Mac's display is resized to the viewport, so its desktop fills it 1:1.
    #[default]
    Dynamic,
    /// The Mac's own 1440×900 pt display, fitted into the viewport.
    Fit,
}

/// The display size Dynamic asks for a viewport of `width` by `height` points: clamped to
/// [`DYNAMIC_WIDTH`] by [`DYNAMIC_HEIGHT`], in even points.
pub(super) fn dynamic_size(width: f32, height: f32) -> (u32, u32) {
    let fit = |value: f32, range: &std::ops::RangeInclusive<u32>| {
        // Finite and clamped to the range first, so the cast neither truncates nor wraps.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to a u32 range first"
        )]
        let points = if value.is_finite() {
            value
                .round()
                .clamp(*range.start() as f32, *range.end() as f32) as u32
        } else {
            *range.start()
        };
        points & !1
    };
    (fit(width, &DYNAMIC_WIDTH), fit(height, &DYNAMIC_HEIGHT))
}

/// Whether `next` differs from the size last asked for by at least [`RESIZE_THRESHOLD`].
pub(super) fn is_resize(last: Option<(u32, u32)>, next: (u32, u32)) -> bool {
    last.is_none_or(|(w, h)| {
        w.abs_diff(next.0) >= RESIZE_THRESHOLD || h.abs_diff(next.1) >= RESIZE_THRESHOLD
    })
}

/// The `configure` for `mode`: Dynamic sizes the display to `viewport` (logical points) at 2×;
/// Fit asks for the fixed display at 2×. Dynamic without a viewport yet sends nothing.
///
/// Only the controller may change the Mac's display (the server drops it from anyone else),
/// so without `control` this asks only for Fit's 2× encoding and leaves the display alone.
pub(super) fn configure_message(
    mode: VmDisplayMode,
    viewport: Option<(u32, u32)>,
    control: bool,
) -> Option<ScreenClientMessage> {
    let codecs = Some(SUPPORTED_CODECS.to_vec());
    if !control {
        return Some(ScreenClientMessage::Configure {
            max_width: Some(FIT_RETINA_SIZE.0),
            max_height: Some(FIT_RETINA_SIZE.1),
            fps: Some(TARGET_FPS),
            mode: None,
            logical_width: None,
            logical_height: None,
            codecs,
        });
    }
    match mode {
        VmDisplayMode::Dynamic => {
            let (width, height) = viewport?;
            Some(ScreenClientMessage::Configure {
                max_width: Some(width * 2),
                max_height: Some(height * 2),
                fps: Some(TARGET_FPS),
                mode: Some(ScreenDisplayMode::Dynamic),
                logical_width: Some(width),
                logical_height: Some(height),
                codecs,
            })
        }
        VmDisplayMode::Fit => Some(ScreenClientMessage::Configure {
            max_width: Some(FIT_RETINA_SIZE.0),
            max_height: Some(FIT_RETINA_SIZE.1),
            fps: Some(TARGET_FPS),
            mode: Some(ScreenDisplayMode::Fixed),
            logical_width: None,
            logical_height: None,
            codecs,
        }),
    }
}

/// Whether a [`ScreenCandidate`] is a host environment (primary server or Orbit Node) or an
/// Orbit Instance. Rejected rows are shown only for Instances so host nodes like `nick` and
/// `agent` do not clutter the list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScreenCandidateKind {
    #[default]
    Host,
    Instance,
}

/// A running environment that may serve a Mac screen.
#[derive(Clone, Debug)]
pub struct ScreenCandidate {
    /// How the app names the environment: its Orbit id, or the primary server's URL.
    pub key: String,
    pub label: String,
    /// The Orbit Node it runs on, shown as a badge.
    pub host: Option<String>,
    /// The environment id the app trusts for this server, from its authenticated config. The
    /// probe and every handshake require the server to name it; without it (and without the
    /// connection's own expected environment) nothing is sent.
    pub server_environment_id: Option<String>,
    /// The environment's own authenticated connection, or `None` while the Instance is
    /// demanded by discovery and still pairing or connecting.
    pub connection: Option<Connection>,
    /// Why an unconnected discovery Instance is not connecting yet (e.g. a pairing error,
    /// certificate mismatch, or repeated reconnect failures).
    pub pending: Option<String>,
    /// The connection of the thread that is open.
    pub current: bool,
    /// Host environment vs Orbit Instance.
    pub kind: ScreenCandidateKind,
}

impl ScreenCandidate {
    /// Whether `other` names the same environment over the same connection (or both are still
    /// connecting with the same pending reason).
    pub(super) fn same_target(&self, other: &Self) -> bool {
        self.key == other.key
            && self.server_environment_id == other.server_environment_id
            && self.kind == other.kind
            && self.pending == other.pending
            && match (&self.connection, &other.connection) {
                (Some(a), Some(b)) => a.is_same_connection(b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Outcome of probing one [`ScreenCandidate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum VmProbeOutcome {
    /// `GET /api/screen/status` said `available && enabled`: the row opens the screen.
    Usable(ScreenStatusResponse),
    /// Demanded by device screen discovery and still pairing or connecting.
    Connecting,
    /// `GET /api/screen/status` failed, reported screen sharing off, or the candidate could not
    /// connect yet (carrying its short user-facing reason).
    Rejected(String),
}

impl VmProbeOutcome {
    /// Whether the candidate can open a screen stream right now.
    pub(super) const fn is_usable(&self) -> bool {
        matches!(self, Self::Usable(_))
    }

    /// Short status reason shown on non-usable Instance rows.
    pub(super) fn reason_label(&self) -> Option<&str> {
        match self {
            Self::Usable(_) => None,
            Self::Connecting => Some("Connecting…"),
            Self::Rejected(reason) => Some(reason.as_str()),
        }
    }
}

/// A probed candidate and its outcome.
#[derive(Clone, Debug)]
pub(super) struct VmEntry {
    pub(super) candidate: ScreenCandidate,
    pub(super) outcome: VmProbeOutcome,
}

/// Probes every candidate's `GET /api/screen/status` at once and returns each usable candidate
/// plus every Orbit Instance outcome (connecting or rejected). Non-usable host nodes and the
/// primary server are omitted so they do not clutter the list.
pub(super) async fn probe_candidates(candidates: Vec<ScreenCandidate>) -> Vec<VmEntry> {
    let probes = candidates.into_iter().map(|candidate| async move {
        let outcome = match (candidate.connection.as_ref(), candidate.pending.as_ref()) {
            (None, Some(reason)) => VmProbeOutcome::Rejected(reason.clone()),
            (None, None) => VmProbeOutcome::Connecting,
            (Some(connection), _) => {
                match connection
                    .probe_screen_status(candidate.server_environment_id.clone())
                    .await
                {
                    ScreenProbeOutcome::Usable(status) => VmProbeOutcome::Usable(status),
                    ScreenProbeOutcome::Rejected(rejection) => {
                        VmProbeOutcome::Rejected(rejection.label().to_owned())
                    }
                }
            }
        };
        VmEntry { candidate, outcome }
    });
    let mut entries: Vec<VmEntry> = futures::future::join_all(probes)
        .await
        .into_iter()
        .filter(|entry| {
            entry.outcome.is_usable() || entry.candidate.kind == ScreenCandidateKind::Instance
        })
        .collect();
    entries.sort_by(|a, b| {
        b.outcome
            .is_usable()
            .cmp(&a.outcome.is_usable())
            .then_with(|| b.candidate.current.cmp(&a.candidate.current))
            .then_with(|| {
                matches!(b.outcome, VmProbeOutcome::Connecting)
                    .cmp(&matches!(a.outcome, VmProbeOutcome::Connecting))
            })
            .then_with(|| {
                a.candidate
                    .label
                    .to_ascii_lowercase()
                    .cmp(&b.candidate.label.to_ascii_lowercase())
            })
    });
    entries
}

/// The keys that identify a candidate list, to tell when it changed.
pub(super) fn candidate_keys(candidates: &[ScreenCandidate]) -> Vec<String> {
    let mut keys: Vec<String> = candidates.iter().map(|c| c.key.clone()).collect();
    keys.sort();
    keys
}

/// What the viewport's status dot says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum VmStatus {
    Connecting(Option<String>),
    Connected,
    /// The helper lacks Screen Recording or Accessibility.
    TccRequired(String),
    /// Gone for good; Reconnect starts over.
    Disconnected(String),
}

impl VmStatus {
    pub(super) fn label(&self) -> String {
        match self {
            Self::Connecting(None) => "Connecting".to_owned(),
            Self::Connecting(Some(detail)) => format!("Connecting · {detail}"),
            Self::Connected => "Connected".to_owned(),
            Self::TccRequired(_) => "TCC required".to_owned(),
            Self::Disconnected(_) => "Disconnected".to_owned(),
        }
    }
}

/// The stream geometry and codec of the newest `config`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct VmConfig {
    pub(super) epoch: u64,
    pub(super) logical_width: u32,
    pub(super) logical_height: u32,
    pub(super) encoded_width: u32,
    pub(super) encoded_height: u32,
    /// The helper's mode for this epoch; `None` from a helper that cannot resize.
    pub(super) mode: Option<ScreenDisplayMode>,
    /// The video codec for this epoch (`H264` when absent from older helpers).
    pub(super) codec: ScreenCodec,
}

impl VmConfig {
    /// `width / height` of the desktop, for fitting and pointer mapping.
    pub(super) fn aspect(&self) -> f32 {
        let (w, h) = if self.encoded_width > 0 && self.encoded_height > 0 {
            (self.encoded_width, self.encoded_height)
        } else {
            (self.logical_width, self.logical_height)
        };
        if h == 0 {
            16.0 / 10.0
        } else {
            w as f32 / h as f32
        }
    }
}

/// A decoded frame and the epoch of the `config` it was sent under.
#[derive(Debug)]
pub(super) struct VmFrame {
    pub(super) epoch: u64,
    pub(super) frame: SurfaceFrame,
}

/// The newest decoded frame. Storing replaces a frame the panel has not taken, so a slow
/// panel drops stale frames (their buffers go back to the decoder's pool) instead of queueing.
#[derive(Debug, Default)]
pub(super) struct VmFrameSlot(Mutex<Option<VmFrame>>);

impl VmFrameSlot {
    fn store(&self, frame: VmFrame) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(frame);
        }
    }

    /// Takes the newest frame, leaving the slot empty.
    pub(super) fn take(&self) -> Option<VmFrame> {
        self.0.lock().ok().and_then(|mut guard| guard.take())
    }
}

/// Whether a frame of `frame_epoch` came from before the panel's `config`: a late frame of an
/// older layout, dropped. A frame ahead of the `config` (its event not handled yet) is shown.
pub(super) fn is_stale_frame(frame_epoch: u64, config: Option<&VmConfig>) -> bool {
    config.is_some_and(|config| frame_epoch < config.epoch)
}

/// The epoch input is sent with: the `config`'s, once the frame on screen is of that epoch.
/// Until then the user sees another layout than the one input would land on, so none is sent.
pub(super) fn input_epoch(config: Option<&VmConfig>, shown_epoch: Option<u64>) -> Option<u64> {
    let config = config?;
    (shown_epoch == Some(config.epoch)).then_some(config.epoch)
}

/// The newest `hello`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VmHello {
    pub(super) tcc: ScreenTccStatus,
    pub(super) control_granted: bool,
    pub(super) screen_locked: bool,
    pub(super) secure_input: bool,
}

impl VmHello {
    /// What the helper still needs, or `None` when capture and input are allowed.
    pub(super) fn missing_grants(&self) -> Option<String> {
        let mut missing = Vec::new();
        if !self.tcc.screen_capture {
            missing.push("Screen Recording");
        }
        if !self.tcc.accessibility || !self.tcc.post_events {
            missing.push("Accessibility");
        }
        (!missing.is_empty()).then(|| {
            format!(
                "Grant Factory Portal {} in the VM's System Settings › Privacy & Security.",
                missing.join(" and ")
            )
        })
    }
}

/// What the session tells the panel.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum VmEvent {
    Status(VmStatus),
    Hello(VmHello),
    Config(VmConfig),
    Clipboard(String),
    ClipboardAck,
    ServerError {
        code: String,
        message: String,
    },
    /// The decoder hit something it cannot recover from by itself; the socket stays up.
    VideoIssue(String),
}

/// A running session. Dropping it releases every key and closes the socket.
pub(super) struct VmStreamHandle {
    pub(super) key: String,
    commands: Arc<Mutex<Option<ScreenCommandSender>>>,
    cancel: Arc<AtomicBool>,
    wake: Arc<Notify>,
    abort: AbortHandle,
}

impl std::fmt::Debug for VmStreamHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmStreamHandle")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl VmStreamHandle {
    /// Sends `message` on the live socket. False while reconnecting or when the queue is full.
    pub(super) fn send(&self, message: ScreenClientMessage) -> bool {
        self.commands
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|tx| tx.send(message).is_ok()))
            .unwrap_or(false)
    }

    /// Drops the live socket without flushing, after a release could not be sent: the server
    /// then releases every key and button. The session reconnects as after any drop.
    pub(super) fn fail_socket(&self) {
        if let Ok(slot) = self.commands.lock()
            && let Some(tx) = slot.as_ref()
        {
            tx.abort();
        }
    }

    /// Whether [`Self::stop`] ran.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// Skips the rest of the reconnect wait.
    pub(super) fn reconnect_now(&self) {
        self.wake.notify_one();
    }

    /// Releases every key and button, closes the socket and stops reconnecting.
    pub(super) fn stop(&mut self) {
        if self.cancel.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut slot) = self.commands.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(ScreenClientMessage::ReleaseAll);
            tx.close();
        }
        self.wake.notify_one();
        // The socket task flushes release_all and closes; only the reconnect loop is aborted.
        self.abort.abort();
    }
}

impl Drop for VmStreamHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the panel reads from a session.
pub(super) struct VmStreamReceivers {
    pub(super) surface_slot: Arc<VmFrameSlot>,
    pub(super) frame_wake_rx: mpsc::Receiver<()>,
    pub(super) events_rx: mpsc::Receiver<VmEvent>,
}

/// Starts the session for `target` on `connection`'s runtime.
pub(super) fn start_vm_stream(
    target: &ScreenCandidate,
    connection: Connection,
) -> (VmStreamHandle, VmStreamReceivers) {
    let surface_slot = Arc::new(VmFrameSlot::default());
    let (frame_wake_tx, frame_wake_rx) = mpsc::channel(1);
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let commands = Arc::new(Mutex::new(None));
    let cancel = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Notify::new());
    let runtime = connection.runtime().clone();
    let session = Session {
        connection,
        expected: target.server_environment_id.clone(),
        commands: Arc::clone(&commands),
        cancel: Arc::clone(&cancel),
        wake: Arc::clone(&wake),
        surface_slot: Arc::clone(&surface_slot),
        frame_wake_tx,
        events_tx,
    };
    let task = runtime.spawn(session.run());
    (
        VmStreamHandle {
            key: target.key.clone(),
            commands,
            cancel,
            wake,
            abort: task.abort_handle(),
        },
        VmStreamReceivers {
            surface_slot,
            frame_wake_rx,
            events_rx,
        },
    )
}

struct Session {
    connection: Connection,
    expected: Option<String>,
    commands: Arc<Mutex<Option<ScreenCommandSender>>>,
    cancel: Arc<AtomicBool>,
    wake: Arc<Notify>,
    surface_slot: Arc<VmFrameSlot>,
    frame_wake_tx: mpsc::Sender<()>,
    events_tx: mpsc::Sender<VmEvent>,
}

/// Whether a connect failure ends the session instead of being retried.
fn is_final(error: &ScreenClientError) -> bool {
    matches!(
        error,
        ScreenClientError::NoBearer
            | ScreenClientError::InvalidUrl(_)
            | ScreenClientError::Unavailable
            | ScreenClientError::Forbidden
            | ScreenClientError::Unauthorized
            | ScreenClientError::EnvironmentMismatch { .. }
            | ScreenClientError::NoExpectedEnvironment
    )
}

/// The wait before reconnect attempt `attempt` (1-based): 1, 2, 4, 8, then 10 s.
pub(super) fn backoff(attempt: u32) -> Duration {
    let doublings = attempt.saturating_sub(1).min(4);
    Duration::from_secs(1 << doublings).min(MAX_BACKOFF)
}

impl Session {
    fn emit(&self, event: VmEvent) {
        let _ = self.events_tx.try_send(event);
    }

    async fn run(self) {
        // Never pinned from whatever answers: the id comes from the app or the connection.
        let expected = self.expected.clone();
        let mut attempt: u32 = 0;
        while !self.cancel.load(Ordering::Acquire) {
            self.emit(VmEvent::Status(VmStatus::Connecting(
                (attempt > 0).then(|| format!("retry {attempt}")),
            )));
            match self.connection.connect_screen(expected.clone()).await {
                Ok(session) => {
                    if let Ok(mut slot) = self.commands.lock() {
                        *slot = Some(session.commands.clone());
                    }
                    let reason = self.pump(session.events, session.commands).await;
                    if let Ok(mut slot) = self.commands.lock() {
                        *slot = None;
                    }
                    if self.cancel.load(Ordering::Acquire) {
                        return;
                    }
                    if reason.is_revoked() {
                        self.emit(VmEvent::Status(VmStatus::Disconnected(
                            "This session's access was revoked.".to_owned(),
                        )));
                        return;
                    }
                    attempt = 1;
                    self.emit(VmEvent::Status(VmStatus::Connecting(Some(
                        if reason.reason.is_empty() {
                            "reconnecting".to_owned()
                        } else {
                            reason.reason
                        },
                    ))));
                }
                Err(error) if is_final(&error) => {
                    self.emit(VmEvent::Status(VmStatus::Disconnected(error.to_string())));
                    return;
                }
                Err(error) => {
                    attempt = attempt.saturating_add(1);
                    self.emit(VmEvent::Status(VmStatus::Connecting(Some(
                        error.to_string(),
                    ))));
                }
            }
            tokio::select! {
                () = tokio::time::sleep(backoff(attempt.max(1))) => {}
                () = self.wake.notified() => {}
            }
        }
    }

    /// Relays one socket until it closes. Returns why it closed.
    async fn pump(
        &self,
        mut events: mpsc::Receiver<ScreenClientEvent>,
        commands: ScreenCommandSender,
    ) -> conn_client::screen::ScreenCloseReason {
        // A frame left from the previous socket belongs to another epoch numbering.
        let _ = self.surface_slot.take();
        let (video_tx, mut video_rx) = mpsc::channel::<VideoPacket>(DECODE_QUEUE);
        let decoder = DecodeWorker {
            slot: Arc::clone(&self.surface_slot),
            wake: self.frame_wake_tx.clone(),
            events: self.events_tx.clone(),
            commands: commands.clone(),
            cancel: Arc::clone(&self.cancel),
        };
        let worker = tokio::task::spawn_blocking(move || decoder.run(&mut video_rx));
        let reason = relay_events(
            &mut events,
            &video_tx,
            SKIPPING_KEYFRAME_RETRY,
            || {
                let _ = commands.send(ScreenClientMessage::RequestKeyframe);
            },
            |message| self.control(message),
        )
        .await;
        drop(video_tx);
        let _ = worker.await;
        reason
    }

    fn control(&self, message: ScreenServerMessage) {
        match message {
            ScreenServerMessage::Hello {
                tcc,
                control_granted,
                screen_locked,
                secure_input,
                ..
            } => {
                let hello = VmHello {
                    tcc,
                    control_granted,
                    screen_locked,
                    secure_input,
                };
                self.emit(VmEvent::Hello(hello));
                self.emit(VmEvent::Status(match hello.missing_grants() {
                    Some(detail) => VmStatus::TccRequired(detail),
                    None => VmStatus::Connected,
                }));
            }
            ScreenServerMessage::Config {
                epoch,
                logical_width,
                logical_height,
                encoded_width,
                encoded_height,
                mode,
                codec,
                ..
            } => self.emit(VmEvent::Config(VmConfig {
                epoch,
                logical_width,
                logical_height,
                encoded_width,
                encoded_height,
                mode,
                codec: codec.unwrap_or_default(),
            })),
            ScreenServerMessage::Clipboard { text } => self.emit(VmEvent::Clipboard(text)),
            ScreenServerMessage::ClipboardAck => self.emit(VmEvent::ClipboardAck),
            ScreenServerMessage::Error { code, message } => {
                self.emit(VmEvent::ServerError { code, message });
            }
            ScreenServerMessage::Pong { .. } => {}
        }
    }
}

/// One video message handed from `relay_events` to [`DecodeWorker`], carrying the epoch and
/// codec of the `config` it arrived under.
#[derive(Debug)]
struct VideoPacket {
    tag: ScreenTag,
    payload: Vec<u8>,
    epoch: u64,
    codec: ScreenCodec,
}

/// Relays socket events into the decode queue and control handler until the socket or decoder
/// ends. While dropping deltas after the decode queue fills, re-requests a keyframe every
/// `retry_interval` until a keyframe arrives, including when the screen goes idle.
async fn relay_events(
    events: &mut mpsc::Receiver<ScreenClientEvent>,
    video_tx: &mpsc::Sender<VideoPacket>,
    retry_interval: Duration,
    mut on_request_keyframe: impl FnMut(),
    mut on_control: impl FnMut(ScreenServerMessage),
) -> conn_client::screen::ScreenCloseReason {
    let mut skipping_deltas = false;
    let mut retry_deadline: Option<tokio::time::Instant> = None;
    // The epoch and codec of the newest `config`: video that follows it on the socket is of it.
    let mut epoch = 0;
    let mut codec = ScreenCodec::H264;
    loop {
        let next = match retry_deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(deadline) => {
                        on_request_keyframe();
                        retry_deadline = Some(tokio::time::Instant::now() + retry_interval);
                        continue;
                    }
                    event = events.recv() => event,
                }
            }
            None => events.recv().await,
        };
        let Some(event) = next else {
            break conn_client::screen::ScreenCloseReason {
                code: None,
                reason: "the screen socket closed".to_owned(),
            };
        };
        match event {
            ScreenClientEvent::Closed(reason) => break reason,
            ScreenClientEvent::Video { tag, payload } => {
                if tag == ScreenTag::DeltaFrame && skipping_deltas {
                    continue;
                }
                if tag == ScreenTag::KeyFrame {
                    skipping_deltas = false;
                    retry_deadline = None;
                }
                let item = VideoPacket {
                    tag,
                    payload: payload.to_vec(),
                    epoch,
                    codec,
                };
                let sent = if tag == ScreenTag::DeltaFrame {
                    match video_tx.try_send(item) {
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            // The decoder fell behind: drop deltas until the next keyframe.
                            skipping_deltas = true;
                            retry_deadline = Some(tokio::time::Instant::now() + retry_interval);
                            on_request_keyframe();
                            true
                        }
                        other => other.is_ok(),
                    }
                } else {
                    // A decoder config record or keyframe is never dropped: the stream cannot
                    // recover without it.
                    video_tx.send(item).await.is_ok()
                };
                if !sent {
                    break conn_client::screen::ScreenCloseReason {
                        code: None,
                        reason: "the decoder stopped".to_owned(),
                    };
                }
            }
            ScreenClientEvent::Control(message) => {
                if let ScreenServerMessage::Config {
                    epoch: next,
                    codec: next_codec,
                    ..
                } = &message
                {
                    epoch = *next;
                    codec = next_codec.unwrap_or_default();
                }
                on_control(message);
            }
        }
    }
}

/// Parsed decoder configuration record (`avcC` or `hvcC`).
enum DecoderConfig {
    H264(AvccConfig),
    Hevc(HvccConfig),
}

impl DecoderConfig {
    fn parse(codec: ScreenCodec, payload: &[u8]) -> Option<Self> {
        match codec {
            ScreenCodec::H264 => parse_avcc_record(payload).map(Self::H264),
            ScreenCodec::Hevc => parse_hvcc_record(payload).map(Self::Hevc),
        }
    }

    const fn codec(&self) -> ScreenCodec {
        match self {
            Self::H264(_) => ScreenCodec::H264,
            Self::Hevc(_) => ScreenCodec::Hevc,
        }
    }

    const fn nal_length_size(&self) -> u8 {
        match self {
            Self::H264(cfg) => cfg.nal_length_size,
            Self::Hevc(cfg) => cfg.nal_length_size,
        }
    }

    fn build_decoder(&self) -> Option<VideoToolboxDecoder> {
        match self {
            Self::H264(cfg) => VideoToolboxDecoder::new_surface(&cfg.sps, &cfg.pps).ok(),
            Self::Hevc(cfg) => {
                VideoToolboxDecoder::new_hevc_surface(&cfg.vps, &cfg.sps, &cfg.pps).ok()
            }
        }
    }
}

/// Owns the VideoToolbox decoder for one socket, on a blocking thread. Frames stay in the
/// decoder's `IOSurface`s: the slot holds a retained buffer, never a copy.
struct DecodeWorker {
    slot: Arc<VmFrameSlot>,
    wake: mpsc::Sender<()>,
    events: mpsc::Sender<VmEvent>,
    commands: ScreenCommandSender,
    cancel: Arc<AtomicBool>,
}

impl DecodeWorker {
    fn run(self, video: &mut mpsc::Receiver<VideoPacket>) {
        let mut decoder: Option<VideoToolboxDecoder> = None;
        let mut config: Option<DecoderConfig> = None;
        let mut awaiting_keyframe = true;
        let mut last_request: Option<Instant> = None;
        let request_keyframe = |last: &mut Option<Instant>| {
            if last.is_none_or(|at| at.elapsed() >= KEYFRAME_REQUEST_GAP) {
                *last = Some(Instant::now());
                let _ = self.commands.send(ScreenClientMessage::RequestKeyframe);
            }
        };
        let mut last_record: Option<(ScreenCodec, Vec<u8>)> = None;
        while let Some(packet) = video.blocking_recv() {
            if self.cancel.load(Ordering::Acquire) {
                return;
            }
            match packet.tag {
                ScreenTag::AvcConfig => {
                    awaiting_keyframe = true;
                    // Every keyframe repeats its avcC/hvcC: keep the decoder while codec and
                    // bytes are unchanged.
                    if decoder.is_some()
                        && last_record
                            .as_ref()
                            .is_some_and(|(c, r)| *c == packet.codec && r == &packet.payload)
                    {
                        continue;
                    }
                    last_record = Some((packet.codec, packet.payload.clone()));
                    config = DecoderConfig::parse(packet.codec, &packet.payload);
                    decoder = config.as_ref().and_then(DecoderConfig::build_decoder);
                    if decoder.is_none() {
                        let _ = self.events.try_send(VmEvent::VideoIssue(
                            "The VM's video configuration could not be decoded; waiting for the next one."
                                .to_owned(),
                        ));
                    }
                }
                ScreenTag::KeyFrame | ScreenTag::DeltaFrame => {
                    let is_key = packet.tag == ScreenTag::KeyFrame;
                    if awaiting_keyframe && !is_key {
                        request_keyframe(&mut last_request);
                        continue;
                    }
                    if decoder.is_none()
                        && let Some(cfg) = config.as_ref().filter(|c| c.codec() == packet.codec)
                    {
                        decoder = cfg.build_decoder();
                    }
                    let (Some(dec), Some(cfg)) = (
                        decoder.as_mut(),
                        config.as_ref().filter(|c| c.codec() == packet.codec),
                    ) else {
                        continue;
                    };
                    let Some(sample) =
                        normalize_avcc_to_4byte_lengths(&packet.payload, cfg.nal_length_size())
                    else {
                        continue;
                    };
                    match dec.decode_avcc_surface(&sample) {
                        Ok(Some(frame)) => {
                            awaiting_keyframe = false;
                            self.slot.store(VmFrame {
                                epoch: packet.epoch,
                                frame,
                            });
                            let _ = self.wake.try_send(());
                        }
                        Ok(None) => {
                            if is_key {
                                awaiting_keyframe = false;
                            }
                        }
                        Err(error) => {
                            // Not the end of the stream: drop the session, wait for the next
                            // keyframe and ask for one. After sleep/wake this is
                            // kVTInvalidSessionErr.
                            if !error.is_recoverable() {
                                let _ = self.events.try_send(VmEvent::VideoIssue(format!(
                                    "Video decoder: {error}"
                                )));
                            }
                            decoder = None;
                            awaiting_keyframe = true;
                            request_keyframe(&mut last_request);
                        }
                    }
                }
                ScreenTag::Json => {}
            }
        }
    }
}

/// The `mods` bits of GPUI modifiers.
pub(super) fn mods_of(modifiers: &gpui_kit::Modifiers) -> u32 {
    let mut bits = 0;
    if modifiers.shift {
        bits |= mods::SHIFT;
    }
    if modifiers.control {
        bits |= mods::CONTROL;
    }
    if modifiers.alt {
        bits |= mods::OPTION;
    }
    if modifiers.platform {
        bits |= mods::COMMAND;
    }
    if modifiers.function {
        bits |= mods::FUNCTION;
    }
    bits
}

/// Keys sent by name, not as text.
fn is_named_key(key: &str) -> bool {
    matches!(
        key,
        "enter"
            | "tab"
            | "escape"
            | "backspace"
            | "delete"
            | "left"
            | "right"
            | "up"
            | "down"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "insert"
    ) || key
        .strip_prefix('f')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=20).contains(&n))
}

/// `Cmd` shortcuts forwarded while Capture shortcuts is off. Commander keeps the rest, including
/// `Cmd+Q/W/K/N/T`.
const SAFE_COMMAND_KEYS: &[&str] = &["c", "v", "x", "a", "z", "s", "f", "r", "p", "l"];
/// Named keys forwarded with `Cmd` while Capture shortcuts is off (text navigation).
const SAFE_COMMAND_NAMED: &[&str] = &["left", "right", "up", "down", "backspace", "delete"];

/// Where a key press goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum KeyRoute {
    /// Commander keeps it.
    Host,
    /// Typed text, independent of the VM's keyboard layout.
    Text(String),
    /// A named key or shortcut, down now and up on release.
    Key { key: String, mods: u32 },
    /// `Cmd+V`: the host clipboard goes over first, then the keystroke.
    Paste { mods: u32 },
}

/// Decides where a key press goes. With `capture`, every shortcut goes to the VM.
pub(super) fn route_key_down(keystroke: &Keystroke, capture: bool) -> KeyRoute {
    let m = &keystroke.modifiers;
    let key = keystroke.key.to_ascii_lowercase();
    let bits = mods_of(m);
    if m.platform {
        if key == "v" && !m.control && !m.alt {
            return KeyRoute::Paste { mods: bits };
        }
        let safe =
            SAFE_COMMAND_KEYS.contains(&key.as_str()) || SAFE_COMMAND_NAMED.contains(&key.as_str());
        return if capture || safe {
            KeyRoute::Key { key, mods: bits }
        } else {
            KeyRoute::Host
        };
    }
    if m.control || m.function || is_named_key(&key) {
        return KeyRoute::Key { key, mods: bits };
    }
    if let Some(text) = keystroke.key_char.as_deref().filter(|t| !t.is_empty()) {
        return KeyRoute::Text(text.to_owned());
    }
    if key == "space" {
        return KeyRoute::Text(" ".to_owned());
    }
    if key.chars().count() == 1 {
        return KeyRoute::Key { key, mods: bits };
    }
    KeyRoute::Host
}

/// Whether the modifiers alone are the Capture shortcuts exit chord, `Ctrl+Opt`.
pub(super) const fn is_capture_exit_chord(modifiers: &gpui_kit::Modifiers) -> bool {
    modifiers.control && modifiers.alt && !modifiers.platform && !modifiers.shift
}

/// The messages that tap `key` with a real modifier key held around it, for shortcuts the
/// host OS keeps (`Cmd+Tab`, `Cmd+Space`) and that apps only see with the modifier down.
pub(super) fn chord_messages(
    epoch: u64,
    modifier: &str,
    mod_bit: u32,
    key: &str,
) -> Vec<ScreenClientMessage> {
    let k = |phase, key: &str, mods| ScreenClientMessage::Key {
        epoch,
        phase,
        key: key.to_owned(),
        mods,
    };
    vec![
        k(KeyPhase::Down, modifier, mod_bit),
        k(KeyPhase::Down, key, mod_bit),
        k(KeyPhase::Up, key, mod_bit),
        k(KeyPhase::Up, modifier, 0),
    ]
}

/// The clipboard text to send, or why not. Empty text sends nothing.
pub(super) fn clipboard_payload(text: Option<String>) -> Result<Option<String>, String> {
    match text {
        Some(text) if text.len() > MAX_SCREEN_CLIPBOARD_BYTES => Err(format!(
            "Clipboard is over {} KiB; not sent.",
            MAX_SCREEN_CLIPBOARD_BYTES / 1024
        )),
        Some(text) if !text.is_empty() => Ok(Some(text)),
        _ => Ok(None),
    }
}

/// Keys held on the VM, so a release is only sent for a press that was.
#[derive(Debug, Default)]
pub(super) struct HeldKeys(HashSet<String>);

impl HeldKeys {
    pub(super) fn press(&mut self, key: &str) {
        self.0.insert(key.to_owned());
    }

    /// Whether `key` was held; forgets it.
    pub(super) fn release(&mut self, key: &str) -> bool {
        self.0.remove(key)
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(source: &'static str) -> Keystroke {
        Keystroke::parse(source).expect("valid keystroke")
    }

    fn with_char(source: &'static str, ch: &str) -> Keystroke {
        let mut k = ks(source);
        k.key_char = Some(ch.to_owned());
        k
    }

    #[test]
    fn routes_keys_by_capture_mode() {
        assert_eq!(
            route_key_down(&ks("cmd-q"), false),
            KeyRoute::Host,
            "Commander keeps Cmd+Q"
        );
        assert_eq!(
            route_key_down(&ks("cmd-w"), false),
            KeyRoute::Host,
            "Commander keeps Cmd+W"
        );
        assert_eq!(
            route_key_down(&ks("cmd-w"), true),
            KeyRoute::Key {
                key: "w".to_owned(),
                mods: mods::COMMAND
            },
            "capture forwards Cmd+W"
        );
        assert_eq!(
            route_key_down(&ks("cmd-c"), false),
            KeyRoute::Key {
                key: "c".to_owned(),
                mods: mods::COMMAND
            },
            "Cmd+C is safe"
        );
        assert_eq!(
            route_key_down(&ks("cmd-v"), false),
            KeyRoute::Paste {
                mods: mods::COMMAND
            },
            "Cmd+V pastes through the clipboard"
        );
        assert_eq!(
            route_key_down(&ks("ctrl-a"), false),
            KeyRoute::Key {
                key: "a".to_owned(),
                mods: mods::CONTROL
            },
            "Ctrl shortcuts go to the VM"
        );
        assert_eq!(
            route_key_down(&ks("shift-tab"), false),
            KeyRoute::Key {
                key: "tab".to_owned(),
                mods: mods::SHIFT
            },
            "named keys keep their modifiers"
        );
        assert_eq!(
            route_key_down(&ks("f12"), false),
            KeyRoute::Key {
                key: "f12".to_owned(),
                mods: 0
            },
            "function keys by name"
        );
        assert_eq!(
            route_key_down(&with_char("alt-s", "ß"), false),
            KeyRoute::Text("ß".to_owned()),
            "Option characters are text"
        );
        assert_eq!(
            route_key_down(&with_char("shift-a", "A"), false),
            KeyRoute::Text("A".to_owned()),
            "shifted characters are text"
        );
        assert_eq!(
            route_key_down(&ks("space"), false),
            KeyRoute::Text(" ".to_owned()),
            "space is text"
        );
    }

    #[test]
    fn recognises_the_exit_chord_and_builds_os_chords() {
        let mut m = gpui_kit::Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        assert!(is_capture_exit_chord(&m), "Ctrl+Opt exits capture");
        m.platform = true;
        assert!(!is_capture_exit_chord(&m), "with Cmd it is a shortcut");

        let chord = chord_messages(7, "command", mods::COMMAND, "tab");
        assert_eq!(chord.len(), 4, "modifier down, key tap, modifier up");
        assert_eq!(
            chord.last(),
            Some(&ScreenClientMessage::Key {
                epoch: 7,
                phase: KeyPhase::Up,
                key: "command".to_owned(),
                mods: 0
            }),
            "the modifier goes up last with no mods held"
        );
    }

    #[test]
    fn bounds_clipboard_text_and_backoff() {
        assert_eq!(clipboard_payload(None), Ok(None), "nothing to send");
        assert_eq!(
            clipboard_payload(Some(String::new())),
            Ok(None),
            "empty sends nothing"
        );
        assert_eq!(
            clipboard_payload(Some("hé".to_owned())),
            Ok(Some("hé".to_owned())),
            "UTF-8 text passes"
        );
        assert!(
            clipboard_payload(Some("x".repeat(MAX_SCREEN_CLIPBOARD_BYTES + 1))).is_err(),
            "over the limit is refused"
        );
        assert_eq!(backoff(1), Duration::from_secs(1), "first retry after 1 s");
        assert_eq!(backoff(4), Duration::from_secs(8), "doubles");
        assert_eq!(backoff(30), Duration::from_secs(10), "capped at 10 s");

        let mut held = HeldKeys::default();
        held.press("a");
        assert!(held.release("a"), "a held key releases");
        assert!(!held.release("a"), "only once");
    }

    #[test]
    fn a_session_without_a_trusted_environment_never_connects() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let (connection, _events) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:9/").expect("url"),
                credential: conn_client::Credential::Bearer("tok".to_owned()),
            },
            rt.handle(),
        );
        let candidate = ScreenCandidate {
            key: "env-x".to_owned(),
            label: "x".to_owned(),
            host: None,
            server_environment_id: None,
            connection: Some(connection.clone()),
            pending: None,
            current: false,
            kind: ScreenCandidateKind::Host,
        };
        assert!(
            rt.block_on(probe_candidates(vec![candidate.clone()]))
                .is_empty(),
            "no probe without an id"
        );
        let (_handle, mut receivers) = start_vm_stream(&candidate, connection);
        let last = rt.block_on(async {
            let mut last = None;
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_secs(2), receivers.events_rx.recv()).await
            {
                last = Some(event);
            }
            last
        });
        assert!(
            matches!(&last, Some(VmEvent::Status(VmStatus::Disconnected(m))) if m.contains("trusted environment")),
            "the session fails closed: {last:?}"
        );
        rt.shutdown_background();
    }

    #[test]
    fn dynamic_sizes_follow_the_viewport_within_the_served_range() {
        assert_eq!(
            dynamic_size(920.4, 1100.6),
            (920, 1100),
            "a mid-size panel maps 1:1 in points"
        );
        assert_eq!(dynamic_size(921.0, 1101.0), (920, 1100), "even points");
        assert_eq!(
            dynamic_size(200.0, 3000.0),
            (480, 1500),
            "clamped to the helper's range"
        );
        assert_eq!(
            dynamic_size(f32::NAN, f32::INFINITY),
            (480, 480),
            "a degenerate layout asks for the smallest display"
        );

        assert!(
            is_resize(None, (920, 1100)),
            "the first size is always sent"
        );
        assert!(
            !is_resize(Some((920, 1100)), (926, 1094)),
            "layout jitter below 8 pt is ignored"
        );
        assert!(
            is_resize(Some((920, 1100)), (928, 1100)),
            "8 pt on one side is a resize"
        );

        assert_eq!(
            configure_message(VmDisplayMode::Dynamic, Some((1280, 760)), true),
            Some(ScreenClientMessage::Configure {
                max_width: Some(2560),
                max_height: Some(1520),
                fps: Some(60),
                mode: Some(ScreenDisplayMode::Dynamic),
                logical_width: Some(1280),
                logical_height: Some(760),
                codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
            }),
            "Dynamic asks for the viewport at 2x, 60 fps, and advertises HEVC + H.264"
        );
        assert_eq!(
            configure_message(VmDisplayMode::Dynamic, None, true),
            None,
            "Dynamic waits for the viewport's size"
        );
        assert!(
            matches!(
                configure_message(VmDisplayMode::Fit, None, true),
                Some(ScreenClientMessage::Configure {
                    max_width: Some(2880),
                    max_height: Some(1800),
                    fps: Some(60),
                    mode: Some(ScreenDisplayMode::Fixed),
                    logical_width: None,
                    codecs: Some(ref codecs),
                    ..
                }) if codecs == &[ScreenCodec::Hevc, ScreenCodec::H264]
            ),
            "Fit asks for the fixed display at 2x, 60 fps, and advertises HEVC + H.264"
        );
        let encoding_only = Some(ScreenClientMessage::Configure {
            max_width: Some(2880),
            max_height: Some(1800),
            fps: Some(60),
            mode: None,
            logical_width: None,
            logical_height: None,
            codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
        });
        for mode in [VmDisplayMode::Dynamic, VmDisplayMode::Fit] {
            assert_eq!(
                configure_message(mode, Some((1280, 760)), false),
                encoding_only,
                "without the control lease {mode:?} leaves the display alone"
            );
        }
        assert_eq!(
            VmDisplayMode::default(),
            VmDisplayMode::Dynamic,
            "Dynamic is the default"
        );
    }

    #[test]
    fn frames_and_input_follow_the_config_epoch() {
        let config = |epoch| VmConfig {
            epoch,
            logical_width: 920,
            logical_height: 1100,
            encoded_width: 1840,
            encoded_height: 2200,
            mode: Some(ScreenDisplayMode::Dynamic),
            codec: ScreenCodec::Hevc,
        };
        assert!(
            !is_stale_frame(1, None),
            "before any config every frame is shown"
        );
        assert!(
            is_stale_frame(2, Some(&config(3))),
            "a late frame of an older layout is dropped"
        );
        assert!(
            !is_stale_frame(3, Some(&config(3))),
            "a frame of the current epoch is shown"
        );
        assert!(
            !is_stale_frame(4, Some(&config(3))),
            "a frame ahead of its config event is shown"
        );

        assert_eq!(input_epoch(None, Some(1)), None, "no config, no input");
        assert_eq!(
            input_epoch(Some(&config(3)), None),
            None,
            "no input before the first frame"
        );
        assert_eq!(
            input_epoch(Some(&config(3)), Some(2)),
            None,
            "the old layout is still on screen: input would land on the new one"
        );
        assert_eq!(
            input_epoch(Some(&config(3)), Some(4)),
            None,
            "a frame ahead of its config: wait for the config"
        );
        assert_eq!(
            input_epoch(Some(&config(3)), Some(3)),
            Some(3),
            "screen and config agree"
        );
    }

    #[test]
    fn config_aspect_and_missing_grants() {
        let config = VmConfig {
            epoch: 1,
            logical_width: 1440,
            logical_height: 900,
            encoded_width: 2880,
            encoded_height: 1800,
            mode: Some(ScreenDisplayMode::Fixed),
            codec: ScreenCodec::H264,
        };
        assert!((config.aspect() - 1.6).abs() < 1e-6, "16:10 desktop");
        let hello = VmHello {
            tcc: ScreenTccStatus {
                screen_capture: true,
                accessibility: false,
                post_events: true,
            },
            control_granted: true,
            screen_locked: false,
            secure_input: false,
        };
        assert!(
            hello
                .missing_grants()
                .is_some_and(|m| m.contains("Factory Portal")
                    && m.contains("Accessibility")
                    && !m.contains("Recording")),
            "names Factory Portal and only the missing grant"
        );
    }

    #[test]
    fn probe_candidates_maps_status_and_errors_and_omits_rejected_hosts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        enum Reply {
            Response(&'static str, &'static str),
            Hang,
        }

        async fn spawn_screen_stub(env_id: &'static str, reply: Reply) -> url::Url {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else {
                        continue;
                    };
                    if n == 0 {
                        continue;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.starts_with("get /.well-known/t3/environment") {
                        let body = format!(r#"{{"environmentId":"{env_id}"}}"#);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("get /api/screen/status") {
                        match reply {
                            Reply::Response(status, body) => {
                                let resp = format!(
                                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                            }
                            Reply::Hang => {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        }
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                }
            });
            url::Url::parse(&format!("http://{addr}/")).expect("url")
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");

        let make_candidate = |key: &str,
                              label: &str,
                              kind: ScreenCandidateKind,
                              url: Option<url::Url>|
         -> ScreenCandidate {
            let connection = url.map(|http_base_url| {
                let (conn, _events) = conn_client::Connection::start(
                    conn_client::ServerConfig {
                        http_base_url,
                        credential: conn_client::Credential::Bearer("tok".to_owned()),
                    },
                    rt.handle(),
                );
                conn
            });
            ScreenCandidate {
                key: key.to_owned(),
                label: label.to_owned(),
                host: Some("studio".to_owned()),
                server_environment_id: Some(key.to_owned()),
                connection,
                pending: None,
                current: false,
                kind,
            }
        };

        let entries = rt.block_on(async {
            let usable_url = spawn_screen_stub(
                "env-usable",
                Reply::Response(
                    "200 OK",
                    r#"{"available":true,"enabled":true,"socketPresent":true,"protocolVersion":1}"#,
                ),
            )
            .await;
            let not_found_inst_url =
                spawn_screen_stub("env-404", Reply::Response("404 Not Found", "{}")).await;
            let not_found_host_url =
                spawn_screen_stub("env-host-404", Reply::Response("404 Not Found", "{}")).await;
            let unauth_url =
                spawn_screen_stub("env-401", Reply::Response("401 Unauthorized", "{}")).await;
            let disabled_url = spawn_screen_stub(
                "env-off",
                Reply::Response(
                    "200 OK",
                    r#"{"available":true,"enabled":false,"socketPresent":false}"#,
                ),
            )
            .await;
            let timeout_url = spawn_screen_stub("env-timeout", Reply::Hang).await;

            probe_candidates(vec![
                make_candidate(
                    "env-usable",
                    "mac-ready",
                    ScreenCandidateKind::Instance,
                    Some(usable_url),
                ),
                make_candidate(
                    "env-404",
                    "mac-404",
                    ScreenCandidateKind::Instance,
                    Some(not_found_inst_url),
                ),
                make_candidate(
                    "env-host-404",
                    "nick",
                    ScreenCandidateKind::Host,
                    Some(not_found_host_url),
                ),
                make_candidate(
                    "env-401",
                    "mac-401",
                    ScreenCandidateKind::Instance,
                    Some(unauth_url),
                ),
                make_candidate(
                    "env-off",
                    "mac-off",
                    ScreenCandidateKind::Instance,
                    Some(disabled_url),
                ),
                make_candidate(
                    "env-timeout",
                    "mac-timeout",
                    ScreenCandidateKind::Instance,
                    Some(timeout_url),
                ),
                make_candidate(
                    "env-connecting",
                    "mac-connecting",
                    ScreenCandidateKind::Instance,
                    None,
                ),
                ScreenCandidate {
                    pending: Some("Certificate mismatch".to_owned()),
                    ..make_candidate(
                        "env-cert-mismatch",
                        "mac-cert-mismatch",
                        ScreenCandidateKind::Instance,
                        None,
                    )
                },
            ])
            .await
        });

        let by_key: std::collections::HashMap<&str, &VmProbeOutcome> = entries
            .iter()
            .map(|e| (e.candidate.key.as_str(), &e.outcome))
            .collect();

        assert!(
            !by_key.contains_key("env-host-404"),
            "rejected host nodes must not clutter the list: {by_key:?}"
        );
        assert!(
            matches!(by_key.get("env-usable"), Some(VmProbeOutcome::Usable(s)) if s.is_usable()),
            "usable candidate stays usable: {by_key:?}"
        );
        assert_eq!(
            by_key.get("env-404").and_then(|o| o.reason_label()),
            Some("No screen view")
        );
        assert_eq!(
            by_key.get("env-401").and_then(|o| o.reason_label()),
            Some("Not authorized")
        );
        assert_eq!(
            by_key.get("env-off").and_then(|o| o.reason_label()),
            Some("Screen sharing off")
        );
        assert_eq!(
            by_key.get("env-timeout").and_then(|o| o.reason_label()),
            Some("Timed out")
        );
        assert_eq!(
            by_key.get("env-connecting").and_then(|o| o.reason_label()),
            Some("Connecting…")
        );
        assert_eq!(
            by_key.get("env-cert-mismatch"),
            Some(&&VmProbeOutcome::Rejected(
                "Certificate mismatch".to_owned()
            ))
        );
        assert_eq!(
            by_key
                .get("env-cert-mismatch")
                .and_then(|o| o.reason_label()),
            Some("Certificate mismatch")
        );
        assert_eq!(
            entries.first().map(|e| e.candidate.key.as_str()),
            Some("env-usable"),
            "usable candidates sort first"
        );
        rt.shutdown_background();
    }

    #[test]
    fn skipping_deltas_retries_keyframe_requests_until_idr_even_when_idle() {
        use std::sync::atomic::AtomicUsize;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            // Paused: the clock only moves when the runtime is idle, so the retry count does not
            // depend on how busy the machine is.
            .start_paused(true)
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, mut video_rx) = mpsc::channel(1);
            let requests = Arc::new(AtomicUsize::new(0));
            let requests_clone = Arc::clone(&requests);

            let task = tokio::spawn(async move {
                relay_events(
                    &mut events_rx,
                    &video_tx,
                    Duration::from_millis(30),
                    || {
                        requests_clone.fetch_add(1, Ordering::AcqRel);
                    },
                    |_| {},
                )
                .await
            });

            // Fill the 1-slot decode queue, then overflow it with a second delta.
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::DeltaFrame,
                    payload: vec![1].into(),
                })
                .await
                .expect("send first delta");
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::DeltaFrame,
                    payload: vec![2].into(),
                })
                .await
                .expect("send overflow delta");

            // Even with no further events arriving (idle screen), retries keep firing.
            tokio::time::sleep(Duration::from_millis(110)).await;
            let before_idr = requests.load(Ordering::Acquire);
            assert!(
                before_idr >= 3,
                "expected initial request plus >=2 retries while idle, got {before_idr}"
            );

            // Drain the queued delta and deliver an IDR: skipping clears and retries stop.
            let _ = video_rx.recv().await.expect("first delta");
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::KeyFrame,
                    payload: vec![9].into(),
                })
                .await
                .expect("send idr");
            let packet = video_rx.recv().await.expect("idr forwarded");
            assert_eq!(packet.tag, ScreenTag::KeyFrame);

            let after_idr = requests.load(Ordering::Acquire);
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(
                requests.load(Ordering::Acquire),
                after_idr,
                "retries must stop once the IDR arrives"
            );

            // Subsequent delta flows through normally again.
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::DeltaFrame,
                    payload: vec![3].into(),
                })
                .await
                .expect("send post-idr delta");
            let packet = video_rx.recv().await.expect("delta after idr");
            assert_eq!(packet.tag, ScreenTag::DeltaFrame);
            assert_eq!(packet.payload, vec![3]);

            drop(events_tx);
            let _ = task.await;
        });
    }

    #[test]
    fn relay_events_tracks_codec_from_config_and_defaults_absent_to_h264() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, mut video_rx) = mpsc::channel(8);
            let task = tokio::spawn(async move {
                relay_events(
                    &mut events_rx,
                    &video_tx,
                    Duration::from_secs(1),
                    || {},
                    |_| {},
                )
                .await
            });

            // Old helper omits `codec`: video arrives tagged as H.264.
            events_tx
                .send(ScreenClientEvent::Control(ScreenServerMessage::Config {
                    epoch: 1,
                    display_id: 1,
                    logical_width: 1440,
                    logical_height: 900,
                    encoded_width: 2880,
                    encoded_height: 1800,
                    scale: 2.0,
                    mode: None,
                    codec: None,
                }))
                .await
                .expect("send h264 config");
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::AvcConfig,
                    payload: vec![1, 2].into(),
                })
                .await
                .expect("send avcc");

            // New helper negotiates HEVC: subsequent video carries ScreenCodec::Hevc.
            events_tx
                .send(ScreenClientEvent::Control(ScreenServerMessage::Config {
                    epoch: 2,
                    display_id: 1,
                    logical_width: 1440,
                    logical_height: 900,
                    encoded_width: 2880,
                    encoded_height: 1800,
                    scale: 2.0,
                    mode: Some(ScreenDisplayMode::Fixed),
                    codec: Some(ScreenCodec::Hevc),
                }))
                .await
                .expect("send hevc config");
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::AvcConfig,
                    payload: vec![3, 4].into(),
                })
                .await
                .expect("send hvcc");

            let first = video_rx.recv().await.expect("first packet");
            assert_eq!(first.epoch, 1);
            assert_eq!(first.codec, ScreenCodec::H264);

            let second = video_rx.recv().await.expect("second packet");
            assert_eq!(second.epoch, 2);
            assert_eq!(second.codec, ScreenCodec::Hevc);

            drop(events_tx);
            let _ = task.await;
        });
    }
}
