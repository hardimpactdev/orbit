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
//!   decoder; a recoverable decode error (such as `kVTInvalidSessionErr` after the host slept)
//!   resets the decoder, waits for the next IDR and asks for one. Only deltas are dropped
//!   when the decoder falls behind: an `avcC` or IDR waits for room.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_client::Connection;
use conn_client::device_hub::{normalize_avcc_to_4byte_lengths, parse_avcc_record};
use conn_client::screen::{
    KeyPhase, MAX_SCREEN_CLIPBOARD_BYTES, ScreenClientError, ScreenClientEvent,
    ScreenClientMessage, ScreenCommandSender, ScreenServerMessage, ScreenStatusResponse, ScreenTag,
    ScreenTccStatus, mods,
};
use conn_video::{DecodedFrameSlot, VideoToolboxDecoder};
use gpui_kit::Keystroke;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

/// Access units waiting for the decoder before deltas are dropped.
const DECODE_QUEUE: usize = 8;
/// Status and control events waiting for the panel.
const EVENT_QUEUE: usize = 64;
/// The shortest gap between two keyframe requests.
const KEYFRAME_REQUEST_GAP: Duration = Duration::from_millis(500);
/// The longest wait between two reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// The stream size `1x` asks for, in pixels.
pub(super) const STANDARD_SIZE: (u32, u32) = (1440, 900);
/// The stream size `2x Retina` asks for, in pixels.
pub(super) const RETINA_SIZE: (u32, u32) = (2880, 1800);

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
    /// The environment's own authenticated connection.
    pub connection: Connection,
    /// The connection of the thread that is open.
    pub current: bool,
}

impl ScreenCandidate {
    /// Whether `other` names the same environment over the same connection.
    pub(super) fn same_target(&self, other: &Self) -> bool {
        self.key == other.key
            && self.server_environment_id == other.server_environment_id
            && self.connection.is_same_connection(&other.connection)
    }
}

/// A candidate whose screen is available and enabled.
#[derive(Clone, Debug)]
pub(super) struct VmEntry {
    pub(super) candidate: ScreenCandidate,
    pub(super) status: ScreenStatusResponse,
}

/// Probes every candidate's `GET /api/screen/status` at once and keeps the usable ones,
/// the open thread's first, then by label.
pub(super) async fn probe_candidates(candidates: Vec<ScreenCandidate>) -> Vec<VmEntry> {
    let probes = candidates.into_iter().map(|candidate| async move {
        let status = candidate
            .connection
            .fetch_screen_status(candidate.server_environment_id.clone())
            .await;
        (candidate, status)
    });
    let mut entries: Vec<VmEntry> = futures::future::join_all(probes)
        .await
        .into_iter()
        .filter_map(|(candidate, status)| match status {
            Ok(status) if status.is_usable() => Some(VmEntry { candidate, status }),
            _ => None,
        })
        .collect();
    entries.sort_by(|a, b| {
        b.candidate
            .current
            .cmp(&a.candidate.current)
            .then_with(|| a.candidate.label.cmp(&b.candidate.label))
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

/// The stream geometry of the newest `config`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct VmConfig {
    pub(super) epoch: u64,
    pub(super) logical_width: u32,
    pub(super) logical_height: u32,
    pub(super) encoded_width: u32,
    pub(super) encoded_height: u32,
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
                "Grant ConnScreen {} in the VM's System Settings › Privacy & Security.",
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
    pub(super) decoded_slot: Arc<DecodedFrameSlot>,
    pub(super) frame_wake_rx: mpsc::Receiver<()>,
    pub(super) events_rx: mpsc::Receiver<VmEvent>,
}

/// Starts the session for `target` on its connection's runtime.
pub(super) fn start_vm_stream(target: &ScreenCandidate) -> (VmStreamHandle, VmStreamReceivers) {
    let decoded_slot = Arc::new(DecodedFrameSlot::default());
    let (frame_wake_tx, frame_wake_rx) = mpsc::channel(1);
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let commands = Arc::new(Mutex::new(None));
    let cancel = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Notify::new());
    let session = Session {
        connection: target.connection.clone(),
        expected: target.server_environment_id.clone(),
        commands: Arc::clone(&commands),
        cancel: Arc::clone(&cancel),
        wake: Arc::clone(&wake),
        decoded_slot: Arc::clone(&decoded_slot),
        frame_wake_tx,
        events_tx,
    };
    let task = target.connection.runtime().spawn(session.run());
    (
        VmStreamHandle {
            key: target.key.clone(),
            commands,
            cancel,
            wake,
            abort: task.abort_handle(),
        },
        VmStreamReceivers {
            decoded_slot,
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
    decoded_slot: Arc<DecodedFrameSlot>,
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
        let (video_tx, mut video_rx) = mpsc::channel::<(ScreenTag, Vec<u8>)>(DECODE_QUEUE);
        let decoder = DecodeWorker {
            slot: Arc::clone(&self.decoded_slot),
            wake: self.frame_wake_tx.clone(),
            events: self.events_tx.clone(),
            commands: commands.clone(),
            cancel: Arc::clone(&self.cancel),
        };
        let worker = tokio::task::spawn_blocking(move || decoder.run(&mut video_rx));
        let mut skipping_deltas = false;
        let reason = loop {
            let Some(event) = events.recv().await else {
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
                    if matches!(tag, ScreenTag::KeyFrame | ScreenTag::AvcConfig) {
                        skipping_deltas = false;
                    }
                    let item = (tag, payload.to_vec());
                    let sent = if tag == ScreenTag::DeltaFrame {
                        match video_tx.try_send(item) {
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // The decoder fell behind: drop deltas until the next IDR.
                                skipping_deltas = true;
                                let _ = commands.send(ScreenClientMessage::RequestKeyframe);
                                true
                            }
                            other => other.is_ok(),
                        }
                    } else {
                        // An avcC or IDR is never dropped: the stream cannot recover without it.
                        video_tx.send(item).await.is_ok()
                    };
                    if !sent {
                        break conn_client::screen::ScreenCloseReason {
                            code: None,
                            reason: "the decoder stopped".to_owned(),
                        };
                    }
                }
                ScreenClientEvent::Control(message) => self.control(message),
            }
        };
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
                ..
            } => self.emit(VmEvent::Config(VmConfig {
                epoch,
                logical_width,
                logical_height,
                encoded_width,
                encoded_height,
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

/// Owns the VideoToolbox decoder for one socket, on a blocking thread.
struct DecodeWorker {
    slot: Arc<DecodedFrameSlot>,
    wake: mpsc::Sender<()>,
    events: mpsc::Sender<VmEvent>,
    commands: ScreenCommandSender,
    cancel: Arc<AtomicBool>,
}

impl DecodeWorker {
    fn run(self, video: &mut mpsc::Receiver<(ScreenTag, Vec<u8>)>) {
        let mut decoder: Option<VideoToolboxDecoder> = None;
        let mut config: Option<conn_client::device_hub::AvccConfig> = None;
        let mut awaiting_keyframe = true;
        let mut last_request: Option<Instant> = None;
        let request_keyframe = |last: &mut Option<Instant>| {
            if last.is_none_or(|at| at.elapsed() >= KEYFRAME_REQUEST_GAP) {
                *last = Some(Instant::now());
                let _ = self.commands.send(ScreenClientMessage::RequestKeyframe);
            }
        };
        let mut record: Vec<u8> = Vec::new();
        while let Some((tag, payload)) = video.blocking_recv() {
            if self.cancel.load(Ordering::Acquire) {
                return;
            }
            match tag {
                ScreenTag::AvcConfig => {
                    awaiting_keyframe = true;
                    // Every IDR repeats its avcC: keep the decoder while the record is the same.
                    if decoder.is_some() && payload == record {
                        continue;
                    }
                    record.clone_from(&payload);
                    config = parse_avcc_record(&payload);
                    decoder = config
                        .as_ref()
                        .and_then(|cfg| VideoToolboxDecoder::new(&cfg.sps, &cfg.pps).ok());
                    if decoder.is_none() {
                        let _ = self.events.try_send(VmEvent::VideoIssue(
                            "The VM's video configuration could not be decoded; waiting for the next one."
                                .to_owned(),
                        ));
                    }
                }
                ScreenTag::KeyFrame | ScreenTag::DeltaFrame => {
                    let is_key = tag == ScreenTag::KeyFrame;
                    if awaiting_keyframe && !is_key {
                        request_keyframe(&mut last_request);
                        continue;
                    }
                    if decoder.is_none()
                        && let Some(cfg) = config.as_ref()
                    {
                        decoder = VideoToolboxDecoder::new(&cfg.sps, &cfg.pps).ok();
                    }
                    let (Some(dec), Some(cfg)) = (decoder.as_mut(), config.as_ref()) else {
                        continue;
                    };
                    let Some(sample) =
                        normalize_avcc_to_4byte_lengths(&payload, cfg.nal_length_size)
                    else {
                        continue;
                    };
                    match dec.decode_avcc(&sample) {
                        Ok(Some(frame)) => {
                            awaiting_keyframe = false;
                            self.slot.store(frame);
                            let _ = self.wake.try_send(());
                        }
                        Ok(None) => {
                            if is_key {
                                awaiting_keyframe = false;
                            }
                        }
                        Err(error) => {
                            // Not the end of the stream: drop the session, wait for the next
                            // IDR and ask for one. After sleep/wake this is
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

/// `Cmd` shortcuts forwarded while Capture shortcuts is off. Conn keeps the rest, including
/// `Cmd+Q/W/K/N/T`.
const SAFE_COMMAND_KEYS: &[&str] = &["c", "v", "x", "a", "z", "s", "f", "r", "p", "l"];
/// Named keys forwarded with `Cmd` while Capture shortcuts is off (text navigation).
const SAFE_COMMAND_NAMED: &[&str] = &["left", "right", "up", "down", "backspace", "delete"];

/// Where a key press goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum KeyRoute {
    /// Conn keeps it.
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
            "Conn keeps Cmd+Q"
        );
        assert_eq!(
            route_key_down(&ks("cmd-w"), false),
            KeyRoute::Host,
            "Conn keeps Cmd+W"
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
            connection,
            current: false,
        };
        assert!(
            rt.block_on(probe_candidates(vec![candidate.clone()]))
                .is_empty(),
            "no probe without an id"
        );
        let (_handle, mut receivers) = start_vm_stream(&candidate);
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
    fn config_aspect_and_missing_grants() {
        let config = VmConfig {
            epoch: 1,
            logical_width: 1440,
            logical_height: 900,
            encoded_width: 2880,
            encoded_height: 1800,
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
                .is_some_and(|m| m.contains("Accessibility") && !m.contains("Recording")),
            "names only the missing grant"
        );
    }
}
