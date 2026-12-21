//! The Devices panel's **Virtual Machines** list and the Mac desktop viewport.
//!
//! No bezel, orientation or home buttons: a slim toolbar (VM label and host badge, status
//! dot, Dynamic / Fit, Capture shortcuts, `Cmd+Tab` / `Cmd+Space`, Paste / Copy, Refresh
//! keyframe, Disconnect) over the live desktop. `conn-video` decodes it into `420f`
//! `IOSurface`s, which the viewport paints with `Window::paint_surface`, fitted with
//! `conn_video::fit`: no pixel is copied on the CPU.
//!
//! Always 2× Retina. In **Dynamic** (the default) the Mac's display follows the viewport: a
//! size the viewport keeps for 200 ms, at least 8 pt from the last one asked for, becomes a
//! `configure` for a display of that many points at 2×, so the desktop fills the panel 1:1.
//! **Fit** streams the Mac's own 1440×900 pt display at 2× and letterboxes it.
//!
//! Input follows `conn_client::screen`: pointer coordinates are normalized to the fitted
//! frame; moves are sent on hover, not only while dragging (the client coalesces them).
//! Printable characters go as text, composed by macOS: the viewport is a text input
//! ([`EntityInputHandler`]), so dead keys (`Option+E`, then `E`), input methods and the
//! emoji picker send the finished text, as `insertText` delivers it. Named keys and shortcuts
//! go as keys with the full modifier set. With Capture shortcuts off, Commander keeps its own
//! `Cmd` shortcuts; with it on, a keystroke interceptor sends every shortcut to the VM until
//! `Ctrl+Opt` or blur. The
//! clipboard moves only when asked: Paste (or `Cmd+V`) sends the host text and waits for
//! `clipboard_ack` before the keystroke; Copy fetches the VM's text, and only a reply to a
//! Copy still pending on this session reaches the host clipboard. Every way out of the
//! viewport (blur, hide, VM switch, capture exit, disconnect) sends `release_all`; a release
//! that cannot be sent drops the socket, so the server releases everything.
//!
//! The Annotator's capture hotkey is system-wide, so macOS gives it to the host's Annotator
//! first. While the viewport has focus in the key window on a session that takes input, the
//! view says so with a distributed notification, and taps the chord the Annotator hands back on
//! the VM ([`super::vm_hotkey`]).
//!
//! The open VM follows the app's candidates: when its environment leaves the list, or comes
//! back over another connection or environment id, the session stops and the screen closes.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use conn_client::screen::{
    KeyPhase, MouseButton as ScreenButton, PointerKind, ScreenClientMessage, mods,
};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, CONTROL_RADIUS_PX, ConnTooltipExt as _, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_video::SurfaceFrame;
use conn_video::distributed::{self, UserInfo};
use conn_video::fit::{FrameRect, fitted_frame_rect, map_window_point_to_screen};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler,
    FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, ScrollDelta, ScrollEvent, SharedString, Styled, Subscription,
    Task, UTF16Selection, Window, canvas, div, point, px, size,
};

use super::DevicePanel;
use super::ui::{
    PILL_RADIUS_PX, SM_LINE_HEIGHT_PX, SM_TEXT_PX, XS_BUTTON_HEIGHT_PX, compact_outline_button,
    outline_sm_button, outline_xs_button,
};
use super::vm_hotkey::{FORWARD_NOTIFICATION, FocusAnnouncer, FocusGate};
use super::vm_stream::{
    HeldKeys, KeyRoute, RESIZE_DEBOUNCE, ScreenCandidate, VmConfig, VmDisplayMode, VmEntry,
    VmEvent, VmHello, VmProbeOutcome, VmStatus, VmStreamHandle, candidate_keys, chord_messages,
    clipboard_payload, configure_message, dynamic_size, input_epoch, is_capture_exit_chord,
    is_resize, is_stale_frame, mods_of, probe_candidates, route_key_down, start_vm_stream,
};

/// How long Paste waits for `clipboard_ack` before giving up on the keystroke.
const CLIPBOARD_ACK_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long Copy waits for the VM's clipboard before a late reply is ignored.
const CLIPBOARD_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// The Virtual Machines list and the open VM screen, kept on [`DevicePanel`].
pub(super) struct VmState {
    candidates: Vec<ScreenCandidate>,
    probed_keys: Option<Vec<String>>,
    pub(super) entries: Vec<VmEntry>,
    probing: bool,
    /// Set when the user clicked "Find VMs" or "Refresh", so an empty result ends in a visible
    /// "No Mac VMs found on your nodes" state instead of disappearing silently.
    pub(super) searched: bool,
    probe_gen: u64,

    pub(super) selected: Option<ScreenCandidate>,
    pub(super) stream: Option<VmStreamHandle>,
    /// The tasks that read the session's frames and events. Dropped on this thread before the
    /// session stops, so its end never wakes a GPUI task from a tokio thread.
    stream_tasks: Vec<Task<()>>,
    stream_gen: u64,
    pub(super) status: VmStatus,
    /// The newest decoded frame: the decoder's own pixel buffer, painted as it is.
    frame: Option<SurfaceFrame>,
    /// The epoch of the `config` that `frame` was sent under. Input waits until it is the
    /// current `config`'s, so it never lands on a layout the user does not see yet.
    pub(super) frame_epoch: Option<u64>,
    pub(super) config: Option<VmConfig>,
    hello: Option<VmHello>,
    capture: bool,
    pub(super) mode: VmDisplayMode,
    /// Whether this socket was asked for the chosen mode yet (again after a reconnect).
    configured: bool,
    /// The display size Dynamic last asked this socket for, in points.
    requested_size: Option<(u32, u32)>,
    /// Bumped by each viewport resize; a debounced resize only sends if it is still the newest.
    resize_nonce: u64,
    note: Option<String>,
    focus: FocusHandle,
    viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    held_keys: HeldKeys,
    held_buttons: Vec<ScreenButton>,
    paste_nonce: u64,
    paste_pending: Option<(u64, u32)>,
    /// The Copy waiting for the VM's clipboard. A reply with none pending is dropped.
    pub(super) copy_pending: Option<u64>,
    /// Text macOS is still composing (a dead key's accent, an input method's draft). It is
    /// sent only once composed.
    marked: String,
    intercept: Option<Subscription>,
    /// The viewport holds keyboard focus and its window is the key window, as the last focus,
    /// blur or window activation change left it.
    pub(super) in_key_window: bool,
    /// The focus last announced to the Annotator.
    announcer: FocusAnnouncer,
    /// The Annotator's forwarded hotkeys; `None` off macOS.
    forward: Option<distributed::Observer>,
    _forward_task: Option<Task<()>>,
    _blur: Option<Subscription>,
    _focus: Option<Subscription>,
    _activation: Option<Subscription>,
    /// What a test session would have sent, and the focus announcements it would have posted.
    #[cfg(test)]
    pub(super) sent: std::cell::RefCell<Vec<ScreenClientMessage>>,
    #[cfg(test)]
    pub(super) announced: Vec<bool>,
}

impl std::fmt::Debug for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmState")
            .field("entries", &self.entries.len())
            .field("selected", &self.selected.as_ref().map(|c| &c.key))
            .field("status", &self.status)
            .field("capture", &self.capture)
            .finish_non_exhaustive()
    }
}

impl VmState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<'_, DevicePanel>) -> Self {
        let focus = cx.focus_handle();
        let blur = cx.on_blur(&focus, window, |panel, window, cx| {
            panel.vm_release_input(cx);
            panel.vm_set_capture(false, cx);
            panel.vm_track_focus(window);
        });
        let focus_in = cx.on_focus(&focus, window, |panel, window, _cx| {
            panel.vm_track_focus(window);
        });
        let activation = cx.observe_window_activation(window, |panel, window, _cx| {
            panel.vm_track_focus(window);
        });
        // The center calls back on the main thread; the chord reaches the panel through a
        // channel, as the callback cannot hold a GPUI context.
        let (forward_tx, mut forward_rx) = futures::channel::mpsc::unbounded::<UserInfo>();
        let forward = distributed::observe(FORWARD_NOTIFICATION, move |info| {
            let _ = forward_tx.unbounded_send(info);
        });
        let forward_task = forward.is_some().then(|| {
            cx.spawn(async move |this, cx| {
                while let Some(info) = futures::StreamExt::next(&mut forward_rx).await {
                    if this
                        .update(cx, |panel, _cx| panel.vm_forward_hotkey(&info))
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        Self {
            candidates: Vec::new(),
            probed_keys: None,
            entries: Vec::new(),
            probing: false,
            searched: false,
            probe_gen: 0,
            selected: None,
            stream: None,
            stream_tasks: Vec::new(),
            stream_gen: 0,
            status: VmStatus::Connecting(None),
            frame: None,
            frame_epoch: None,
            config: None,
            hello: None,
            capture: false,
            mode: VmDisplayMode::default(),
            configured: false,
            requested_size: None,
            resize_nonce: 0,
            note: None,
            focus,
            viewport: Rc::new(Cell::new(None)),
            held_keys: HeldKeys::default(),
            held_buttons: Vec::new(),
            paste_nonce: 0,
            paste_pending: None,
            copy_pending: None,
            marked: String::new(),
            intercept: None,
            in_key_window: false,
            announcer: FocusAnnouncer::default(),
            forward,
            _forward_task: forward_task,
            _blur: Some(blur),
            _focus: Some(focus_in),
            _activation: Some(activation),
            #[cfg(test)]
            sent: std::cell::RefCell::default(),
            #[cfg(test)]
            announced: Vec::new(),
        }
    }

    /// Stops the socket (sending `release_all` first) and tells the Annotator the viewer lost
    /// focus. Panel teardown calls this.
    pub(super) fn shutdown(&mut self) {
        self.intercept = None;
        self.forward = None;
        self.in_key_window = false;
        self.announce(false);
        self.stream_tasks.clear();
        if let Some(mut stream) = self.stream.take() {
            stream.stop();
        }
    }

    /// Posts `focused` to the Annotator when it differs from what was last posted.
    fn announce(&mut self, focused: bool) {
        if let Some(focused) = self.announcer.update(focused) {
            #[cfg(test)]
            self.announced.push(focused);
            #[cfg(not(test))]
            super::vm_hotkey::post_focus(focused);
        }
    }
}

fn frame_rect(bounds: Bounds<Pixels>) -> FrameRect {
    FrameRect {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
    }
}

const fn screen_button(button: MouseButton) -> Option<ScreenButton> {
    match button {
        MouseButton::Left => Some(ScreenButton::Left),
        MouseButton::Right => Some(ScreenButton::Right),
        MouseButton::Middle => Some(ScreenButton::Middle),
        _ => None,
    }
}

impl DevicePanel {
    /// The environments that may serve a Mac screen: the open thread's and every connected
    /// linked Orbit environment. Probed again when the set changes while the panel shows.
    pub fn set_screen_candidates(
        &mut self,
        candidates: Vec<ScreenCandidate>,
        cx: &mut Context<'_, Self>,
    ) {
        // A VM whose environment left, or now answers over another connection or id, is not
        // the one that was opened or listed: stop it, so no reopen reaches a stale target.
        let current = |c: &ScreenCandidate| candidates.iter().any(|n| n.same_target(c));
        if self.vm.selected.as_ref().is_some_and(|c| !current(c)) {
            self.vm_close(cx);
        }
        let listed = self.vm.entries.len();
        self.vm.entries.retain(|e| current(&e.candidate));
        // The same keys over another connection or id: a probe still in flight asked the old
        // target, so it must not publish, and the new one is probed afresh.
        let retargeted = !self.vm.candidates.iter().all(current);
        if retargeted {
            self.vm.probe_gen = self.vm.probe_gen.wrapping_add(1);
            self.vm.probing = false;
            self.vm.probed_keys = None;
        }
        self.vm.candidates = candidates;
        let stale = self.vm.entries.len() != listed || retargeted;
        if stale {
            cx.notify();
        }
        if self.visible
            && (stale
                || self.vm.probed_keys.as_deref()
                    != Some(candidate_keys(&self.vm.candidates).as_slice()))
        {
            self.vm_probe(cx);
        }
    }

    /// Triggered by the user's "Find VMs" or "Refresh" button: always ends in a visible state
    /// (rows, or "No Mac VMs found on your nodes").
    pub(crate) fn vm_find(&mut self, cx: &mut Context<'_, Self>) {
        self.vm.searched = true;
        self.vm_probe(cx);
    }

    /// Asks every candidate for its screen status, within 1.5 s each, in parallel.
    pub(crate) fn vm_probe(&mut self, cx: &mut Context<'_, Self>) {
        self.vm.probe_gen = self.vm.probe_gen.wrapping_add(1);
        let generation = self.vm.probe_gen;
        let candidates = self.vm.candidates.clone();
        self.vm.probed_keys = Some(candidate_keys(&candidates));
        if candidates.is_empty() {
            self.vm.entries.clear();
            self.vm.probing = false;
            cx.notify();
            return;
        }
        self.vm.probing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let entries = probe_candidates(candidates).await;
            let _ = this.update(cx, |panel, cx| {
                if panel.vm.probe_gen != generation {
                    return;
                }
                panel.vm.probing = false;
                panel.vm.entries = entries;
                cx.notify();
            });
        })
        .detach();
    }

    /// Called when visibility changes: probes again on every show (a VM may have started since),
    /// and starts or stops the stream.
    pub(super) fn vm_visibility_changed(&mut self, cx: &mut Context<'_, Self>) {
        if self.visible && self.vm.selected.is_none() {
            self.vm_probe(cx);
        }
        if !self.visible {
            self.vm.searched = false;
            self.vm_set_capture(false, cx);
        }
        self.vm_sync_stream(cx);
        self.vm_announce_focus();
    }

    /// Opens `candidate`'s screen in the panel.
    pub(crate) fn vm_open(
        &mut self,
        candidate: ScreenCandidate,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if candidate.connection.is_none() {
            return;
        }
        if self.vm.selected.as_ref().map(|c| &c.key) != Some(&candidate.key) {
            self.vm_stop_stream(cx);
        }
        self.vm.selected = Some(candidate);
        self.vm.note = None;
        self.vm_sync_stream(cx);
        window.focus(&self.vm.focus, cx);
        self.vm_track_focus(window);
        cx.notify();
    }

    /// Closes the VM screen and returns to the lists.
    pub(crate) fn vm_close(&mut self, cx: &mut Context<'_, Self>) {
        self.vm_set_capture(false, cx);
        self.vm_stop_stream(cx);
        self.vm.selected = None;
        self.vm.note = None;
        self.vm_announce_focus();
        cx.notify();
    }

    fn vm_stop_stream(&mut self, _cx: &mut Context<'_, Self>) {
        self.vm.stream_gen = self.vm.stream_gen.wrapping_add(1);
        self.vm.held_keys.clear();
        self.vm.held_buttons.clear();
        self.vm.paste_pending = None;
        self.vm.copy_pending = None;
        self.vm.stream_tasks.clear();
        if let Some(mut stream) = self.vm.stream.take() {
            stream.stop();
        }
        self.vm.frame = None;
        self.vm.frame_epoch = None;
        self.vm.configured = false;
        self.vm.requested_size = None;
        self.vm.config = None;
        self.vm.hello = None;
        self.vm.status = VmStatus::Connecting(None);
        self.vm_announce_focus();
    }

    /// Runs the stream exactly while the panel shows a selected VM.
    fn vm_sync_stream(&mut self, cx: &mut Context<'_, Self>) {
        let desired = self.visible.then(|| self.vm.selected.clone()).flatten();
        let running = self.vm.stream.as_ref().map(|s| s.key.clone());
        if desired.as_ref().map(|c| &c.key) == running.as_ref() {
            return;
        }
        self.vm_stop_stream(cx);
        let Some(target) = desired else {
            return;
        };
        let Some(connection) = target.connection.clone() else {
            return;
        };
        self.vm.stream_gen = self.vm.stream_gen.wrapping_add(1);
        let generation = self.vm.stream_gen;
        let (handle, receivers) = start_vm_stream(&target, connection);
        self.vm.stream = Some(handle);

        let slot = receivers.surface_slot;
        let mut wake = receivers.frame_wake_rx;
        let frames = cx.spawn(async move |this, cx| {
            while wake.recv().await.is_some() {
                let Some(frame) = slot.take() else {
                    continue;
                };
                let keep = this
                    .update(cx, |panel, cx| {
                        if panel.vm.stream_gen != generation {
                            return false;
                        }
                        // A late frame of a layout the helper already left is not shown.
                        if is_stale_frame(frame.epoch, panel.vm.config.as_ref()) {
                            return true;
                        }
                        // The previous buffer goes back to the decoder's pool once GPUI's last
                        // frame that drew it is done with it.
                        panel.vm.frame = Some(frame.frame);
                        panel.vm.frame_epoch = Some(frame.epoch);
                        panel.vm_announce_focus();
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        });

        let mut events = receivers.events_rx;
        let events = cx.spawn(async move |this, cx| {
            while let Some(event) = events.recv().await {
                let keep = this
                    .update(cx, |panel, cx| {
                        if panel.vm.stream_gen != generation {
                            return false;
                        }
                        panel.vm_apply_event(event, cx);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        });
        self.vm.stream_tasks = vec![frames, events];
    }

    pub(super) fn vm_apply_event(&mut self, event: VmEvent, cx: &mut Context<'_, Self>) {
        match event {
            VmEvent::Status(status) => {
                if matches!(status, VmStatus::Connecting(_) | VmStatus::Disconnected(_)) {
                    // A new socket starts with nothing held or asked for.
                    self.vm.held_keys.clear();
                    self.vm.held_buttons.clear();
                    self.vm.paste_pending = None;
                    self.vm.copy_pending = None;
                    self.vm.configured = false;
                    self.vm.requested_size = None;
                    // The next socket numbers its epochs afresh; input waits for its config
                    // and a frame of it.
                    self.vm.config = None;
                    self.vm.frame_epoch = None;
                }
                self.vm.status = status;
            }
            VmEvent::Hello(hello) => {
                let gained_control =
                    hello.control_granted && !self.vm.hello.is_some_and(|h| h.control_granted);
                self.vm.hello = Some(hello);
                // A new socket starts on the helper's own display; ask for the chosen mode.
                // Without the lease only the encoding is asked for, and the display follows
                // the chosen mode once this client takes control.
                if !self.vm.configured || gained_control {
                    self.vm.configured = true;
                    self.vm.requested_size = None;
                    self.vm_send_mode(cx);
                }
            }
            VmEvent::Config(config) => {
                // Coordinates from the old epoch are dropped by the helper, which releases
                // everything; forget what was held here too.
                self.vm.held_keys.clear();
                self.vm.held_buttons.clear();
                if self.vm.mode == VmDisplayMode::Dynamic
                    && self.vm.requested_size.is_some()
                    && config.mode.is_none()
                {
                    self.vm.note = Some(
                        "Factory Portal on this VM cannot resize its display, so it is fitted instead."
                            .to_owned(),
                    );
                }
                self.vm.config = Some(config);
            }
            // Only the answer to this session's pending Copy; anything else is ignored.
            VmEvent::Clipboard(text) => {
                if self.vm.copy_pending.take().is_some() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.vm.note = Some("Copied the VM's clipboard to this Mac.".to_owned());
                }
            }
            VmEvent::ClipboardAck => {
                if let Some((_, key_mods)) = self.vm.paste_pending.take() {
                    self.vm_tap("v", key_mods);
                }
            }
            VmEvent::VideoIssue(message) => self.vm.note = Some(message),
            VmEvent::ServerError { code, message } => {
                self.vm.note = Some(format!("{message} ({code})"));
            }
        }
        self.vm_announce_focus();
    }

    /// Whether the session is connected (input may still wait for an epoch).
    fn vm_connected(&self) -> bool {
        matches!(
            self.vm.status,
            VmStatus::Connected | VmStatus::TccRequired(_)
        )
    }

    /// What decides whether the viewer counts as focused for the Annotator.
    pub(super) fn vm_focus_gate(&self) -> FocusGate {
        FocusGate {
            in_key_window: self.vm.in_key_window,
            showing: self.visible && self.vm.selected.is_some(),
            connected: self.vm_connected(),
            epoch: self.vm_epoch(),
        }
    }

    /// Posts the viewer's focus to the Annotator when it changed.
    pub(super) fn vm_announce_focus(&mut self) {
        let focused = self.vm_focus_gate().focused();
        self.vm.announce(focused);
    }

    /// Reads whether the viewport has focus in the key window, after a focus, blur or window
    /// activation change, and announces the result.
    pub(super) fn vm_track_focus(&mut self, window: &Window) {
        self.vm.in_key_window = self.vm.focus.is_focused(window) && window.is_window_active();
        self.vm_announce_focus();
    }

    /// Taps a chord the Annotator handed back on the VM: one key press, down then up, while
    /// the viewer is focused on a connected session; ignored otherwise. Capture shortcuts and
    /// the safe-key list do not apply: the user pressed the Annotator's own hotkey.
    pub(super) fn vm_forward_hotkey(&self, info: &UserInfo) {
        if let Some(chord) = self.vm_focus_gate().forward(info) {
            self.vm_tap(chord.key, chord.mods);
        }
    }

    fn vm_send(&self, message: ScreenClientMessage) -> bool {
        #[cfg(test)]
        self.vm.sent.borrow_mut().push(message.clone());
        self.vm.stream.as_ref().is_some_and(|s| s.send(message))
    }

    /// Sends a release (`release_all`, a key up, a button up). One that cannot be sent may
    /// leave input held on the VM, so the socket is dropped and the server releases it all.
    fn vm_send_release(&self, message: ScreenClientMessage) {
        if !self.vm_send(message)
            && let Some(stream) = self.vm.stream.as_ref()
        {
            stream.fail_socket();
        }
    }

    /// The epoch input goes out with, or `None` while it must not: no `config` yet, or the
    /// frame on screen is not of the current one.
    fn vm_epoch(&self) -> Option<u64> {
        input_epoch(self.vm.config.as_ref(), self.vm.frame_epoch)
    }

    /// Whether this client holds the control lease, so may change the Mac's display.
    fn vm_controls(&self) -> bool {
        self.vm.hello.is_some_and(|h| h.control_granted)
    }

    /// Sends text macOS finished composing, and drops what it was composing.
    fn vm_insert_text(&mut self, text: &str, cx: &mut Context<'_, Self>) {
        self.vm.marked.clear();
        if let Some(epoch) = self.vm_epoch()
            && !text.is_empty()
        {
            self.vm_send(ScreenClientMessage::Text {
                epoch,
                text: text.to_owned(),
            });
        }
        cx.notify();
    }

    /// Releases every key and button on the VM.
    pub(crate) fn vm_release_input(&mut self, _cx: &mut Context<'_, Self>) {
        self.vm.held_keys.clear();
        self.vm.held_buttons.clear();
        self.vm.marked.clear();
        self.vm_send_release(ScreenClientMessage::ReleaseAll);
    }

    /// Turns Capture shortcuts on or off. Off releases every key.
    pub(crate) fn vm_set_capture(&mut self, on: bool, cx: &mut Context<'_, Self>) {
        if self.vm.capture == on {
            return;
        }
        self.vm.capture = on;
        if on {
            let panel = cx.entity().downgrade();
            let focus = self.vm.focus.clone();
            self.vm.intercept = Some(cx.intercept_keystrokes(move |event, window, cx| {
                if !focus.is_focused(window) {
                    return;
                }
                let keystroke = event.keystroke.clone();
                let handled = panel
                    .update(cx, |panel, cx| panel.vm_key_down(&keystroke, cx))
                    .unwrap_or(false);
                if handled {
                    cx.stop_propagation();
                }
            }));
        } else {
            self.vm.intercept = None;
            self.vm_release_input(cx);
        }
        cx.notify();
    }

    /// Taps `key` (down, then up) with `key_mods`.
    fn vm_tap(&self, key: &str, key_mods: u32) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        self.vm_send(ScreenClientMessage::Key {
            epoch,
            phase: KeyPhase::Down,
            key: key.to_owned(),
            mods: key_mods,
        });
        self.vm_send_release(ScreenClientMessage::Key {
            epoch,
            phase: KeyPhase::Up,
            key: key.to_owned(),
            mods: key_mods,
        });
    }

    /// Sends the host clipboard text, then `Cmd+V` once the VM confirms it.
    pub(crate) fn vm_paste(&mut self, key_mods: u32, cx: &mut Context<'_, Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        match clipboard_payload(text) {
            Err(message) => self.vm.note = Some(message),
            Ok(None) => self.vm_tap("v", key_mods),
            Ok(Some(text)) => {
                if !self.vm_send(ScreenClientMessage::SetClipboard { text }) {
                    self.vm.note = Some("Not connected; nothing pasted.".to_owned());
                    cx.notify();
                    return;
                }
                self.vm.paste_nonce = self.vm.paste_nonce.wrapping_add(1);
                let nonce = self.vm.paste_nonce;
                self.vm.paste_pending = Some((nonce, key_mods));
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(CLIPBOARD_ACK_TIMEOUT).await;
                    let _ = this.update(cx, |panel, cx| {
                        if panel.vm.paste_pending.is_some_and(|(n, _)| n == nonce) {
                            panel.vm.paste_pending = None;
                            panel.vm.note = Some(
                                "The VM did not confirm the clipboard; nothing pasted.".to_owned(),
                            );
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// Asks the VM for its clipboard; the answer goes to the host clipboard.
    pub(crate) fn vm_copy(&mut self, cx: &mut Context<'_, Self>) {
        if !self.vm_send(ScreenClientMessage::GetClipboard) {
            self.vm.note = Some("Not connected.".to_owned());
            cx.notify();
            return;
        }
        self.vm.paste_nonce = self.vm.paste_nonce.wrapping_add(1);
        let nonce = self.vm.paste_nonce;
        self.vm.copy_pending = Some(nonce);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(CLIPBOARD_REPLY_TIMEOUT)
                .await;
            let _ = this.update(cx, |panel, _cx| {
                if panel.vm.copy_pending == Some(nonce) {
                    panel.vm.copy_pending = None;
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn vm_chord(&self, modifier: &str, mod_bit: u32, key: &str) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        for message in chord_messages(epoch, modifier, mod_bit, key) {
            if matches!(
                message,
                ScreenClientMessage::Key {
                    phase: KeyPhase::Up,
                    ..
                }
            ) {
                self.vm_send_release(message);
            } else {
                self.vm_send(message);
            }
        }
    }

    /// Switches between Dynamic and Fit and asks the VM for it.
    pub(super) fn vm_set_mode(&mut self, mode: VmDisplayMode, cx: &mut Context<'_, Self>) {
        if self.vm.mode == mode {
            return;
        }
        self.vm.mode = mode;
        self.vm.note = None;
        self.vm.requested_size = None;
        self.vm_send_mode(cx);
        cx.notify();
    }

    /// The viewport's size in points, as Dynamic asks for it.
    fn vm_viewport_size(&self) -> Option<(u32, u32)> {
        let bounds = self.vm.viewport.get()?;
        Some(dynamic_size(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        ))
    }

    /// Asks the live socket for the chosen mode at once: Fit, or Dynamic at the viewport's
    /// current size (once it has one; the next layout sends it otherwise). Without the control
    /// lease only Fit's encoding is asked for: the display is the controller's to change.
    fn vm_send_mode(&mut self, cx: &mut Context<'_, Self>) {
        let control = self.vm_controls();
        let size = match self.vm.mode {
            VmDisplayMode::Dynamic if control => match self.vm_viewport_size() {
                Some(size) => Some(size),
                None => return,
            },
            VmDisplayMode::Dynamic | VmDisplayMode::Fit => None,
        };
        if let Some(message) = configure_message(self.vm.mode, size, control)
            && self.vm_send(message)
        {
            self.vm.requested_size = size;
        }
        cx.notify();
    }

    /// The viewport changed size. In Dynamic, once it keeps a size for [`RESIZE_DEBOUNCE`]
    /// that is far enough from the last one asked for, the Mac's display follows it.
    pub(super) fn vm_viewport_resized(&mut self, cx: &mut Context<'_, Self>) {
        if self.vm.mode != VmDisplayMode::Dynamic || !self.vm.configured || !self.vm_controls() {
            return;
        }
        let Some(size) = self.vm_viewport_size() else {
            return;
        };
        if !is_resize(self.vm.requested_size, size) {
            return;
        }
        self.vm.resize_nonce = self.vm.resize_nonce.wrapping_add(1);
        let nonce = self.vm.resize_nonce;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_DEBOUNCE).await;
            let _ = this.update(cx, |panel, cx| {
                if panel.vm.resize_nonce != nonce
                    || panel.vm.mode != VmDisplayMode::Dynamic
                    || !panel.vm.configured
                    || !panel.vm_controls()
                {
                    return;
                }
                if let Some(size) = panel.vm_viewport_size()
                    && is_resize(panel.vm.requested_size, size)
                {
                    panel.vm_send_mode(cx);
                }
            });
        })
        .detach();
    }

    /// Handles a key press on the focused viewport. True when it went to the VM.
    ///
    /// Printable text is left unhandled: macOS then composes it and hands the result to
    /// [`EntityInputHandler::replace_text_in_range`]. A keystroke's own `key_char` is not
    /// composed: for `Option+E` it is the accent and a no-break space, so `é` would arrive
    /// as `´ e`.
    pub(super) fn vm_key_down(
        &mut self,
        keystroke: &Keystroke,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(epoch) = self.vm_epoch() else {
            return false;
        };
        match route_key_down(keystroke, self.vm.capture) {
            KeyRoute::Host | KeyRoute::Text(_) => false,
            KeyRoute::Key {
                key,
                mods: key_mods,
            } => {
                self.vm.held_keys.press(&key);
                self.vm_send(ScreenClientMessage::Key {
                    epoch,
                    phase: KeyPhase::Down,
                    key,
                    mods: key_mods,
                });
                true
            }
            KeyRoute::Paste { mods: key_mods } => {
                self.vm_paste(key_mods, cx);
                true
            }
        }
    }

    fn vm_on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        // With capture on, the interceptor already handled it.
        if self.vm.capture || !self.vm.focus.is_focused(window) {
            return;
        }
        if self.vm_key_down(&event.keystroke, cx) {
            cx.stop_propagation();
        }
    }

    fn vm_on_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.vm.focus.is_focused(window) {
            return;
        }
        let key = event.keystroke.key.to_ascii_lowercase();
        if !self.vm.held_keys.release(&key) {
            return;
        }
        if let Some(epoch) = self.vm_epoch() {
            self.vm_send_release(ScreenClientMessage::Key {
                epoch,
                phase: KeyPhase::Up,
                key,
                mods: mods_of(&event.keystroke.modifiers),
            });
        }
        cx.stop_propagation();
    }

    fn vm_on_modifiers(&mut self, event: &ModifiersChangedEvent, cx: &mut Context<'_, Self>) {
        if self.vm.capture && is_capture_exit_chord(&event.modifiers) {
            self.vm_set_capture(false, cx);
        }
    }

    fn vm_point(&self, position: Point<Pixels>, clamp: bool) -> Option<(f32, f32)> {
        let viewport = self.vm.viewport.get()?;
        let aspect = self.vm.config?.aspect();
        map_window_point_to_screen(
            f32::from(position.x),
            f32::from(position.y),
            frame_rect(viewport),
            aspect,
            clamp,
        )
        .map(|(x, y)| (x as f32, y as f32))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the pointer message's fields"
    )]
    fn vm_pointer(
        &self,
        kind: PointerKind,
        (x, y): (f32, f32),
        button: Option<ScreenButton>,
        click_count: Option<u8>,
        scroll: Option<(f32, f32, bool)>,
        modifiers: &gpui_kit::Modifiers,
        epoch: u64,
    ) {
        let message = ScreenClientMessage::Pointer {
            epoch,
            kind,
            x,
            y,
            button,
            click_count,
            dx: scroll.map(|s| s.0),
            dy: scroll.map(|s| s.1),
            precise: scroll.map(|s| s.2),
            mods: mods_of(modifiers),
        };
        if kind == PointerKind::Up {
            self.vm_send_release(message);
        } else {
            self.vm_send(message);
        }
    }

    fn vm_on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.vm.focus, cx);
        let (Some(button), Some(epoch)) = (screen_button(event.button), self.vm_epoch()) else {
            return;
        };
        let Some(point) = self.vm_point(event.position, false) else {
            return;
        };
        if !self.vm.held_buttons.contains(&button) {
            self.vm.held_buttons.push(button);
        }
        let clicks = u8::try_from(event.click_count.clamp(1, 255)).unwrap_or(1);
        self.vm_pointer(
            PointerKind::Down,
            point,
            Some(button),
            Some(clicks),
            None,
            &event.modifiers,
            epoch,
        );
        cx.stop_propagation();
    }

    fn vm_on_mouse_up(&mut self, event: &MouseUpEvent, _cx: &mut Context<'_, Self>) {
        let (Some(button), Some(epoch)) = (screen_button(event.button), self.vm_epoch()) else {
            return;
        };
        if !self.vm.held_buttons.contains(&button) {
            return;
        }
        self.vm.held_buttons.retain(|b| *b != button);
        let Some(point) = self.vm_point(event.position, true) else {
            return;
        };
        let clicks = u8::try_from(event.click_count.clamp(1, 255)).unwrap_or(1);
        self.vm_pointer(
            PointerKind::Up,
            point,
            Some(button),
            Some(clicks),
            None,
            &event.modifiers,
            epoch,
        );
    }

    fn vm_on_mouse_move(&mut self, event: &MouseMoveEvent) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        // Hover outside the frame is ignored; a drag is clamped to its edge.
        let dragging = event.pressed_button.is_some() && !self.vm.held_buttons.is_empty();
        let Some(point) = self.vm_point(event.position, dragging) else {
            return;
        };
        self.vm_pointer(
            PointerKind::Move,
            point,
            None,
            None,
            None,
            &event.modifiers,
            epoch,
        );
    }

    fn vm_on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<'_, Self>) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        let Some(point) = self.vm_point(event.position, false) else {
            return;
        };
        let (dx, dy, precise) = match event.delta {
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y), true),
            ScrollDelta::Lines(delta) => (delta.x, delta.y, false),
        };
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        self.vm_pointer(
            PointerKind::Scroll,
            point,
            None,
            None,
            Some((dx, dy, precise)),
            &event.modifiers,
            epoch,
        );
        cx.stop_propagation();
    }

    /// The **Virtual Machines** section above the device list, or `None` while there is
    /// nothing to show.
    pub(super) fn render_vm_section(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        if self.vm.entries.is_empty() && !self.vm.probing && !self.vm.searched {
            return None;
        }
        let tokens = &self.tokens;
        let entity = cx.entity();
        let fg = to_hsla(tokens.foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let divider = to_hsla(tokens.shell_divider);

        let mut card = v_flex()
            .w_full()
            .overflow_hidden()
            .rounded(px(12.0))
            .border_1()
            .border_color(chrome::alpha(tokens.border, 0.70))
            .bg(to_hsla(tokens.shell_card));
        if self.vm.entries.is_empty() {
            let (id, a11y_id, text) = if self.vm.probing {
                (
                    "vm-probing-state",
                    "panel.device.vm-probing",
                    "Looking for Mac VMs with screen sharing…",
                )
            } else {
                (
                    "vm-empty-state",
                    "panel.device.vm-empty",
                    "No Mac VMs found on your nodes",
                )
            };
            card = card.child(
                div()
                    .id(id)
                    .a11y(gpui_kit::Role::Status, a11y_id, text)
                    .px(px(12.0))
                    .py(px(12.0))
                    .text_size(px(XS_TEXT_PX))
                    .line_height(px(XS_LINE_HEIGHT_PX))
                    .text_color(muted)
                    .child(text)
                    .test_support(),
            );
        }
        for (idx, entry) in self.vm.entries.iter().enumerate() {
            let candidate = entry.candidate.clone();
            let slug = vm_slug(&candidate.key);
            match &entry.outcome {
                VmProbeOutcome::Usable(status) => {
                    let mut subtitle =
                        vec![candidate.host.clone().unwrap_or_else(|| "Orbit".to_owned())];
                    if candidate.current {
                        subtitle.push("this thread".to_owned());
                    }
                    subtitle.push(if status.socket_present {
                        "Screen ready".to_owned()
                    } else {
                        "Factory Portal not loaded".to_owned()
                    });
                    let entity_open = entity.clone();
                    card = card.child(
                        h_flex()
                            .id(SharedString::from(format!("vm-row-{slug}")))
                            .a11y_button(
                                SharedString::from(format!("panel.device.vm.{slug}")),
                                SharedString::from(format!("Open {} screen", candidate.label)),
                            )
                            .w_full()
                            .items_center()
                            .gap(px(12.0))
                            .px(px(12.0))
                            .py(px(10.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(to_hsla(tokens.shell_highlight)))
                            .when(idx > 0, |el| el.border_t_1().border_color(divider))
                            .on_click(move |_, window, cx| {
                                let candidate = candidate.clone();
                                entity_open.update(cx, |p, cx| p.vm_open(candidate, window, cx));
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .size(px(32.0))
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(CONTROL_RADIUS_PX))
                                    .border_1()
                                    .border_color(chrome::alpha(tokens.border, 0.60))
                                    .child(superhero_icon("superhero/desktop.svg", 16.0, muted)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(SM_TEXT_PX))
                                            .line_height(px(SM_LINE_HEIGHT_PX))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(entry.candidate.label.clone()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(XS_TEXT_PX))
                                            .line_height(px(XS_LINE_HEIGHT_PX))
                                            .text_color(muted)
                                            .child(subtitle.join(" · ")),
                                    ),
                            )
                            .child(superhero_icon("superhero/arrow-up-right.svg", 16.0, muted))
                            .test_support(),
                    );
                }
                VmProbeOutcome::Connecting | VmProbeOutcome::Rejected(_) => {
                    let reason = entry.outcome.reason_label().unwrap_or("No screen view");
                    let icon = if matches!(entry.outcome, VmProbeOutcome::Connecting) {
                        "superhero/spinner.svg"
                    } else {
                        "superhero/desktop.svg"
                    };
                    let mut detail = Vec::with_capacity(2);
                    if let Some(host) = &candidate.host {
                        detail.push(host.clone());
                    }
                    detail.push(reason.to_owned());
                    let detail_text = detail.join(" · ");
                    card = card.child(
                        h_flex()
                            .id(SharedString::from(format!("vm-row-{slug}")))
                            .a11y(
                                gpui_kit::Role::Status,
                                SharedString::from(format!("panel.device.vm.{slug}")),
                                SharedString::from(format!("{} · {reason}", candidate.label)),
                            )
                            .w_full()
                            .items_center()
                            .gap(px(10.0))
                            .px(px(12.0))
                            .py(px(7.0))
                            .when(idx > 0, |el| el.border_t_1().border_color(divider))
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .size(px(24.0))
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(CONTROL_RADIUS_PX))
                                    .border_1()
                                    .border_color(chrome::alpha(tokens.border, 0.40))
                                    .child(superhero_icon(icon, 13.0, muted.opacity(0.65))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(XS_TEXT_PX))
                                    .line_height(px(XS_LINE_HEIGHT_PX))
                                    .text_color(muted)
                                    .child(entry.candidate.label.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(XS_TEXT_PX))
                                    .line_height(px(XS_LINE_HEIGHT_PX))
                                    .text_color(muted.opacity(0.80))
                                    .child(detail_text),
                            )
                            .test_support(),
                    );
                }
            }
        }

        let entity_refresh = entity;
        let header = h_flex()
            .w_full()
            .items_center()
            .gap(px(8.0))
            .text_size(px(SM_TEXT_PX))
            .line_height(px(SM_LINE_HEIGHT_PX))
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted)
            .child(superhero_icon("superhero/desktop.svg", 16.0, muted))
            .child(div().flex_1().child("Virtual Machines"))
            .child(
                compact_outline_button(
                    "vm-refresh-list",
                    Some(if self.vm.probing {
                        "superhero/spinner.svg"
                    } else {
                        "superhero/refresh.svg"
                    }),
                    "Refresh",
                    tokens,
                    self.vm.probing,
                    move |_, _, cx| entity_refresh.update(cx, |p, cx| p.vm_find(cx)),
                )
                .test_support(),
            );

        Some(
            v_flex()
                .id("vm-section")
                .a11y_group("panel.device.vm-list", "Virtual Machines")
                .w_full()
                .gap(px(12.0))
                .child(header)
                .child(card)
                .test_support()
                .into_any_element(),
        )
    }

    /// The open VM's toolbar and live desktop.
    pub(super) fn render_vm_screen(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let Some(candidate) = self.vm.selected.as_ref() else {
            return div().into_any_element();
        };
        let tokens = &self.tokens;
        let entity = cx.entity();
        let muted = to_hsla(tokens.muted_foreground);
        let connected = matches!(
            self.vm.status,
            VmStatus::Connected | VmStatus::TccRequired(_)
        );
        let has_input = connected && self.vm.config.is_some();

        let dot_color = match &self.vm.status {
            VmStatus::Connected => to_hsla(tokens.success),
            VmStatus::Connecting(_) => to_hsla(tokens.warning),
            VmStatus::TccRequired(_) => to_hsla(tokens.destructive),
            VmStatus::Disconnected(_) => muted,
        };
        let status_label = self.vm.status.label();

        let button = |id: &'static str,
                      label: &'static str,
                      disabled: bool,
                      f: fn(&mut DevicePanel, &mut Context<'_, DevicePanel>)| {
            let entity = entity.clone();
            outline_xs_button(id, label, tokens, disabled, move |_, _, cx| {
                entity.update(cx, f);
            })
            .test_support()
        };

        let mut left = h_flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .truncate()
                    .text_size(px(SM_TEXT_PX))
                    .line_height(px(SM_LINE_HEIGHT_PX))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(to_hsla(tokens.foreground))
                    .child(candidate.label.clone()),
            );
        if let Some(host) = candidate.host.as_ref() {
            left = left.child(
                div()
                    .flex_shrink_0()
                    .px(px(6.0))
                    .rounded(px(PILL_RADIUS_PX))
                    .border_1()
                    .border_color(chrome::alpha(tokens.border, 0.70))
                    .text_size(px(XS_TEXT_PX))
                    .line_height(px(XS_LINE_HEIGHT_PX))
                    .text_color(muted)
                    .child(host.clone()),
            );
        }
        left = left.child(
            h_flex()
                .id("vm-status")
                .a11y(
                    gpui_kit::Role::Status,
                    "panel.device.vm-status",
                    status_label.clone(),
                )
                .flex_shrink_0()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .size(px(8.0))
                        .rounded(px(PILL_RADIUS_PX))
                        .bg(dot_color),
                )
                .child(
                    div()
                        .text_size(px(XS_TEXT_PX))
                        .line_height(px(XS_LINE_HEIGHT_PX))
                        .text_color(muted)
                        .child(status_label),
                )
                .test_support(),
        );

        let capture_on = self.vm.capture;
        let capture_pill = {
            let entity = entity.clone();
            let bg = if capture_on {
                to_hsla(tokens.primary)
            } else {
                chrome::alpha(tokens.foreground, 0.0)
            };
            let fg = if capture_on {
                to_hsla(tokens.primary_foreground)
            } else {
                to_hsla(tokens.foreground)
            };
            h_flex()
                .id("vm-capture-shortcuts")
                .a11y_switch("panel.device.vm-capture-shortcuts", "Capture shortcuts", capture_on)
                .flex_shrink_0()
                .h(px(XS_BUTTON_HEIGHT_PX))
                .px(px(9.0))
                .gap(px(4.0))
                .items_center()
                .rounded(px(PILL_RADIUS_PX))
                .border_1()
                .border_color(to_hsla(tokens.input))
                .bg(bg)
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(superhero_icon("superhero/keyboard.svg", 12.0, fg))
                .child(if capture_on { "Capturing · Ctrl+Opt to exit" } else { "Capture shortcuts" })
                .when(has_input, |el| {
                    el.cursor_pointer().on_click(move |_, window, cx| {
                        entity.update(cx, |p, cx| {
                            let on = !p.vm.capture;
                            p.vm_set_capture(on, cx);
                            if on {
                                window.focus(&p.vm.focus, cx);
                            }
                        });
                    })
                })
                .when(!has_input, |el| el.opacity(0.64))
                .conn_tooltip(
                    "Send every shortcut, including Cmd+Q and Cmd+W, to the VM. Ctrl+Opt or clicking away exits.",
                    tokens,
                )
                .test_support()
        };

        let display_mode = {
            let segment = |id: &'static str,
                           label: &'static str,
                           mode: VmDisplayMode,
                           tooltip: &'static str| {
                let selected = self.vm.mode == mode;
                let entity = entity.clone();
                let (bg, fg) = if selected {
                    (to_hsla(tokens.primary), to_hsla(tokens.primary_foreground))
                } else {
                    (
                        chrome::alpha(tokens.foreground, 0.0),
                        to_hsla(tokens.foreground),
                    )
                };
                div()
                    .id(id)
                    .a11y_tab(
                        SharedString::from(format!("panel.device.{id}")),
                        label,
                        selected,
                    )
                    .flex_shrink_0()
                    .h_full()
                    .px(px(7.0))
                    .flex()
                    .items_center()
                    .rounded(px(CONTROL_RADIUS_PX - 1.0))
                    .bg(bg)
                    .text_color(fg)
                    .child(label)
                    .when(connected && !selected, |el| {
                        el.cursor_pointer().on_click(move |_, _, cx| {
                            entity.update(cx, |p, cx| p.vm_set_mode(mode, cx));
                        })
                    })
                    .conn_tooltip(tooltip, tokens)
                    .test_support()
            };
            h_flex()
                .id("vm-display-mode")
                .a11y_group("panel.device.vm-display-mode", "Display size")
                .flex_shrink_0()
                .h(px(XS_BUTTON_HEIGHT_PX))
                .p(px(1.0))
                .gap(px(1.0))
                .items_center()
                .rounded(px(CONTROL_RADIUS_PX))
                .border_1()
                .border_color(to_hsla(tokens.input))
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .font_weight(FontWeight::MEDIUM)
                .when(!connected, |el| el.opacity(0.64))
                .child(segment(
                    "vm-mode-dynamic",
                    "Dynamic",
                    VmDisplayMode::Dynamic,
                    "Resize the Mac's display to this panel, at 2x Retina",
                ))
                .child(segment(
                    "vm-mode-fit",
                    "Fit",
                    VmDisplayMode::Fit,
                    "Show the Mac's own 1440×900 display at 2x Retina, fitted to this panel",
                ))
                .test_support()
        };

        // Shrinks to the panel so its buttons wrap: at its full width (2x and Capturing make it
        // wider) Refresh and Disconnect sat past the panel's edge.
        let mut toolbar_actions = h_flex()
            .min_w_0()
            .max_w_full()
            .flex_wrap()
            .items_center()
            .gap(px(6.0));
        toolbar_actions = toolbar_actions
            .child(display_mode)
            .child(capture_pill)
            .child(button("vm-cmd-tab", "⌘Tab", !has_input, |p, _| {
                p.vm_chord("command", mods::COMMAND, "tab");
            }))
            .child(button("vm-cmd-space", "⌘Space", !has_input, |p, _| {
                p.vm_chord("command", mods::COMMAND, "space");
            }))
            .child(button("vm-paste", "Paste", !has_input, |p, cx| {
                p.vm_paste(mods::COMMAND, cx)
            }))
            .child(button("vm-copy", "Copy", !has_input, |p, cx| p.vm_copy(cx)))
            .child(button(
                "vm-refresh-keyframe",
                "Refresh",
                !connected,
                |p, _| {
                    p.vm_send(ScreenClientMessage::RequestKeyframe);
                },
            ));
        if self.vm.hello.is_some_and(|h| !h.control_granted) && connected {
            toolbar_actions =
                toolbar_actions.child(button("vm-take-control", "Take control", false, |p, _| {
                    p.vm_send(ScreenClientMessage::ClaimControl);
                }));
        }
        if matches!(
            self.vm.status,
            VmStatus::Disconnected(_) | VmStatus::Connecting(Some(_))
        ) {
            toolbar_actions =
                toolbar_actions.child(button("vm-reconnect", "Reconnect", false, |p, cx| {
                    if matches!(p.vm.status, VmStatus::Disconnected(_)) {
                        p.vm_stop_stream(cx);
                        p.vm_sync_stream(cx);
                    } else if let Some(stream) = p.vm.stream.as_ref() {
                        stream.reconnect_now();
                    }
                    cx.notify();
                }));
        }
        toolbar_actions =
            toolbar_actions.child(button("vm-disconnect", "Disconnect", false, |p, cx| {
                p.vm_close(cx)
            }));

        let toolbar = h_flex()
            .id("vm-toolbar")
            .a11y_group("panel.device.vm-toolbar", "VM screen toolbar")
            .w_full()
            .flex_shrink_0()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(to_hsla(tokens.shell_divider))
            .child(left)
            .child(toolbar_actions);

        let notice = match (&self.vm.status, self.vm.hello, self.vm.note.as_ref()) {
            (VmStatus::TccRequired(detail), _, _) => Some((detail.clone(), true)),
            (VmStatus::Disconnected(detail), _, _) => Some((detail.clone(), true)),
            (_, Some(hello), _) if hello.screen_locked => {
                Some(("The VM's screen is locked.".to_owned(), false))
            }
            (_, Some(hello), _) if hello.secure_input => Some((
                "A secure text field on the VM is blocking typed input.".to_owned(),
                false,
            )),
            (_, _, Some(note)) => Some((note.clone(), false)),
            _ => None,
        };

        let viewport_bounds = self.vm.viewport.clone();
        let input_focus = self.vm.focus.clone();
        let input_entity = entity.clone();
        let resize_entity = entity.clone();
        let surface = self.vm.frame.as_ref().map(PaintableFrame::new);
        let bounds_tracker = canvas(
            move |bounds, _window, cx| {
                let resized = viewport_bounds
                    .get()
                    .is_none_or(|old| old.size != bounds.size);
                viewport_bounds.set(Some(bounds));
                if resized {
                    cx.defer(move |cx| {
                        resize_entity.update(cx, |panel, cx| panel.vm_viewport_resized(cx));
                    });
                }
            },
            move |bounds, (), window, cx| {
                // The decoder's own buffer, fitted: Metal samples its planes directly.
                if let Some(surface) = surface {
                    surface.paint(bounds, window);
                }
                // Typed text reaches the VM through macOS text input, composed.
                window.handle_input(
                    &input_focus,
                    ElementInputHandler::new(bounds, input_entity),
                    cx,
                );
            },
        )
        .absolute()
        .inset_0()
        .size_full();

        let mut media = div()
            .relative()
            .flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .items_center()
            .justify_center()
            .child(bounds_tracker);
        if self.vm.frame.is_none() {
            let message = match &self.vm.status {
                VmStatus::Disconnected(detail) => detail.clone(),
                VmStatus::Connecting(Some(detail)) => format!("Connecting… {detail}"),
                _ => "Connecting to the VM's screen…".to_owned(),
            };
            media = media.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(SM_TEXT_PX))
                    .line_height(px(SM_LINE_HEIGHT_PX))
                    .text_color(muted)
                    .child(message),
            );
        }

        let mut viewport = div()
            .id("vm-screen-viewport")
            .a11y_group("panel.device.vm-screen", "Mac desktop")
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(to_hsla(tokens.background))
            .track_focus(&self.vm.focus)
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                this.vm_on_mouse_down(event, window, cx);
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, _cx| {
                this.vm_on_mouse_move(event);
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _window, cx| {
                this.vm_on_scroll(event, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.vm_on_key_down(event, window, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                this.vm_on_key_up(event, window, cx);
            }))
            .on_modifiers_changed(cx.listener(
                |this, event: &ModifiersChangedEvent, _window, cx| {
                    this.vm_on_modifiers(event, cx);
                },
            ));
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            viewport = viewport
                .on_mouse_up(
                    button,
                    cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                        this.vm_on_mouse_up(event, cx)
                    }),
                )
                .on_mouse_up_out(
                    button,
                    cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                        this.vm_on_mouse_up(event, cx)
                    }),
                );
        }
        viewport = viewport.child(media);

        let mut column = v_flex()
            .id("vm-screen")
            .relative()
            .flex_1()
            .min_h_0()
            .size_full()
            .child(toolbar);
        if let Some((message, is_error)) = notice {
            column = column.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .text_size(px(XS_TEXT_PX))
                    .line_height(px(XS_LINE_HEIGHT_PX))
                    .text_color(if is_error {
                        to_hsla(tokens.destructive)
                    } else {
                        muted
                    })
                    .child(message),
            );
        }
        column.child(viewport).into_any_element()
    }

    /// A small "Find VMs" button for the device list footer while no VM section is shown.
    pub(super) fn render_vm_refresh_hint(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        if !self.vm.entries.is_empty() || self.vm.probing || self.vm.searched {
            return None;
        }
        let entity = cx.entity();
        Some(
            outline_sm_button(
                "vm-find",
                Some("superhero/desktop.svg"),
                "Find VMs",
                &self.tokens,
                false,
                move |_, _, cx| entity.update(cx, |p, cx| p.vm_find(cx)),
            )
            .conn_tooltip("Look for running Mac VMs with screen sharing", &self.tokens)
            .test_support()
            .into_any_element(),
        )
    }
}

/// The viewport as a text input, so macOS composes what is typed into it: dead keys, input
/// methods, the emoji picker and press-and-hold accents. Only finished text goes to the VM;
/// composing text stays here. There is no document, so ranges index the composing text.
impl EntityInputHandler for DevicePanel {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.vm.marked.encode_utf16().collect();
        let clamped = range.start.min(utf16.len())..range.end.min(utf16.len());
        *adjusted = Some(clamped.clone());
        Some(String::from_utf16_lossy(&utf16[clamped]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<UTF16Selection> {
        let end = self.vm.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<std::ops::Range<usize>> {
        (!self.vm.marked.is_empty()).then(|| 0..self.vm.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        self.vm.marked.clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.vm_insert_text(text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        new_text.clone_into(&mut self.vm.marked);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<Bounds<Pixels>> {
        // The candidate window opens at the viewport's top left: the VM's caret is unknown.
        Some(Bounds {
            origin: element_bounds.origin,
            size: size(px(1.0), px(18.0)),
        })
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> bool {
        self.vm.selected.is_some() && self.vm.config.is_some()
    }
}

/// A decoded frame as the viewport's paint step draws it.
struct PaintableFrame {
    #[cfg(target_os = "macos")]
    buffer: conn_video::CFRetained<conn_video::CVPixelBuffer>,
    aspect: f32,
}

impl PaintableFrame {
    fn new(frame: &SurfaceFrame) -> Self {
        Self {
            #[cfg(target_os = "macos")]
            buffer: frame.pixel_buffer(),
            aspect: frame.width() as f32 / frame.height().max(1) as f32,
        }
    }

    /// Paints the frame fitted into `bounds` (`object-fit: contain`), the same rectangle
    /// pointer input maps to.
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window) {
        let rect = fitted_frame_rect(frame_rect(bounds), self.aspect);
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let fitted = Bounds {
            origin: point(px(rect.x), px(rect.y)),
            size: size(px(rect.width), px(rect.height)),
        };
        #[cfg(target_os = "macos")]
        window.paint_surface(fitted, self.buffer);
        #[cfg(not(target_os = "macos"))]
        let _ = (fitted, window);
    }
}

/// An AX/element id slug for an environment key (an Orbit id or a URL).
fn vm_slug(key: &str) -> String {
    let mut slug = String::with_capacity(key.len());
    for c in key.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_environment_keys() {
        assert_eq!(vm_slug("env_01ABC"), "env-01abc", "ids keep their letters");
        assert_eq!(
            vm_slug("https://vm.example:4100/"),
            "https-vm-example-4100",
            "URLs become dotted-id safe"
        );
    }
}
