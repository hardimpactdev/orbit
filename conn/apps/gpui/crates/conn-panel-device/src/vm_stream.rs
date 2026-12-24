//! Each Hub connection verifies the VM or node identity before sending a fresh token.
//!
//! The zero-copy decoder in `conn-video` produces `420f` `IOSurface` frames. A recoverable
//! decode error resets the decoder and requests a keyframe. Only deltas are dropped under
//! load. Each [`VmFrame`] carries its configuration epoch so input waits for a matching frame.
//! Dynamic mode resizes the display to the viewport. Fit keeps the Mac's display size.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use conn_client::device_hub::{
    AvccConfig, HvccConfig, normalize_avcc_to_4byte_lengths, parse_avcc_record, parse_hvcc_record,
};
use conn_client::screen::{
    CLOSE_HELPER_GONE, CLOSE_REPLACED, CLOSE_REVOKED, CLOSE_SCREEN_DISABLED, CLOSE_TOO_SLOW,
    MAX_SCREEN_CLIPBOARD_BYTES, ScreenClientError, ScreenClientEvent, ScreenClientMessage,
    ScreenCloseReason, ScreenCodec, ScreenCommandSender, ScreenDisplayMode, ScreenServerMessage,
    ScreenTag, ScreenTccStatus, connect_node_screen, connect_screen, mods,
};
use conn_orbit::{
    OrbitFleetClient,
    fleet::{OrbitFleetNode, RemoteControlError},
};
use conn_video::{SurfaceFrame, VideoToolboxDecoder};
use gpui_kit::Keystroke;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

use super::vm_stream_stats::{FrameStamp, VmStreamSample};

/// The `log` target of Commander's screen session events (connect, close, refusal, UDP
/// fallback), which go to `handover.log` beside `vm_stream_stats`. Lines carry fixed labels and
/// numbers only, never error text, keys, typed text or clipboard contents.
pub(super) const DIAGNOSTICS: &str = "conn::vm_stream";

/// One diagnostic line under [`DIAGNOSTICS`].
pub(super) fn diagnostic(line: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    if let Ok(mut lines) = tests::DIAGNOSTICS_SEEN.lock() {
        lines.push(line.to_string());
    }
    log::info!(target: DIAGNOSTICS, "vm_stream {line}");
}

/// One opened socket's `event=closed`, recorded exactly once: by [`Self::closed`] when the
/// socket ends by itself, or on drop when [`VmStreamHandle::stop`] aborts the session task
/// (Disconnect, another target, a hidden viewer) as `reason=stopped`.
struct OpenSocket {
    target: String,
    opened: Instant,
    recorded: bool,
}

impl OpenSocket {
    fn new(target: &str) -> Self {
        Self {
            target: target.to_owned(),
            opened: Instant::now(),
            recorded: false,
        }
    }

    fn record(&mut self, code: Option<u16>, reason: &str, next: &str) {
        if std::mem::replace(&mut self.recorded, true) {
            return;
        }
        diagnostic(format_args!(
            "event=closed target={} code={} reason={reason} open_ms={} next={next}",
            self.target,
            code.map_or_else(|| "none".to_owned(), |code| code.to_string()),
            self.opened.elapsed().as_millis(),
        ));
    }

    fn closed(mut self, reason: &ScreenCloseReason, next: &str) {
        self.record(reason.code, &close_label(reason), next);
    }
}

impl Drop for OpenSocket {
    fn drop(&mut self) {
        self.record(None, "stopped", "stop");
    }
}

/// Access units waiting for the decoder before deltas are dropped.
const DECODE_QUEUE: usize = 8;
/// Status and control events waiting for the panel.
const EVENT_QUEUE: usize = 64;
/// How often Commander re-sends `request_keyframe` while video waits for an IDR.
const SKIPPING_KEYFRAME_RETRY: Duration = Duration::from_secs(1);
/// The longest wait between two reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// How long a socket must have stayed open for its codeless close to reconnect at once. A
/// socket that drops sooner (a flapping network, a restarting service) backs off instead.
pub(super) const STABLE_SESSION: Duration = Duration::from_secs(10);
/// The stream size Fit asks a VM for, in pixels: its 1440×900 pt display at 2×.
pub(super) const FIT_RETINA_SIZE: (u32, u32) = (2880, 1800);
/// The stream size Fit asks a host Mac for, in pixels: the helper's own bound. The helper
/// keeps within the display's pixels and the codec's level, so a 6K or 5K display streams
/// at its full resolution.
pub(super) const HOST_FIT_SIZE: (u32, u32) = (6144, 5120);
/// How long a hidden viewer keeps its session parked before it disconnects.
pub(super) const PARK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Why a parked session ended without a terminal close: it does not reconnect while hidden.
pub(super) const PARKED_CLOSE: &str = "The connection closed while the screen was hidden.";
/// How long a socket may go after `hello` without presenting a frame before it reconnects.
pub(super) const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Why a socket ended that presented no frame within [`FIRST_FRAME_TIMEOUT`] of `hello`.
pub(super) const FIRST_FRAME_FAILED: &str = "no video within 5 s of hello";
/// Target frame rate Commander requests from the screen helper.
pub(super) const TARGET_FPS: u32 = 60;
/// Video codecs Commander advertises in `configure`, in preference order.
pub(super) const SUPPORTED_CODECS: &[ScreenCodec] = &[ScreenCodec::Hevc, ScreenCodec::H264];
/// The display widths Dynamic asks for, in points: up to a 6K Pro Display XDR panel in
/// landscape (3008×1692 pt). The helper clamps to the same range (`VirtualDisplayController`
/// in `apps/remote-control/macos`), where its virtual display settles at 2× on macOS 27.
pub(super) const DYNAMIC_WIDTH: std::ops::RangeInclusive<u32> = 480..=3072;
/// The display heights Dynamic asks for, in points: up to a Studio Display panel in portrait
/// (1440×2560 pt).
pub(super) const DYNAMIC_HEIGHT: std::ops::RangeInclusive<u32> = 480..=2560;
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
/// Fit asks for the fixed display at 2×, a VM's at 2880×1800 and a `host` Mac's at its
/// own resolution. Dynamic without a viewport yet sends nothing.
///
/// Only the controller may change the Mac's display (the server drops it from anyone else),
/// so without `control` this asks only for Fit's 2× encoding and leaves the display alone.
pub(super) fn configure_message(
    mode: VmDisplayMode,
    viewport: Option<(u32, u32)>,
    host: bool,
) -> Option<ScreenClientMessage> {
    let fit = if host { HOST_FIT_SIZE } else { FIT_RETINA_SIZE };
    let codecs = Some(SUPPORTED_CODECS.to_vec());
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
            max_width: Some(fit.0),
            max_height: Some(fit.1),
            fps: Some(TARGET_FPS),
            mode: Some(ScreenDisplayMode::Fixed),
            logical_width: None,
            logical_height: None,
            codecs,
        }),
    }
}

/// A running Mac VM that the Hub reports ready for Remote Control.
#[derive(Clone, Debug)]
pub struct ScreenCandidate {
    pub instance_id: i64,
    pub label: String,
    pub host: Option<String>,
    pub current: bool,
    pub hub: OrbitFleetClient,
    pub runtime: tokio::runtime::Handle,
}

/// A VM or host Mac ready for Remote Control through the Hub.
#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Instance(ScreenCandidate),
    Node {
        name: String,
        current: bool,
        hub: OrbitFleetClient,
        runtime: tokio::runtime::Handle,
    },
}

impl From<ScreenCandidate> for ScreenTarget {
    fn from(vm: ScreenCandidate) -> Self {
        Self::Instance(vm)
    }
}

impl ScreenTarget {
    /// Build a direct host row from the Hub registry, independent of held connections.
    #[must_use]
    pub fn hub_host(
        node: &OrbitFleetNode,
        current_node: Option<&str>,
        hub: &OrbitFleetClient,
        runtime: &tokio::runtime::Handle,
    ) -> Option<Self> {
        (node.online
            && node
                .platform
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("macos"))
            && node.remote_control_enabled
            && node.remote_control.as_deref() == Some("ready"))
        .then(|| Self::Node {
            name: node.name.clone(),
            current: current_node == Some(node.name.as_str()),
            hub: hub.clone(),
            runtime: runtime.clone(),
        })
    }

    /// Whether this is a host Mac rather than a VM.
    pub(super) const fn is_host(&self) -> bool {
        matches!(self, Self::Node { .. })
    }

    pub(super) fn key(&self) -> String {
        match self {
            Self::Instance(vm) => vm.instance_id.to_string(),
            Self::Node { name, .. } => format!("node:{name}"),
        }
    }

    /// The `target` field of diagnostics and `vm_stream_stats`: `instance:<id>` or
    /// `node:<name>`, never the user's label.
    pub(super) fn log_label(&self) -> String {
        match self {
            Self::Instance(vm) => format!("instance:{}", vm.instance_id),
            Self::Node { name, .. } => format!("node:{name}"),
        }
    }

    pub(super) fn label(&self) -> &str {
        match self {
            Self::Instance(vm) => &vm.label,
            Self::Node { name, .. } => name,
        }
    }

    pub(super) fn current(&self) -> bool {
        match self {
            Self::Instance(vm) => vm.current,
            Self::Node { current, .. } => *current,
        }
    }

    pub(super) fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Instance(a), Self::Instance(b)) => a.instance_id == b.instance_id,
            (Self::Node { name: a, .. }, Self::Node { name: b, .. }) => a == b,
            _ => false,
        }
    }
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
    pub(super) surface: SurfaceFrame,
    pub(super) stamp: FrameStamp,
    /// [`Park::generation`] when its video was relayed: a frame of an older socket, or of
    /// before the newest resume, is not shown and lets no input through.
    pub(super) generation: u64,
    /// Set when the panel paints a frame of this frame's socket.
    pub(super) presented: Presented,
}

/// One socket's "a frame of mine reached the screen", set only by the panel's paint. A frame
/// that is decoded but dropped as stale, or never painted, leaves it unset.
#[derive(Clone, Debug, Default)]
pub(super) struct Presented(Arc<AtomicBool>);

impl Presented {
    pub(super) fn mark(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Default)]
struct SlotState {
    // The slot outlives individual decoders across socket reconnects.
    sequence: u64,
    newest: Option<VmFrame>,
}

/// The newest decoded frame. Storing replaces a frame the panel has not taken, so a slow
/// panel drops stale frames (their buffers go back to the decoder's pool) instead of queueing.
#[derive(Debug, Default)]
pub(super) struct VmFrameSlot(Mutex<SlotState>);

impl VmFrameSlot {
    fn store(
        &self,
        (epoch, generation): (u64, u64),
        surface: SurfaceFrame,
        decode: Duration,
        presented: &Presented,
    ) {
        if let Ok(mut slot) = self.0.lock() {
            slot.sequence += 1;
            slot.newest = Some(VmFrame {
                epoch,
                generation,
                surface,
                presented: presented.clone(),
                stamp: FrameStamp {
                    sequence: slot.sequence,
                    decoded_at: Instant::now(),
                    decode,
                },
            });
        }
    }

    /// Takes the newest frame, leaving the slot empty.
    pub(super) fn take(&self) -> Option<VmFrame> {
        self.0.lock().ok().and_then(|mut slot| slot.newest.take())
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
    pub(super) screen_locked: bool,
    pub(super) secure_input: bool,
    /// The helper replays `raw_key`, complete scroll events and the back and forward buttons.
    pub(super) raw_input: bool,
    /// The helper honours `pause` and `resume`; one that predates them gets neither.
    pub(super) pause: bool,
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
                "Grant Remote Control {} in the VM's System Settings › Privacy & Security.",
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

/// What the session tells the panel's stats besides frames, shared across threads.
#[derive(Debug)]
pub(super) struct VmStreamProbe {
    /// The newest ping round trip on this socket, [`Self::NO_RTT`] before the first `pong`.
    rtt_ms: AtomicU64,
    /// The relay drops deltas until a keyframe arrives.
    skipping_deltas: AtomicBool,
    /// The decoder lost its session or got a delta without a keyframe and asked for one.
    decoder_recovering: AtomicBool,
    /// Wakes the relay when the decoder starts waiting for a keyframe, so its retries run on
    /// the relay's bounded timer.
    decoder_waits: Notify,
}

impl Default for VmStreamProbe {
    fn default() -> Self {
        Self {
            rtt_ms: AtomicU64::new(Self::NO_RTT),
            skipping_deltas: AtomicBool::new(false),
            decoder_recovering: AtomicBool::new(false),
            decoder_waits: Notify::new(),
        }
    }
}

impl VmStreamProbe {
    const NO_RTT: u64 = u64::MAX;

    /// A new socket starts with no round trip and nothing to recover.
    fn reset(&self) {
        self.rtt_ms.store(Self::NO_RTT, Ordering::Relaxed);
        self.skipping_deltas.store(false, Ordering::Relaxed);
        self.decoder_recovering.store(false, Ordering::Relaxed);
    }

    /// A `pong` echoing the Unix milliseconds `ts` of Commander's `ping` arrived at `now_ms`.
    /// A `pong` without `ts`, or from a clock that went back, is no sample.
    pub(super) fn pong(&self, ts: Option<u64>, now_ms: u64) {
        if let Some(rtt) = ts.and_then(|ts| now_ms.checked_sub(ts)) {
            self.rtt_ms.store(rtt, Ordering::Relaxed);
        }
    }

    pub(super) fn rtt_ms(&self) -> Option<u64> {
        Some(self.rtt_ms.load(Ordering::Relaxed)).filter(|&rtt| rtt != Self::NO_RTT)
    }

    pub(super) fn recovering(&self) -> bool {
        self.skipping_deltas.load(Ordering::Relaxed)
            || self.decoder_recovering.load(Ordering::Relaxed)
    }
}

/// Whether a hidden viewer parked its session, shared by the panel's handle and the relay.
///
/// Parked, the relay keeps reading the socket, so pings, pongs and UDP reports go on and
/// in-flight frames are acknowledged, but it hands no video to the decoder and nothing
/// watches for video: no keyframe retries, no first-frame deadline. A parked socket that
/// closes ends the session; it never reconnects in the background. Resuming drops deltas until
/// a keyframe. Video carries the [`Self::generation`] it was relayed in, which each new socket
/// and each resume start afresh, so the panel tells the picture of now from an older one.
#[derive(Debug, Default)]
pub(super) struct Park {
    parked: AtomicBool,
    generation: AtomicU64,
    changed: Notify,
}

impl Park {
    pub(super) fn is_parked(&self) -> bool {
        self.parked.load(Ordering::Acquire)
    }

    /// Bumped by every socket the session opens and every resume from a park.
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// A new socket: what an older one relayed is no picture of its desktop.
    fn new_socket(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn set(&self, parked: bool) {
        if self.parked.swap(parked, Ordering::AcqRel) != parked {
            if !parked {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            self.changed.notify_one();
        }
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

/// A running session. Dropping it releases every key and closes the socket.
pub(super) struct VmStreamHandle {
    pub(super) key: String,
    /// The `target` of diagnostics.
    log_label: String,
    probe: Arc<VmStreamProbe>,
    park: Arc<Park>,
    commands: Arc<Mutex<Option<ScreenCommandSender>>>,
    cancel: Arc<AtomicBool>,
    wake: Arc<Notify>,
    abort: AbortHandle,
    #[cfg(test)]
    pub(super) sent: Option<std::rc::Rc<std::cell::RefCell<Vec<ScreenClientMessage>>>>,
}

impl std::fmt::Debug for VmStreamHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmStreamHandle")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl VmStreamHandle {
    pub(super) fn take_transport_stats(&self) -> conn_client::screen::ScreenTransportStats {
        self.commands
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(ScreenCommandSender::take_transport_stats))
            .unwrap_or_default()
    }

    /// The interval's transport counters, the newest round trip and whether it recovers.
    pub(super) fn take_sample(&self) -> VmStreamSample {
        let transport = self.take_transport_stats();
        if let Some(reason) = transport.udp_fallback_reason {
            diagnostic(format_args!(
                "event=udp_fallback target={} reason={reason}",
                self.log_label
            ));
        }
        VmStreamSample {
            transport,
            rtt_ms: self.probe.rtt_ms(),
            // The socket's own keyframe wait or the relay's and decoder's.
            recovering: transport.recovering || self.probe.recovering(),
        }
    }

    /// Sends `message` on the live socket. False while reconnecting or when the queue is full.
    pub(super) fn send(&self, message: ScreenClientMessage) -> bool {
        self.commands
            .lock()
            .is_ok_and(|slot| self.send_on(slot.as_ref(), message))
    }

    fn send_on(&self, tx: Option<&ScreenCommandSender>, message: ScreenClientMessage) -> bool {
        #[cfg(test)]
        if let Some(sent) = &self.sent {
            sent.borrow_mut().push(message);
            return true;
        }
        tx.is_some_and(|tx| tx.send(message).is_ok())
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

    /// The `target` of diagnostics: `instance:<id>` or `node:<name>`.
    pub(super) fn log_label(&self) -> &str {
        &self.log_label
    }

    /// Parks the session: video stops reaching the decoder and a close ends it for good.
    pub(super) fn park(&self) {
        self.park.set(true);
    }

    /// Resumes a parked session: deltas are dropped until the next keyframe.
    pub(super) fn resume(&self) {
        self.park.set(false);
    }

    pub(super) fn is_parked(&self) -> bool {
        self.park.is_parked()
    }

    /// [`Park::generation`]: a frame of an older one is of another socket, or of before the
    /// newest resume.
    pub(super) fn generation(&self) -> u64 {
        self.park.generation()
    }

    /// What a reconnect does to the generation, for tests that run no session.
    #[cfg(test)]
    pub(super) fn new_socket_for_test(&self) {
        self.park.new_socket();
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
        if let Ok(mut slot) = self.commands.lock() {
            let tx = slot.take();
            let released = self.send_on(tx.as_ref(), ScreenClientMessage::ReleaseAll);
            if let Some(tx) = tx {
                if released {
                    tx.close();
                } else {
                    tx.abort();
                }
            }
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

/// Starts the screen session on the app runtime.
pub(super) fn start_vm_stream(
    candidate: &(impl Clone + Into<ScreenTarget>),
) -> (VmStreamHandle, VmStreamReceivers) {
    let target: ScreenTarget = candidate.clone().into();
    let key = target.key();
    let log_label = target.log_label();
    let probe = Arc::new(VmStreamProbe::default());
    let park = Arc::new(Park::default());
    let runtime = match &target {
        ScreenTarget::Instance(vm) => vm.runtime.clone(),
        ScreenTarget::Node { runtime, .. } => runtime.clone(),
    };
    let surface_slot = Arc::new(VmFrameSlot::default());
    let (frame_wake_tx, frame_wake_rx) = mpsc::channel(1);
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let commands = Arc::new(Mutex::new(None));
    let cancel = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Notify::new());
    let session = Session {
        target,
        log_label: log_label.clone(),
        probe: Arc::clone(&probe),
        park: Arc::clone(&park),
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
            key,
            log_label,
            probe,
            park,
            commands,
            cancel,
            wake,
            abort: task.abort_handle(),
            #[cfg(test)]
            sent: None,
        },
        VmStreamReceivers {
            surface_slot,
            frame_wake_rx,
            events_rx,
        },
    )
}

struct Session {
    target: ScreenTarget,
    log_label: String,
    probe: Arc<VmStreamProbe>,
    park: Arc<Park>,
    commands: Arc<Mutex<Option<ScreenCommandSender>>>,
    cancel: Arc<AtomicBool>,
    wake: Arc<Notify>,
    surface_slot: Arc<VmFrameSlot>,
    frame_wake_tx: mpsc::Sender<()>,
    events_tx: mpsc::Sender<VmEvent>,
}

/// Why a connection attempt failed: whether to try again, what the panel shows and the fixed
/// label diagnostics log.
struct ConnectFailure {
    retry: bool,
    detail: String,
    label: String,
}

impl From<RemoteControlError> for ConnectFailure {
    fn from(error: RemoteControlError) -> Self {
        Self {
            retry: error.is_retryable(),
            detail: error.to_string(),
            label: error.label(),
        }
    }
}

impl From<ScreenClientError> for ConnectFailure {
    fn from(error: ScreenClientError) -> Self {
        let (retry, label) = match &error {
            ScreenClientError::Timeout => (true, "screen_timeout".to_owned()),
            ScreenClientError::Connection(_) => (true, "screen_connection_failed".to_owned()),
            ScreenClientError::Http(status) => (true, format!("screen_http_{status}")),
            ScreenClientError::Unauthorized => (false, "screen_unauthorized".to_owned()),
            ScreenClientError::Unavailable => (false, "screen_unavailable".to_owned()),
            ScreenClientError::InstanceMismatch { .. } => (false, "instance_mismatch".to_owned()),
            ScreenClientError::InvalidDescriptor => (false, "invalid_descriptor".to_owned()),
            ScreenClientError::InvalidUrl(_) => (false, "invalid_url".to_owned()),
        };
        Self {
            retry,
            detail: error.to_string(),
            label,
        }
    }
}

/// A fixed label for how a socket closed: the service's close codes by name, other codes by
/// number, and `local` when Commander ended it (a quiet socket, a decoder stop, a transport
/// error). The close reason text is never logged.
pub(super) fn close_label(reason: &ScreenCloseReason) -> String {
    match reason.code {
        None => "local".to_owned(),
        Some(1000) => "normal".to_owned(),
        Some(CLOSE_TOO_SLOW) => "too_slow".to_owned(),
        Some(CLOSE_HELPER_GONE) => "helper_gone".to_owned(),
        Some(CLOSE_REVOKED) => "revoked".to_owned(),
        Some(CLOSE_SCREEN_DISABLED) => "screen_disabled".to_owned(),
        Some(CLOSE_REPLACED) => "replaced".to_owned(),
        Some(code) => format!("code_{code}"),
    }
}

/// A server `error` code as a log token: the service's codes are snake_case words; anything
/// else is reduced to `other`.
pub(super) fn error_code_label(code: &str) -> &str {
    let token = code.len() <= 64
        && !code.is_empty()
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.');
    if token { code } else { "other" }
}

/// The attempt after a socket that was open for `lived` closed with `code`; 0 reconnects at
/// once. A codeless close (a transport failure) of a stable socket reconnects at once; one of
/// a short-lived socket keeps backing off from `attempt`, so a flapping connection cannot ask
/// the Hub for a grant in a loop. A helper restart or another explicit close waits one step.
pub(super) fn next_attempt(attempt: u32, code: Option<u16>, lived: Duration) -> u32 {
    match code {
        None if lived >= STABLE_SESSION => 0,
        None => attempt.saturating_add(1),
        Some(_) => 1,
    }
}

/// The wait before reconnect attempt `attempt` (1-based): 1, 2, 4, 8, then 10 s.
pub(super) fn backoff(attempt: u32) -> Duration {
    let doublings = attempt.saturating_sub(1).min(4);
    Duration::from_secs(1 << doublings).min(MAX_BACKOFF)
}

impl Session {
    /// Status and control events reach the panel in order, waiting for room: dropping a
    /// `connecting`, `hello` or `config` would leave the panel on a stale state or epoch.
    async fn emit(&self, event: VmEvent) {
        let _ = self.events_tx.send(event).await;
    }

    async fn connect(&self) -> Result<conn_client::screen::ScreenSession, ConnectFailure> {
        match &self.target {
            ScreenTarget::Instance(vm) => {
                let grant = vm.hub.remote_control_token(vm.instance_id).await?;
                Ok(connect_screen(&grant.url, &grant.token, vm.instance_id).await?)
            }
            ScreenTarget::Node { name, hub, .. } => {
                let grant = hub.node_remote_control_token(name).await?;
                Ok(connect_node_screen(&grant.url, &grant.token, name).await?)
            }
        }
    }

    async fn disconnected(&self, detail: String) {
        // A terminal message must reach the viewer even if the status queue is full.
        let _ = self
            .events_tx
            .send(VmEvent::Status(VmStatus::Disconnected(detail)))
            .await;
    }

    async fn run(self) {
        let mut attempt: u32 = 0;
        let target = self.log_label.clone();
        while !self.cancel.load(Ordering::Acquire) {
            self.emit(VmEvent::Status(VmStatus::Connecting(
                (attempt > 0).then(|| format!("retry {attempt}")),
            )))
            .await;
            let started = Instant::now();
            match self.connect().await {
                Ok(session) => {
                    diagnostic(format_args!(
                        "event=connected target={target} attempt={attempt} connect_ms={}",
                        started.elapsed().as_millis()
                    ));
                    let open = OpenSocket::new(&target);
                    if let Ok(mut slot) = self.commands.lock() {
                        // stop() can race the handshake and find no sender to close.
                        if self.cancel.load(Ordering::Acquire) {
                            session.commands.abort();
                            return;
                        }
                        *slot = Some(session.commands.clone());
                    }
                    let reason = self.pump(session.events, session.commands).await;
                    let lived = open.opened.elapsed();
                    if let Ok(mut slot) = self.commands.lock() {
                        *slot = None;
                    }
                    let cancelled = self.cancel.load(Ordering::Acquire);
                    // A hidden viewer never reconnects or takes the screen back by itself.
                    let parked = self.park.is_parked();
                    let next = if cancelled {
                        "stop"
                    } else if parked || reason.terminal_message().is_some() {
                        "end"
                    } else {
                        "reconnect"
                    };
                    open.closed(&reason, next);
                    if cancelled {
                        return;
                    }
                    if let Some(message) = reason.terminal_message() {
                        self.disconnected(message.to_owned()).await;
                        return;
                    }
                    if parked {
                        self.disconnected(PARKED_CLOSE.to_owned()).await;
                        return;
                    }
                    match next_attempt(attempt, reason.code, lived) {
                        // One new grant both rechecks access and authorizes the next socket.
                        0 => {
                            attempt = 0;
                            continue;
                        }
                        next => attempt = next,
                    }
                    self.emit(VmEvent::Status(VmStatus::Connecting(Some(
                        "reconnecting".into(),
                    ))))
                    .await;
                }
                Err(failure) => {
                    diagnostic(format_args!(
                        "event=refused target={target} reason={} retry={} attempt={attempt} connect_ms={}",
                        failure.label,
                        failure.retry,
                        started.elapsed().as_millis()
                    ));
                    if !failure.retry {
                        self.disconnected(failure.detail).await;
                        return;
                    }
                    attempt = attempt.saturating_add(1);
                    self.emit(VmEvent::Status(VmStatus::Connecting(Some(failure.detail))))
                        .await;
                }
            }
            tokio::select! {
                () = tokio::time::sleep(backoff(attempt)) => {}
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
        // A frame left from the previous socket belongs to another epoch numbering, and so
        // does every frame it relayed: this socket's video starts a generation of its own.
        let _ = self.surface_slot.take();
        self.park.new_socket();
        self.probe.reset();
        let presented = Presented::default();
        let (video_tx, mut video_rx) = mpsc::channel::<VideoPacket>(DECODE_QUEUE);
        let decoder = DecodeWorker {
            slot: Arc::clone(&self.surface_slot),
            wake: self.frame_wake_tx.clone(),
            events: self.events_tx.clone(),
            commands: commands.clone(),
            cancel: Arc::clone(&self.cancel),
            probe: Arc::clone(&self.probe),
            presented: presented.clone(),
        };
        let worker = tokio::task::spawn_blocking(move || decoder.run(&mut video_rx));
        let reason = relay_events(
            &mut events,
            &video_tx,
            Watch {
                retry_interval: SKIPPING_KEYFRAME_RETRY,
                first_frame: FIRST_FRAME_TIMEOUT,
                skipping: &self.probe.skipping_deltas,
                decoder_recovering: &self.probe.decoder_recovering,
                decoder_waits: &self.probe.decoder_waits,
                presented: &presented,
                panel: &self.events_tx,
                park: &self.park,
            },
            || {
                let _ = commands.send(ScreenClientMessage::RequestKeyframe);
            },
            |message| self.control(message),
        )
        .await;
        // A local end (no video in time, unanswered keyframes, the decoder gone) leaves the
        // socket itself open: close it, so the old session cannot hold the helper while the next
        // one connects. After the socket ended by itself this does nothing.
        commands.abort();
        drop(video_tx);
        let _ = worker.await;
        reason
    }

    /// The panel events for one helper message, in order. A `pong` updates the probe alone.
    fn control(&self, message: ScreenServerMessage) -> Vec<VmEvent> {
        match message {
            // `control_granted` is legacy: Remote Control's one viewer always controls.
            ScreenServerMessage::Hello {
                tcc,
                screen_locked,
                secure_input,
                raw_input,
                pause,
                ..
            } => {
                let hello = VmHello {
                    tcc,
                    screen_locked,
                    secure_input,
                    raw_input,
                    pause,
                };
                vec![
                    VmEvent::Hello(hello),
                    VmEvent::Status(match hello.missing_grants() {
                        Some(detail) => VmStatus::TccRequired(detail),
                        None => VmStatus::Connected,
                    }),
                ]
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
            } => vec![VmEvent::Config(VmConfig {
                epoch,
                logical_width,
                logical_height,
                encoded_width,
                encoded_height,
                mode,
                codec: codec.unwrap_or_default(),
            })],
            ScreenServerMessage::Clipboard { text } => vec![VmEvent::Clipboard(text)],
            ScreenServerMessage::ClipboardAck => vec![VmEvent::ClipboardAck],
            ScreenServerMessage::Error { code, message } => {
                diagnostic(format_args!(
                    "event=server_error target={} code={}",
                    self.log_label,
                    error_code_label(&code)
                ));
                vec![VmEvent::ServerError { code, message }]
            }
            ScreenServerMessage::Pong { ts } => {
                self.probe.pong(ts, unix_millis());
                Vec::new()
            }
        }
    }
}

/// One video message handed from `relay_events` to [`DecodeWorker`], carrying the epoch and
/// codec of the `config` it arrived under.
#[derive(Debug)]
struct VideoPacket {
    tag: ScreenTag,
    /// The socket's own buffer, never copied on the way to the decoder.
    payload: Bytes,
    epoch: u64,
    codec: ScreenCodec,
    /// [`Park::generation`] when it was relayed.
    generation: u64,
}

/// What [`relay_events`] watches besides the socket's events.
struct Watch<'a> {
    /// How often a keyframe is asked for again while deltas are dropped.
    retry_interval: Duration,
    /// How long after `hello` the socket may go without a presented frame.
    first_frame: Duration,
    /// The relay drops deltas until a keyframe arrives.
    skipping: &'a AtomicBool,
    /// The decoder waits for a keyframe it asked for.
    decoder_recovering: &'a AtomicBool,
    /// Signalled when the decoder starts such a wait.
    decoder_waits: &'a Notify,
    /// The panel painted a frame of this socket.
    presented: &'a Presented,
    /// Where status and control events go, in order.
    panel: &'a mpsc::Sender<VmEvent>,
    /// Whether the viewer parked the session.
    park: &'a Park,
}

/// Keyframe requests after the first that may go unanswered while video waits for one.
const SKIPPING_KEYFRAME_RETRIES: u32 = 3;

/// Sleeps until `deadline`, or forever without one.
async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn local_close(reason: &str) -> conn_client::screen::ScreenCloseReason {
    conn_client::screen::ScreenCloseReason {
        code: None,
        reason: reason.to_owned(),
    }
}

/// Relays socket events into the decode queue and the panel until the socket or decoder ends.
/// While video waits for a keyframe (deltas dropped after the decode queue filled, or the
/// decoder lost its session), re-requests one every `retry_interval`, including when the screen
/// goes idle, up to [`SKIPPING_KEYFRAME_RETRIES`] times; then it ends the socket so the session
/// reconnects. A socket that presents no frame within `first_frame` of its `hello` ends the
/// same way. Status and control events reach the panel in order, never dropped.
///
/// While [`Park`]ed it drops all video and runs neither watch; on resume it drops deltas until a
/// keyframe, asking again for one on the same bounded timer, unless the helper may not record
/// the screen.
async fn relay_events(
    events: &mut mpsc::Receiver<ScreenClientEvent>,
    video_tx: &mpsc::Sender<VideoPacket>,
    watch: Watch<'_>,
    mut on_request_keyframe: impl FnMut(),
    mut on_control: impl FnMut(ScreenServerMessage) -> Vec<VmEvent>,
) -> conn_client::screen::ScreenCloseReason {
    let Watch {
        retry_interval,
        first_frame,
        skipping,
        decoder_recovering,
        decoder_waits,
        presented,
        panel,
        park,
    } = watch;
    let mut parked = park.is_parked();
    // The newest `hello` lets the helper record the screen: without it no video comes, so
    // nothing waits for a keyframe.
    let mut capture = false;
    let mut skipping_deltas = false;
    let mut retry_deadline: Option<tokio::time::Instant> = None;
    let mut retries = 0;
    let mut first_frame_deadline: Option<tokio::time::Instant> = None;
    // The epoch and codec of the newest `config`: video that follows it on the socket is of it.
    let mut epoch = 0;
    let mut codec = ScreenCodec::H264;
    loop {
        let next = tokio::select! {
            biased;
            () = until(retry_deadline), if retry_deadline.is_some() => {
                if !skipping_deltas && !decoder_recovering.load(Ordering::Relaxed) {
                    // The decoder recovered from a keyframe since.
                    retry_deadline = None;
                    retries = 0;
                    continue;
                }
                if retries >= SKIPPING_KEYFRAME_RETRIES {
                    break local_close(conn_client::screen::RECOVERY_FAILED);
                }
                retries += 1;
                on_request_keyframe();
                retry_deadline = Some(tokio::time::Instant::now() + retry_interval);
                continue;
            }
            () = park.changed.notified() => {
                let now = park.is_parked();
                if now == parked {
                    continue;
                }
                parked = now;
                retries = 0;
                if parked {
                    retry_deadline = None;
                    first_frame_deadline = None;
                } else if capture {
                    // Video was dropped while parked: the decoder resumes from a keyframe. The
                    // panel asks for it (or `resume` brings one); this timer asks again.
                    skipping_deltas = true;
                    skipping.store(true, Ordering::Relaxed);
                    retry_deadline = Some(tokio::time::Instant::now() + retry_interval);
                }
                continue;
            }
            () = decoder_waits.notified() => {
                // The decoder sent the first request; the retries are this timer's.
                if retry_deadline.is_none() {
                    retries = 0;
                    retry_deadline = Some(tokio::time::Instant::now() + retry_interval);
                }
                continue;
            }
            () = until(first_frame_deadline), if first_frame_deadline.is_some() => {
                first_frame_deadline = None;
                if presented.get() {
                    continue;
                }
                break local_close(FIRST_FRAME_FAILED);
            }
            event = events.recv() => event,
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
                // Parked: read and dropped, so the socket keeps acknowledging what it receives.
                if parked || (tag == ScreenTag::DeltaFrame && skipping_deltas) {
                    continue;
                }
                if tag == ScreenTag::KeyFrame {
                    skipping_deltas = false;
                    skipping.store(false, Ordering::Relaxed);
                    retries = 0;
                    // An answer: the wait ends, unless the decoder still has to prove it can
                    // decode this keyframe; then the next check sees whether it did.
                    retry_deadline = decoder_recovering
                        .load(Ordering::Relaxed)
                        .then(|| tokio::time::Instant::now() + retry_interval);
                }
                let item = VideoPacket {
                    tag,
                    payload,
                    epoch,
                    codec,
                    generation: park.generation(),
                };
                let sent = if tag == ScreenTag::DeltaFrame {
                    match video_tx.try_send(item) {
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            // The decoder fell behind: drop deltas until the next keyframe.
                            skipping_deltas = true;
                            skipping.store(true, Ordering::Relaxed);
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
                if let ScreenServerMessage::Hello { tcc, .. } = &message {
                    capture = tcc.screen_capture;
                }
                // Without Screen Recording the helper serves input alone: no video will come.
                if matches!(&message, ScreenServerMessage::Hello { tcc, .. } if tcc.screen_capture)
                    && !presented.get()
                    && !parked
                {
                    first_frame_deadline = Some(tokio::time::Instant::now() + first_frame);
                }
                for event in on_control(message) {
                    if panel.send(event).await.is_err() {
                        break;
                    }
                }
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
    probe: Arc<VmStreamProbe>,
    /// This socket's presentation, handed to the panel with every frame.
    presented: Presented,
}

impl DecodeWorker {
    fn run(self, video: &mut mpsc::Receiver<VideoPacket>) {
        let mut decoder: Option<VideoToolboxDecoder> = None;
        let mut config: Option<DecoderConfig> = None;
        let mut awaiting_keyframe = true;
        // Asks once as a wait begins; the relay's bounded timer asks again.
        let begin_recovery = || {
            if !self.probe.decoder_recovering.swap(true, Ordering::Relaxed) {
                let _ = self.commands.send(ScreenClientMessage::RequestKeyframe);
                self.probe.decoder_waits.notify_one();
            }
        };
        let mut last_record: Option<(ScreenCodec, Bytes)> = None;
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
                        begin_recovery();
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
                    let decode_started = Instant::now();
                    let decoded = dec.decode_avcc_surface(&sample);
                    let decode = decode_started.elapsed();
                    match decoded {
                        Ok(Some(frame)) => {
                            awaiting_keyframe = false;
                            self.probe
                                .decoder_recovering
                                .store(false, Ordering::Relaxed);
                            self.slot.store(
                                (packet.epoch, packet.generation),
                                frame,
                                decode,
                                &self.presented,
                            );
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
                            begin_recovery();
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

/// Routes shortcuts and named keys to the VM, leaving text for macOS composition.
pub(super) fn route_key_down(keystroke: &Keystroke) -> KeyRoute {
    let m = &keystroke.modifiers;
    let key = keystroke.key.to_ascii_lowercase();
    let bits = mods_of(m);
    if m.platform && key == "v" && !m.control && !m.alt {
        return KeyRoute::Paste { mods: bits };
    }
    if m.platform || m.control || m.function || is_named_key(&key) {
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
pub(super) struct HeldKeys(HashMap<String, u32>);

impl HeldKeys {
    pub(super) fn press(&mut self, key: &str, mods: u32) {
        self.0.insert(key.to_owned(), mods);
    }

    /// Modifiers at press time, even if Command went up before the key.
    pub(super) fn release(&mut self, key: &str) -> Option<u32> {
        self.0.remove(key)
    }

    /// AppKit can omit key-up events while Command is down. Release any remaining
    /// shortcuts when Command lifts, leaving unrelated held keys alone.
    pub(super) fn release_command_keys(&mut self) -> Vec<(String, u32)> {
        self.0
            .extract_if(|_, held| *held & mods::COMMAND != 0)
            .collect()
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every [`diagnostic`] line, for tests; each test filters by its own target.
    pub(super) static DIAGNOSTICS_SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn seen(target: &str, event: &str) -> Vec<String> {
        let needle = format!("event={event} target={target} ");
        DIAGNOSTICS_SEEN
            .lock()
            .map(|lines| {
                lines
                    .iter()
                    .filter(|l| l.starts_with(&needle))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn ks(source: &'static str) -> Keystroke {
        Keystroke::parse(source).expect("valid keystroke")
    }

    fn with_char(source: &'static str, ch: &str) -> Keystroke {
        let mut k = ks(source);
        k.key_char = Some(ch.to_owned());
        k
    }

    #[test]
    fn routes_shortcuts_and_named_keys_but_leaves_text_for_composition() {
        for (source, key) in [
            ("cmd-q", "q"),
            ("cmd-w", "w"),
            ("cmd-t", "t"),
            ("cmd-c", "c"),
        ] {
            let shortcut = ks(source);
            assert_eq!(
                route_key_down(&shortcut),
                KeyRoute::Key {
                    key: key.to_owned(),
                    mods: mods::COMMAND,
                }
            );
        }
        assert_eq!(
            route_key_down(&ks("cmd-v")),
            KeyRoute::Paste {
                mods: mods::COMMAND
            },
            "Cmd+V pastes through the clipboard"
        );
        assert_eq!(
            route_key_down(&ks("ctrl-a")),
            KeyRoute::Key {
                key: "a".to_owned(),
                mods: mods::CONTROL
            },
            "Ctrl shortcuts go to the VM"
        );
        assert_eq!(
            route_key_down(&ks("shift-tab")),
            KeyRoute::Key {
                key: "tab".to_owned(),
                mods: mods::SHIFT
            },
            "named keys keep their modifiers"
        );
        assert_eq!(
            route_key_down(&ks("f12")),
            KeyRoute::Key {
                key: "f12".to_owned(),
                mods: 0
            },
            "function keys by name"
        );
        assert_eq!(
            route_key_down(&with_char("alt-s", "ß")),
            KeyRoute::Text("ß".to_owned()),
            "Option characters are text"
        );
        assert_eq!(
            route_key_down(&with_char("shift-a", "A")),
            KeyRoute::Text("A".to_owned()),
            "shifted characters are text"
        );
        assert_eq!(
            route_key_down(&ks("space")),
            KeyRoute::Text(" ".to_owned()),
            "space is text"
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
        held.press("a", mods::COMMAND);
        assert_eq!(held.release("a"), Some(mods::COMMAND));
        assert_eq!(held.release("a"), None, "only once");
    }

    #[tokio::test(start_paused = true)]
    async fn screen_network_failure_backs_off_and_a_hub_denial_ends_retries() {
        use conn_orbit::{
            GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, gateway::BoxFuture,
        };
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct Hub(AtomicUsize);

        impl GatewayTransport for Hub {
            fn send(
                &self,
                request: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                assert_eq!(
                    request,
                    GatewayRequest::post("/instances/42/remote-control/token").at_root()
                );
                let attempt = self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    match attempt {
                        0 => Err(GatewayError::Timeout),
                        1 => Ok(GatewayResponse {
                            status: 403,
                            body: String::new(),
                        }),
                        _ => panic!("a denial must stop the session"),
                    }
                })
            }
        }

        let hub = Arc::new(Hub::default());
        let (_handle, mut receivers) = start_vm_stream(&ScreenCandidate {
            instance_id: 42,
            label: "vm".into(),
            host: None,
            current: false,
            runtime: tokio::runtime::Handle::current(),
            hub: OrbitFleetClient::new(hub.clone()),
        });
        let start = tokio::time::Instant::now();
        let mut last = None;
        while let Some(event) = receivers.events_rx.recv().await {
            last = Some(event);
        }
        assert_eq!(
            last,
            Some(VmEvent::Status(VmStatus::Disconnected(
                "access removed".into()
            )))
        );
        assert_eq!(start.elapsed(), backoff(1));
        assert_eq!(hub.0.load(Ordering::SeqCst), 2);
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
            dynamic_size(1644.0, 1500.0),
            (1644, 1500),
            "a wide XDR panel past H.264's 9.44 MP at 2x is asked for as it is"
        );
        assert_eq!(
            dynamic_size(3008.0, 1692.0),
            (3008, 1692),
            "a full 6K Pro Display XDR panel in landscape"
        );
        assert_eq!(
            dynamic_size(1440.0, 2560.0),
            (1440, 2560),
            "a full Studio Display panel in portrait"
        );
        assert_eq!(
            dynamic_size(3072.0, 2560.0),
            (3072, 2560),
            "the largest size the helper serves"
        );
        assert_eq!(
            dynamic_size(200.0, 3000.0),
            (480, 2560),
            "clamped to the helper's range"
        );
        assert_eq!(
            dynamic_size(4000.0, 100.0),
            (3072, 480),
            "clamped to the helper's range on the other axes"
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
            configure_message(VmDisplayMode::Dynamic, Some((1280, 760)), false),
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
        assert!(
            matches!(
                configure_message(
                    VmDisplayMode::Dynamic,
                    Some(dynamic_size(3008.0, 1692.0)),
                    true
                ),
                Some(ScreenClientMessage::Configure {
                    max_width: Some(6016),
                    max_height: Some(3384),
                    logical_width: Some(3008),
                    logical_height: Some(1692),
                    ..
                })
            ),
            "a full XDR panel asks for its 2x pixels"
        );
        assert_eq!(
            configure_message(VmDisplayMode::Dynamic, None, false),
            None,
            "Dynamic waits for the viewport's size"
        );
        assert!(
            matches!(
                configure_message(VmDisplayMode::Fit, None, false),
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
        assert!(
            matches!(
                configure_message(VmDisplayMode::Fit, None, true),
                Some(ScreenClientMessage::Configure {
                    max_width: Some(6144),
                    max_height: Some(5120),
                    mode: Some(ScreenDisplayMode::Fixed),
                    ..
                })
            ),
            "a host Mac's Fit is not held to a VM's 2880x1800: a 5K or 6K display streams whole"
        );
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
            screen_locked: false,
            secure_input: false,
            raw_input: false,
            pause: false,
        };
        assert!(
            hello
                .missing_grants()
                .is_some_and(|m| m.contains("Remote Control")
                    && m.contains("Accessibility")
                    && !m.contains("Recording")),
            "names Remote Control and only the missing grant"
        );
    }

    fn paused() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime")
    }

    /// The relay's watch over `probe`'s flags, this socket's `presented` and a `panel` queue.
    fn watch<'a>(
        probe: &'a VmStreamProbe,
        presented: &'a Presented,
        panel: &'a mpsc::Sender<VmEvent>,
        retry_interval: Duration,
    ) -> Watch<'a> {
        Watch {
            retry_interval,
            first_frame: FIRST_FRAME_TIMEOUT,
            skipping: &probe.skipping_deltas,
            decoder_recovering: &probe.decoder_recovering,
            decoder_waits: &probe.decoder_waits,
            presented,
            panel,
            // Never parked.
            park: Box::leak(Box::default()),
        }
    }

    fn hello(screen_capture: bool) -> ScreenServerMessage {
        serde_json::from_value(serde_json::json!({
            "type": "hello",
            "protocol_version": 1,
            "control_granted": true,
            "tcc": {"screen_capture": screen_capture, "accessibility": true, "post_events": true},
            "secure_input": false,
            "screen_locked": false,
        }))
        .expect("hello")
    }

    /// A keyframe that never comes ends the socket after the first request and three retries
    /// a second apart, so the session reconnects instead of freezing.
    #[test]
    fn unanswered_keyframe_retries_end_the_socket() {
        use std::sync::atomic::AtomicUsize;
        paused().block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, _video_rx) = mpsc::channel(1);
            let requests = AtomicUsize::new(0);
            let probe = VmStreamProbe::default();
            let presented = Presented::default();
            presented.mark();
            let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
            for payload in [1, 2] {
                events_tx
                    .send(ScreenClientEvent::Video {
                        tag: ScreenTag::DeltaFrame,
                        payload: vec![payload].into(),
                    })
                    .await
                    .unwrap();
            }
            let start = tokio::time::Instant::now();
            let reason = relay_events(
                &mut events_rx,
                &video_tx,
                watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY),
                || {
                    requests.fetch_add(1, Ordering::AcqRel);
                },
                |_| Vec::new(),
            )
            .await;
            assert_eq!(reason.reason, conn_client::screen::RECOVERY_FAILED);
            assert_eq!(reason.code, None, "a local close: the session reconnects");
            assert_eq!(
                requests.load(Ordering::Acquire),
                4,
                "one request and three retries"
            );
            assert_eq!(start.elapsed(), SKIPPING_KEYFRAME_RETRY * 4);
            drop(events_tx);
        });
    }

    /// A socket that shows nothing within 5 s of `hello` reconnects; one that presented a frame
    /// stays, and so does one whose helper may not record the screen.
    #[test]
    fn no_frame_within_five_seconds_of_hello_ends_the_socket() {
        paused().block_on(async {
            // (a frame is presented, the helper may record the screen)
            for (shown, capture) in [(false, true), (true, true), (false, false)] {
                let (events_tx, mut events_rx) = mpsc::channel(8);
                let (video_tx, _video_rx) = mpsc::channel(1);
                let probe = VmStreamProbe::default();
                let presented = Presented::default();
                let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
                events_tx
                    .send(ScreenClientEvent::Control(hello(capture)))
                    .await
                    .unwrap();
                let start = tokio::time::Instant::now();
                let relay = relay_events(
                    &mut events_rx,
                    &video_tx,
                    watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY),
                    || {},
                    |_| Vec::new(),
                );
                let close = async {
                    tokio::time::sleep(FIRST_FRAME_TIMEOUT / 2).await;
                    // Only the panel's paint marks a frame presented; a decoded frame dropped as
                    // stale, or never painted, leaves it unset.
                    if shown {
                        presented.mark();
                    }
                    tokio::time::sleep(FIRST_FRAME_TIMEOUT * 2).await;
                    drop(events_tx);
                    std::future::pending::<()>().await;
                };
                let reason = tokio::select! {
                    reason = relay => reason,
                    () = close => unreachable!(),
                };
                if shown || !capture {
                    assert_eq!(
                        reason.reason, "the screen socket closed",
                        "no watchdog fired"
                    );
                    assert_eq!(
                        start.elapsed(),
                        FIRST_FRAME_TIMEOUT / 2 + FIRST_FRAME_TIMEOUT * 2
                    );
                } else {
                    assert_eq!(reason.reason, FIRST_FRAME_FAILED);
                    assert_eq!(start.elapsed(), FIRST_FRAME_TIMEOUT);
                }
            }
        });
    }

    /// A decoder that loses its session asks once; the relay's timer asks three more times a
    /// second apart and then ends the socket, whether the desktop is silent or deltas keep
    /// coming (they add no requests of their own).
    #[test]
    fn decoder_recovery_runs_on_the_bounded_timer_in_silence_and_with_deltas() {
        use std::sync::atomic::AtomicUsize;
        for deltas in [false, true] {
            paused().block_on(async {
                let (events_tx, mut events_rx) = mpsc::channel(8);
                let (video_tx, mut video_rx) = mpsc::channel(64);
                let probe = VmStreamProbe::default();
                let presented = Presented::default();
                presented.mark();
                let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
                let requests = AtomicUsize::new(0);
                // What `DecodeWorker` does when VideoToolbox fails: one request, then a wait.
                probe.decoder_recovering.store(true, Ordering::Relaxed);
                probe.decoder_waits.notify_one();
                let start = tokio::time::Instant::now();
                let relay = relay_events(
                    &mut events_rx,
                    &video_tx,
                    watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY),
                    || {
                        requests.fetch_add(1, Ordering::AcqRel);
                    },
                    |_| Vec::new(),
                );
                let feed = async {
                    loop {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        if deltas {
                            let _ = events_tx
                                .send(ScreenClientEvent::Video {
                                    tag: ScreenTag::DeltaFrame,
                                    payload: vec![3].into(),
                                })
                                .await;
                        }
                        while video_rx.try_recv().is_ok() {}
                    }
                };
                let reason = tokio::select! {
                    reason = relay => reason,
                    () = feed => unreachable!(),
                };
                assert_eq!(
                    reason.reason,
                    conn_client::screen::RECOVERY_FAILED,
                    "deltas {deltas}"
                );
                assert_eq!(
                    requests.load(Ordering::Acquire),
                    3,
                    "three retries, deltas {deltas}"
                );
                assert_eq!(start.elapsed(), SKIPPING_KEYFRAME_RETRY * 4);
            });
        }
    }

    /// A decoder that recovers ends the wait: no retry follows.
    #[test]
    fn a_recovered_decoder_stops_the_retries() {
        use std::sync::atomic::AtomicUsize;
        paused().block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, _video_rx) = mpsc::channel(8);
            let probe = VmStreamProbe::default();
            let presented = Presented::default();
            let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
            let requests = AtomicUsize::new(0);
            probe.decoder_recovering.store(true, Ordering::Relaxed);
            probe.decoder_waits.notify_one();
            let relay = relay_events(
                &mut events_rx,
                &video_tx,
                watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY),
                || {
                    requests.fetch_add(1, Ordering::AcqRel);
                },
                |_| Vec::new(),
            );
            let recover = async {
                tokio::time::sleep(SKIPPING_KEYFRAME_RETRY / 2).await;
                probe.decoder_recovering.store(false, Ordering::Relaxed);
                tokio::time::sleep(SKIPPING_KEYFRAME_RETRY * 10).await;
                drop(events_tx);
                std::future::pending::<()>().await;
            };
            let reason = tokio::select! {
                reason = relay => reason,
                () = recover => unreachable!(),
            };
            assert_eq!(reason.reason, "the screen socket closed");
            assert_eq!(requests.load(Ordering::Acquire), 0);
        });
    }

    /// A resize while the panel's queue is full: the `config` waits for room instead of being
    /// dropped, reaches the panel after what was queued, and video after it is of its epoch.
    #[test]
    fn a_config_on_a_full_panel_queue_waits_and_keeps_its_order() {
        paused().block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, mut video_rx) = mpsc::channel(8);
            let probe = VmStreamProbe::default();
            let presented = Presented::default();
            presented.mark();
            let (panel, mut panel_rx) = mpsc::channel(1);
            panel
                .send(VmEvent::Status(VmStatus::Connected))
                .await
                .unwrap();
            let config = VmConfig {
                epoch: 2,
                logical_width: 1600,
                logical_height: 1000,
                encoded_width: 3200,
                encoded_height: 2000,
                mode: Some(ScreenDisplayMode::Dynamic),
                codec: ScreenCodec::Hevc,
            };
            events_tx
                .send(ScreenClientEvent::Control(ScreenServerMessage::Config {
                    epoch: 2,
                    display_id: 1,
                    logical_width: 1600,
                    logical_height: 1000,
                    encoded_width: 3200,
                    encoded_height: 2000,
                    scale: 2.0,
                    mode: Some(ScreenDisplayMode::Dynamic),
                    codec: Some(ScreenCodec::Hevc),
                }))
                .await
                .unwrap();
            events_tx
                .send(ScreenClientEvent::Video {
                    tag: ScreenTag::KeyFrame,
                    payload: vec![2].into(),
                })
                .await
                .unwrap();
            let relay = relay_events(
                &mut events_rx,
                &video_tx,
                watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY),
                || {},
                |message| match message {
                    ScreenServerMessage::Config { .. } => vec![VmEvent::Config(config)],
                    _ => Vec::new(),
                },
            );
            let panel_reads = async {
                // The panel is busy for a while before it reads again.
                tokio::time::sleep(Duration::from_secs(2)).await;
                let first = panel_rx.recv().await.unwrap();
                let second = panel_rx.recv().await.unwrap();
                let video = video_rx.recv().await.unwrap();
                drop(events_tx);
                (first, second, video)
            };
            let (_, (first, second, video)) = tokio::join!(relay, panel_reads);
            assert_eq!(first, VmEvent::Status(VmStatus::Connected));
            assert_eq!(second, VmEvent::Config(config), "the config is not dropped");
            assert_eq!((video.tag, video.epoch), (ScreenTag::KeyFrame, 2));
        });
    }

    #[test]
    fn short_lived_codeless_closes_back_off_and_a_stable_session_resets() {
        let short = STABLE_SESSION / 10;
        let mut attempt = 0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            attempt = next_attempt(attempt, None, short);
            waits.push(backoff(attempt).as_secs());
        }
        assert_eq!(
            waits,
            [1, 2, 4, 8, 10, 10],
            "a flapping socket keeps backing off"
        );
        assert_eq!(
            next_attempt(attempt, None, STABLE_SESSION),
            0,
            "a stable one reconnects at once"
        );
        assert_eq!(next_attempt(4, Some(CLOSE_HELPER_GONE), short), 1);
    }

    /// Successive sockets that open and then drop at once without a close frame: each next
    /// grant waits longer. Needs the wall clock (about 3 s), so it is opt-in.
    #[tokio::test]
    #[ignore = "wall clock: run with --ignored"]
    async fn flapping_handshakes_followed_by_eof_back_off() {
        use conn_orbit::{
            GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, gateway::BoxFuture,
        };
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const INSTANCE: i64 = 978;
        struct Hub(String);
        impl GatewayTransport for Hub {
            fn send(
                &self,
                _request: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                let body = format!(
                    r#"{{"data":{{"token":"synthetic","expires_at":1766000060,"url":"{}"}}}}"#,
                    self.0
                );
                Box::pin(async move { Ok(GatewayResponse { status: 200, body }) })
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut opened = Vec::new();
            for _ in 0..3 {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 4096];
                let _ = tcp.read(&mut request).await.unwrap();
                let body = format!(r#"{{"instance_id":{INSTANCE},"version":1}}"#);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                tcp.write_all(reply.as_bytes()).await.unwrap();
                drop(tcp);
                let (tcp, _) = listener.accept().await.unwrap();
                let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                opened.push(Instant::now());
                // EOF without a close frame.
                drop(ws);
            }
            opened
        });
        let (_handle, _receivers) = start_vm_stream(&ScreenCandidate {
            instance_id: INSTANCE,
            label: "vm".into(),
            host: None,
            current: false,
            runtime: tokio::runtime::Handle::current(),
            hub: OrbitFleetClient::new(Arc::new(Hub(url))),
        });
        let opened = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("three sockets")
            .unwrap();
        let gaps: Vec<_> = opened.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[0] >= backoff(1), "{gaps:?}");
        assert!(gaps[1] >= backoff(2), "the wait grows: {gaps:?}");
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
            let probe = Arc::new(VmStreamProbe::default());
            let relay_probe = Arc::clone(&probe);

            let task = tokio::spawn(async move {
                let presented = Presented::default();
                let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
                relay_events(
                    &mut events_rx,
                    &video_tx,
                    watch(&relay_probe, &presented, &panel, Duration::from_millis(30)),
                    || {
                        requests_clone.fetch_add(1, Ordering::AcqRel);
                    },
                    |_| Vec::new(),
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
            assert!(
                probe.recovering(),
                "the stats see the recovery while frames are frozen"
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
            assert!(!probe.recovering(), "the keyframe ends the recovery");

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
                let probe = VmStreamProbe::default();
                let presented = Presented::default();
                let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
                relay_events(
                    &mut events_rx,
                    &video_tx,
                    watch(&probe, &presented, &panel, Duration::from_secs(1)),
                    || {},
                    |_| Vec::new(),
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

    #[test]
    fn rtt_comes_from_pong_and_is_none_without_a_sample() {
        let probe = VmStreamProbe::default();
        assert_eq!(probe.rtt_ms(), None, "no pong yet");
        probe.pong(None, 1_000);
        assert_eq!(probe.rtt_ms(), None, "a pong without ts is no sample");
        probe.pong(Some(2_000), 1_000);
        assert_eq!(probe.rtt_ms(), None, "a clock that went back is no sample");
        probe.pong(Some(1_000), 1_018);
        assert_eq!(probe.rtt_ms(), Some(18));
        probe.decoder_recovering.store(true, Ordering::Relaxed);
        assert!(probe.recovering());
        probe.reset();
        assert_eq!(
            (probe.rtt_ms(), probe.recovering()),
            (None, false),
            "a new socket"
        );
    }

    #[test]
    fn diagnostics_use_fixed_labels_and_keep_retry_classification() {
        use conn_orbit::fleet::RemoteControlRetry;
        let close = |code| ScreenCloseReason {
            code,
            reason: "free text from the peer".to_owned(),
        };
        for (code, label) in [
            (None, "local"),
            (Some(1000), "normal"),
            (Some(1008), "too_slow"),
            (Some(1011), "helper_gone"),
            (Some(4401), "revoked"),
            (Some(4403), "screen_disabled"),
            (Some(4409), "replaced"),
            (Some(4999), "code_4999"),
        ] {
            assert_eq!(close_label(&close(code)), label);
        }
        assert_eq!(error_code_label("invalid_message"), "invalid_message");
        assert_eq!(error_code_label("capture_failed"), "capture_failed");
        assert_eq!(error_code_label("Not A Code: secret"), "other");
        assert_eq!(error_code_label(""), "other");

        for (error, retry, label) in [
            (RemoteControlError::Unauthorized, false, "hub_unauthorized"),
            (
                RemoteControlError::UnsupportedPlatform,
                false,
                "unsupported_platform",
            ),
            (RemoteControlError::AccessRemoved, false, "access_removed"),
            (
                RemoteControlError::Retry(RemoteControlRetry::Status(503)),
                true,
                "hub_http_503",
            ),
            (
                RemoteControlError::Retry(RemoteControlRetry::NotAwake),
                true,
                "not_awake",
            ),
        ] {
            let failure = ConnectFailure::from(error);
            assert_eq!((failure.retry, failure.label.as_str()), (retry, label));
        }
        for (error, retry, label) in [
            (ScreenClientError::Timeout, true, "screen_timeout"),
            (
                ScreenClientError::Connection("10.0.0.1: refused".to_owned()),
                true,
                "screen_connection_failed",
            ),
            (ScreenClientError::Http(502), true, "screen_http_502"),
            (
                ScreenClientError::Unauthorized,
                false,
                "screen_unauthorized",
            ),
        ] {
            let failure = ConnectFailure::from(error);
            assert_eq!((failure.retry, failure.label.as_str()), (retry, label));
            assert!(!failure.label.contains("10.0.0.1"));
        }
    }

    #[tokio::test]
    async fn disconnecting_an_idle_socket_records_one_close_after_release_all() {
        use conn_orbit::{
            GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, gateway::BoxFuture,
        };
        use futures::StreamExt as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_tungstenite::tungstenite::Message;

        const INSTANCE: i64 = 977;
        struct Hub(String);
        impl GatewayTransport for Hub {
            fn send(
                &self,
                _request: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                let body = format!(
                    r#"{{"data":{{"token":"synthetic","expires_at":1766000060,"url":"{}"}}}}"#,
                    self.0
                );
                Box::pin(async move { Ok(GatewayResponse { status: 200, body }) })
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // The descriptor, then the screen socket, which stays idle.
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let _ = tcp.read(&mut request).await.unwrap();
            let body = format!(r#"{{"instance_id":{INSTANCE},"version":1}}"#);
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            tcp.write_all(reply.as_bytes()).await.unwrap();
            drop(tcp);
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut texts = Vec::new();
            while let Some(Ok(message)) = ws.next().await {
                if let Message::Text(text) = message {
                    texts.push(text.to_string());
                }
            }
            texts
        });

        let target = format!("instance:{INSTANCE}");
        let (mut handle, _receivers) = start_vm_stream(&ScreenCandidate {
            instance_id: INSTANCE,
            label: "vm".into(),
            host: None,
            current: false,
            runtime: tokio::runtime::Handle::current(),
            hub: OrbitFleetClient::new(Arc::new(Hub(url))),
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen(&target, "connected").is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the socket opens");
        // The panel's Disconnect.
        handle.stop();
        let texts = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the socket closes")
            .unwrap();
        assert!(
            texts.contains(&encode_release_all()),
            "release_all still goes out first: {texts:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let closed = seen(&target, "closed");
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert!(
            closed[0].contains(" code=none reason=stopped ") && closed[0].ends_with(" next=stop"),
            "{}",
            closed[0]
        );
    }

    /// Parked, the relay drops every video message and runs no watch, however long; resumed,
    /// it drops deltas until a keyframe, which goes to the decoder with the new generation.
    #[test]
    fn a_parked_relay_drops_video_without_watching_it_and_resumes_from_a_keyframe() {
        use std::sync::atomic::AtomicUsize;
        paused().block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, mut video_rx) = mpsc::channel(8);
            let requests = AtomicUsize::new(0);
            let probe = VmStreamProbe::default();
            let presented = Presented::default();
            let park = Park::default();
            let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
            let video = |tag, byte: u8| ScreenClientEvent::Video {
                tag,
                payload: vec![byte].into(),
            };
            let relay = relay_events(
                &mut events_rx,
                &video_tx,
                Watch {
                    park: &park,
                    ..watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY)
                },
                || {
                    requests.fetch_add(1, Ordering::AcqRel);
                },
                |_| Vec::new(),
            );
            let drive = async {
                events_tx
                    .send(ScreenClientEvent::Control(hello(true)))
                    .await
                    .unwrap();
                park.set(true);
                for (tag, byte) in [(ScreenTag::KeyFrame, 1), (ScreenTag::DeltaFrame, 2)] {
                    events_tx.send(video(tag, byte)).await.unwrap();
                }
                // Past the first-frame deadline and every keyframe retry.
                tokio::time::sleep(FIRST_FRAME_TIMEOUT * 2).await;
                assert!(
                    video_rx.try_recv().is_err(),
                    "parked video never reaches the decoder"
                );
                assert_eq!(requests.load(Ordering::Acquire), 0);
                park.set(false);
                events_tx
                    .send(video(ScreenTag::DeltaFrame, 3))
                    .await
                    .unwrap();
                events_tx.send(video(ScreenTag::KeyFrame, 4)).await.unwrap();
                let first = video_rx.recv().await.unwrap();
                assert_eq!(
                    (first.tag, &first.payload[..], first.generation),
                    (ScreenTag::KeyFrame, &[4][..], 1),
                    "the resumed stream starts at a keyframe"
                );
                drop(events_tx);
            };
            let (reason, ()) = tokio::join!(relay, drive);
            assert_eq!(
                reason.reason, "the screen socket closed",
                "no watch ended the parked socket"
            );
        });
    }

    /// A helper without Screen Recording sends no video: resuming waits for no keyframe, so
    /// the socket outlives the whole retry budget.
    #[test]
    fn resuming_a_helper_without_screen_recording_waits_for_no_keyframe() {
        use std::sync::atomic::AtomicUsize;
        paused().block_on(async {
            let (events_tx, mut events_rx) = mpsc::channel(8);
            let (video_tx, _video_rx) = mpsc::channel(8);
            let requests = AtomicUsize::new(0);
            let probe = VmStreamProbe::default();
            let presented = Presented::default();
            let park = Park::default();
            let (panel, _panel_rx) = mpsc::channel(EVENT_QUEUE);
            let relay = relay_events(
                &mut events_rx,
                &video_tx,
                Watch {
                    park: &park,
                    ..watch(&probe, &presented, &panel, SKIPPING_KEYFRAME_RETRY)
                },
                || {
                    requests.fetch_add(1, Ordering::AcqRel);
                },
                |_| Vec::new(),
            );
            let drive = async {
                events_tx
                    .send(ScreenClientEvent::Control(hello(false)))
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
                park.set(true);
                tokio::time::sleep(SKIPPING_KEYFRAME_RETRY).await;
                park.set(false);
                tokio::time::sleep(SKIPPING_KEYFRAME_RETRY * (SKIPPING_KEYFRAME_RETRIES + 3)).await;
                assert!(!probe.recovering(), "nothing waits for video");
                drop(events_tx);
            };
            let (reason, ()) = tokio::join!(relay, drive);
            assert_eq!(
                reason.reason, "the screen socket closed",
                "no recovery ended it"
            );
            assert_eq!(requests.load(Ordering::Acquire), 0, "no keyframe asked for");
        });
    }

    /// A parked socket that closes, revoked, taken over or dropped by the network, ends the
    /// session: one `Disconnected`, no new grant and no second socket.
    #[tokio::test]
    async fn a_parked_socket_that_closes_never_reconnects() {
        use conn_orbit::{
            GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, gateway::BoxFuture,
        };
        use futures::SinkExt as _;
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

        struct Hub(String, Arc<AtomicUsize>);
        impl GatewayTransport for Hub {
            fn send(
                &self,
                _request: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                self.1.fetch_add(1, Ordering::AcqRel);
                let body = format!(
                    r#"{{"data":{{"token":"synthetic","expires_at":1766000060,"url":"{}"}}}}"#,
                    self.0
                );
                Box::pin(async move { Ok(GatewayResponse { status: 200, body }) })
            }
        }

        for (instance, code, expected) in [
            (981_i64, Some(CLOSE_REVOKED), "access removed"),
            (982, Some(CLOSE_REPLACED), "taken over by another viewer"),
            (983, None, PARKED_CLOSE),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 4096];
                let _ = tcp.read(&mut request).await.unwrap();
                let body = format!(r#"{{"instance_id":{instance},"version":1}}"#);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                tcp.write_all(reply.as_bytes()).await.unwrap();
                drop(tcp);
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.send(Message::text(
                    r#"{"type":"hello","protocol_version":1,"control_granted":true,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"secure_input":false,"screen_locked":false,"pause":true}"#,
                ))
                .await
                .unwrap();
                let _ = close_rx.await;
                match code {
                    Some(code) => {
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::from(code),
                                reason: "".into(),
                            }))
                            .await;
                    }
                    None => drop(ws),
                }
                // A reconnect would open another socket here.
                tokio::time::timeout(Duration::from_millis(300), listener.accept())
                    .await
                    .is_ok()
            });
            let grants = Arc::new(AtomicUsize::new(0));
            let (handle, mut receivers) = start_vm_stream(&ScreenCandidate {
                instance_id: instance,
                label: "vm".into(),
                host: None,
                current: false,
                runtime: tokio::runtime::Handle::current(),
                hub: OrbitFleetClient::new(Arc::new(Hub(url, Arc::clone(&grants)))),
            });
            let mut next_status = async || loop {
                match receivers.events_rx.recv().await {
                    Some(VmEvent::Status(status)) => break status,
                    Some(_) => {}
                    None => panic!("the session ended without a status"),
                }
            };
            let connected = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if next_status().await == VmStatus::Connected {
                        break;
                    }
                }
            });
            connected.await.expect("the socket opens");
            assert_eq!(handle.generation(), 1, "each socket starts a generation");
            handle.park();
            close_tx.send(()).unwrap();
            let status = tokio::time::timeout(Duration::from_secs(5), next_status())
                .await
                .expect("the session ends");
            assert_eq!(status, VmStatus::Disconnected(expected.to_owned()));
            assert!(!server.await.unwrap(), "no second socket ({code:?})");
            assert_eq!(grants.load(Ordering::Acquire), 1, "no new grant ({code:?})");
            let closed = seen(&format!("instance:{instance}"), "closed");
            assert!(
                closed.len() == 1 && closed[0].ends_with(" next=end"),
                "{closed:?}"
            );
            drop(handle);
        }
    }

    fn encode_release_all() -> String {
        conn_client::screen::encode_text(&ScreenClientMessage::ReleaseAll)
    }

    #[test]
    fn an_open_socket_records_its_own_close_once() {
        let target = "instance:978";
        let reason = ScreenCloseReason {
            code: Some(CLOSE_HELPER_GONE),
            reason: "peer text".to_owned(),
        };
        OpenSocket::new(target).closed(&reason, "reconnect");
        drop(OpenSocket::new(target));
        let closed = seen(target, "closed");
        assert_eq!(closed.len(), 2, "one per socket: {closed:?}");
        assert!(
            closed[0].contains(" code=1011 reason=helper_gone ")
                && closed[0].ends_with(" next=reconnect")
        );
        assert!(closed[1].contains(" reason=stopped ") && !closed[1].contains("peer text"));
    }
}
