//! The Devices panel's **Virtual Machines** list and the Mac desktop viewport.
//!
//! A browser-style toolbar shows the status dot, device name, Dynamic switch and Disconnect
//! above the live desktop. `conn-video` decodes it into `420f` `IOSurface`s, which the viewport
//! paints with `Window::paint_surface`, fitted with `conn_video::fit` without a CPU copy.
//!
//! Always 2× Retina. In **Dynamic** (the default) the Mac's display follows the viewport: a
//! size the viewport keeps for 200 ms, at least 8 pt from the last one asked for, becomes a
//! `configure` for a display of that many points at 2×, so the desktop fills the panel 1:1.
//! **Fit** streams the Mac's own 1440×900 pt display at 2× and letterboxes it.
//!
//! Input follows `conn_client::screen`: pointer coordinates are normalized to the fitted
//! frame; moves are sent on hover, not only while dragging (the client coalesces them).
//! Buttons 4 and 5 go as `back` and `forward` to a helper with `raw_input`.
//!
//! With `raw_input` and Accessibility, focusing the viewport captures the whole keyboard and
//! trackpad through an event tap ([`super::vm_capture`]); the path below then only sees what
//! other apps post. Without them, or when macOS refuses the tap, it is the whole input path.
//! Printable characters go as text, composed by macOS: the viewport is a text input
//! ([`EntityInputHandler`]), so dead keys (`Option+E`, then `E`), input methods and the
//! emoji picker send the finished text, as `insertText` delivers it. Named keys and shortcuts
//! go as keys with the full modifier set. While the viewport has focus and a usable input
//! epoch, a keystroke interceptor routes shortcuts to the VM before Conn bindings run.
//! `Cmd+V` sends the host text and waits for `clipboard_ack` before the keystroke. After
//! `Cmd+C` goes up, the viewer gives the guest time to copy, then requests its clipboard.
//! Blur, window deactivation, hide, VM switch and disconnect cancel pending clipboard work
//! and send `release_all`. A failed release drops the socket so the server releases everything.
//!
//! The Annotator's capture hotkey is system-wide, so macOS gives it to the host's Annotator
//! first. While the viewport has focus in the key window on a session that takes input, the
//! view says so with a distributed notification, and taps the chord the Annotator hands back on
//! the VM ([`super::vm_hotkey`]).
//!
//! The viewer closes when its target leaves the Hub’s ready list.
//!
//! Each `(environment, thread)` remembers the screen it opened, in memory only; the window keeps
//! one session. When the viewer hides (another tab or thread, a closed panel) a connected session
//! is parked instead of closed: input is released and cancelled, a helper whose `hello` reports
//! `pause` is paused, and nothing is decoded or painted while the socket, its pings and UDP
//! reports go on. Showing the same target within [`PARK_TIMEOUT`] resumes it (`resume`, or a
//! keyframe request to an older helper); input waits for a frame relayed after the resume to be
//! painted. The
//! park ends with a clean disconnect after [`PARK_TIMEOUT`] or when the socket closes; a hidden
//! viewer never reconnects or takes the screen back by itself.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use conn_client::screen::{
    KeyPhase, MouseButton as ScreenButton, PointerKind, ScreenClientMessage, mods,
};
use conn_state::PanelOwner;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, CONTROL_RADIUS_PX, ConnTooltipExt as _, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::controls::{disabled_pill_switch, pill_switch_labeled};
use conn_ui::icons::superhero_icon;
use conn_video::distributed::{self, UserInfo};
use conn_video::event_tap::TapOutput;
use conn_video::fit::{FrameRect, fitted_frame_rect, map_window_point_to_screen};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler,
    FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyUpEvent, Keystroke, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, ParentElement, Pixels,
    Point, ScrollDelta, ScrollEvent, SharedString, Styled, Subscription, Task, UTF16Selection,
    Window, canvas, div, point, px, size,
};

use super::DevicePanel;
use super::ui::{
    PILL_RADIUS_PX, SM_LINE_HEIGHT_PX, SM_TEXT_PX, compact_outline_button, outline_sm_button,
};
use super::vm_capture::{Capture, PERMISSION_LABEL, place_viewport};
use super::vm_hotkey::{FORWARD_NOTIFICATION, FocusAnnouncer, FocusGate};
use super::vm_paste::{CLIPBOARD_WRITE_ERRORS, PasteKey, PasteQueue, Write};
use super::vm_stream::{
    HeldKeys, KeyRoute, PARK_TIMEOUT, RESIZE_DEBOUNCE, ScreenTarget, VmConfig, VmDisplayMode,
    VmEvent, VmFrame, VmHello, VmStatus, VmStreamHandle, clipboard_payload, configure_message,
    diagnostic, dynamic_size, input_epoch, is_resize, is_stale_frame, mods_of, route_key_down,
    start_vm_stream,
};
use super::vm_stream_stats::{FrameStamp, REPORT_INTERVAL, VmStreamStats};

/// How long Paste waits for `clipboard_ack` before giving up on the keystroke.
const CLIPBOARD_ACK_TIMEOUT: Duration = Duration::from_millis(1500);
/// Allow the guest application to update its pasteboard after Cmd+C.
const COPY_DELAY: Duration = Duration::from_millis(250);
/// How long Copy waits for the VM's clipboard before a late reply is ignored.
const CLIPBOARD_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
/// The lock notice. The target is a VM or a host Mac.
pub(super) const SCREEN_LOCKED: &str = "The remote Mac's screen is locked.";

/// The Virtual Machines list and the open VM screen, kept on [`DevicePanel`].
pub(super) struct VmState {
    entries: Vec<ScreenTarget>,
    /// Set when the user clicked "Find VMs" or "Refresh", so an empty result ends in a visible
    /// "No Mac VMs found on your nodes" state instead of disappearing silently.
    pub(super) searched: bool,

    /// The screen the shown `(environment, thread)` opened.
    pub(super) selected: Option<ScreenTarget>,
    /// Whose screen `selected` is.
    owner: Option<PanelOwner>,
    /// The screens other `(environment, thread)`s opened, while another one is shown.
    remembered: HashMap<Option<PanelOwner>, ScreenTarget>,
    pub(super) stream: Option<VmStreamHandle>,
    /// Targets whose session ended for good (taken over, revoked, refused, closed while
    /// parked), by key, with why: only Reconnect or opening it again connects to one, however
    /// many other targets were shown since. A park that expired is not here.
    ended: HashMap<String, String>,
    /// Ends a parked session after [`PARK_TIMEOUT`]; dropped when it resumes or stops.
    park_expiry: Option<Task<()>>,
    /// The tasks that read the session's frames and events. Dropped on this thread before the
    /// session stops, so its end never wakes a GPUI task from a tokio thread.
    stream_tasks: Vec<Task<()>>,
    stream_gen: u64,
    pub(super) status: VmStatus,
    /// The newest decoded frame: the decoder's own pixel buffer, painted as it is.
    pub(super) frame: Option<VmFrame>,
    stats: Rc<RefCell<VmStreamStats>>,
    /// The epoch of the `config` of the frame last painted for this session since its last
    /// resume. Input waits until it is the current `config`'s, so it never lands on a layout
    /// the user does not see yet, nor on a desktop that changed while it was parked.
    pub(super) frame_epoch: Option<u64>,
    /// The `(epoch, generation)` the viewport last painted; paint hands a new one to the panel.
    painted: Rc<Cell<Option<(u64, u64)>>>,
    pub(super) config: Option<VmConfig>,
    pub(super) hello: Option<VmHello>,
    pub(super) mode: VmDisplayMode,
    /// Whether this socket was asked for the chosen mode yet (again after a reconnect).
    pub(super) configured: bool,
    /// The display size Dynamic last asked this socket for, in points.
    pub(super) requested_size: Option<(u32, u32)>,
    /// Bumped by each viewport resize; a debounced resize only sends if it is still the newest.
    resize_nonce: u64,
    pub(super) note: Option<String>,
    pub(super) focus: FocusHandle,
    pub(super) viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    held_keys: HeldKeys,
    held_buttons: Vec<ScreenButton>,
    clipboard_nonce: u64,
    /// Pastes of both input paths, in step with this socket's clipboard writes.
    pub(super) pastes: PasteQueue,
    pub(super) copy_delay: Option<Task<()>>,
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
    /// Full keyboard capture, and the task that hands its output to the panel.
    pub(super) capture: Capture,
    _tap_task: Task<()>,
    _bounds: Subscription,
    _blur: Option<Subscription>,
    _focus: Option<Subscription>,
    _activation: Option<Subscription>,
    /// What a test session would have sent, and the focus announcements it would have posted.
    #[cfg(test)]
    pub(super) sent: Rc<std::cell::RefCell<Vec<ScreenClientMessage>>>,
    #[cfg(test)]
    pub(super) announced: Vec<bool>,
}

impl std::fmt::Debug for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmState")
            .field("entries", &self.entries.len())
            .field("selected", &self.selected.as_ref().map(ScreenTarget::key))
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl VmState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<'_, DevicePanel>) -> Self {
        let focus = cx.focus_handle();
        let blur = cx.on_blur(&focus, window, |panel, window, _cx| {
            panel.vm_track_focus(window);
        });
        let focus_in = cx.on_focus(&focus, window, |panel, window, _cx| {
            panel.vm_track_focus(window);
        });
        let activation = cx.observe_window_activation(window, |panel, window, _cx| {
            panel.vm_track_focus(window);
        });
        let bounds = cx.observe_window_bounds(window, |panel, window, _cx| {
            panel.vm_update_viewport_on_screen(window);
        });
        // The tap calls back on its own thread; its output reaches the panel in order through
        // a channel, so the callback never waits for this thread.
        let (tap_tx, mut tap_rx) = futures::channel::mpsc::unbounded::<TapOutput>();
        let capture = Capture::new(Arc::new(move |output| {
            let _ = tap_tx.unbounded_send(output);
        }));
        let tap_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(output) = futures::StreamExt::next(&mut tap_rx).await {
                if this
                    .update_in(cx, |panel, window, cx| {
                        panel.vm_tap_output(output, window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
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
            entries: Vec::new(),
            searched: false,
            selected: None,
            owner: None,
            remembered: HashMap::new(),
            stream: None,
            ended: HashMap::new(),
            park_expiry: None,
            stream_tasks: Vec::new(),
            stream_gen: 0,
            status: VmStatus::Connecting(None),
            frame: None,
            stats: Rc::new(RefCell::new(VmStreamStats::new(Instant::now(), "none"))),
            frame_epoch: None,
            painted: Rc::new(Cell::new(None)),
            config: None,
            hello: None,
            mode: VmDisplayMode::default(),
            configured: false,
            requested_size: None,
            resize_nonce: 0,
            note: None,
            focus,
            viewport: Rc::new(Cell::new(None)),
            held_keys: HeldKeys::default(),
            held_buttons: Vec::new(),
            clipboard_nonce: 0,
            pastes: PasteQueue::default(),
            copy_delay: None,
            copy_pending: None,
            marked: String::new(),
            intercept: None,
            in_key_window: false,
            announcer: FocusAnnouncer::default(),
            forward,
            _forward_task: forward_task,
            capture,
            _tap_task: tap_task,
            _bounds: bounds,
            _blur: Some(blur),
            _focus: Some(focus_in),
            _activation: Some(activation),
            #[cfg(test)]
            sent: Rc::default(),
            #[cfg(test)]
            announced: Vec::new(),
        }
    }

    fn sort_entries(&mut self) {
        self.entries
            .sort_by_cached_key(|c| (!c.current(), c.label().to_ascii_lowercase()));
    }

    /// Input waits for the next painted frame again.
    pub(super) fn forget_shown(&mut self) {
        self.frame_epoch = None;
        self.painted.set(None);
    }

    /// Forget local input when focus or the socket goes away. Dropping the timer also
    /// prevents a queued copy from asking the next VM for its clipboard.
    pub(super) fn reset_input(&mut self) {
        self.held_keys.clear();
        self.held_buttons.clear();
        self.marked.clear();
        self.pastes.cancel_all();
        self.copy_delay = None;
        self.copy_pending = None;
        self.capture.forget_input();
    }

    /// Stops the socket (sending `release_all` first) and tells the Annotator the viewer lost
    /// focus. Panel teardown calls this.
    pub(super) fn shutdown(&mut self) {
        self.reset_input();
        self.capture.shutdown();
        self.intercept = None;
        self.forward = None;
        self.in_key_window = false;
        self.announce(false);
        self.stream_tasks.clear();
        self.park_expiry = None;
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

/// The protocol's button for a GPUI one. Buttons 4 and 5 need a helper with `raw_input`.
const fn screen_button(button: MouseButton, raw_input: bool) -> Option<ScreenButton> {
    match button {
        MouseButton::Left => Some(ScreenButton::Left),
        MouseButton::Right => Some(ScreenButton::Right),
        MouseButton::Middle => Some(ScreenButton::Middle),
        MouseButton::Navigate(NavigationDirection::Back) if raw_input => Some(ScreenButton::Back),
        MouseButton::Navigate(NavigationDirection::Forward) if raw_input => {
            Some(ScreenButton::Forward)
        }
        MouseButton::Navigate(_) => None,
    }
}

impl DevicePanel {
    /// Replace the list of ready Hub screens and close a viewer whose target disappeared.
    pub fn set_screen_candidates(
        &mut self,
        candidates: Vec<impl Into<ScreenTarget>>,
        cx: &mut Context<'_, Self>,
    ) {
        let candidates: Vec<_> = candidates.into_iter().map(Into::into).collect();
        if let Some(selected) = &self.vm.selected {
            if let Some(updated) = candidates.iter().find(|c| c.same_target(selected)) {
                self.vm.selected = Some(updated.clone());
            } else {
                self.vm_close(cx);
            }
        }
        // Another thread's screen follows the list the same way, and so does the session it
        // may have left parked.
        self.vm.remembered.retain(|_, target| {
            candidates
                .iter()
                .find(|c| c.same_target(target))
                .map(|updated| *target = updated.clone())
                .is_some()
        });
        if self
            .vm
            .stream
            .as_ref()
            .is_some_and(|stream| !candidates.iter().any(|c| c.key() == stream.key))
        {
            self.vm_stop_stream(cx);
        }
        self.vm
            .ended
            .retain(|key, _| candidates.iter().any(|c| c.key() == *key));
        self.vm.entries = candidates;
        self.vm.sort_entries();
        cx.notify();
    }

    pub(crate) fn vm_find(&mut self, cx: &mut Context<'_, Self>) {
        self.vm.searched = true;
        cx.emit(super::RefreshVirtualMachines);
        cx.notify();
    }

    /// Shows the screen `owner` opened while `shown`, remembering the one shown until now for
    /// its own `(environment, thread)`. Owner and visibility land together before the session
    /// follows them once: the same target stays or resumes, another one replaces it, and none
    /// (or a hidden panel) parks it.
    pub(super) fn vm_set_view(
        &mut self,
        owner: Option<PanelOwner>,
        shown: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.vm.owner == owner && self.screen_visible == shown {
            return;
        }
        if self.vm.owner != owner {
            let previous = std::mem::replace(&mut self.vm.owner, owner);
            if let Some(selected) = self.vm.selected.take() {
                self.vm.remembered.insert(previous, selected);
            }
            self.vm.selected = self.vm.remembered.remove(&self.vm.owner);
            if self.vm.selected.is_some() {
                self.vm_intercept_keys(cx);
            } else {
                self.vm.intercept = None;
            }
        }
        if self.screen_visible && !shown {
            self.vm.searched = false;
        }
        self.screen_visible = shown;
        self.vm_sync_stream(cx);
        self.vm_announce_focus();
    }

    /// Whose remembered screen the panel shows.
    #[must_use]
    pub fn screen_owner(&self) -> Option<&PanelOwner> {
        self.vm.owner.as_ref()
    }

    /// Routes shortcuts to the VM before Conn bindings run while the viewport has focus.
    fn vm_intercept_keys(&mut self, cx: &mut Context<'_, Self>) {
        let panel = cx.weak_entity();
        let focus = self.vm.focus.clone();
        self.vm.intercept = Some(cx.intercept_keystrokes(move |event, window, cx| {
            if focus.is_focused(window)
                && window.is_window_active()
                && panel
                    .update(cx, |panel, cx| panel.vm_key_down(&event.keystroke, cx))
                    .unwrap_or(false)
            {
                cx.stop_propagation();
            }
        }));
    }

    /// Opens `candidate`'s screen in the panel.
    pub(crate) fn vm_open(
        &mut self,
        candidate: impl Into<ScreenTarget>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let candidate = candidate.into();
        // Opening a target is the user's own reconnect.
        self.vm.ended.remove(&candidate.key());
        // The session another thread left on this target, parked or live, is kept.
        if !self
            .vm
            .stream
            .as_ref()
            .is_some_and(|stream| stream.key == candidate.key())
        {
            self.vm_stop_stream(cx);
            self.vm.status = VmStatus::Connecting(None);
            self.vm.note = None;
        }
        self.vm.selected = Some(candidate);
        self.vm_intercept_keys(cx);
        self.vm_capture_click();
        self.vm_sync_stream(cx);
        window.focus(&self.vm.focus, cx);
        self.vm_track_focus(window);
        cx.notify();
    }

    /// Closes the VM screen and returns to the lists.
    /// Explicit Disconnect clears only the shown thread's screen; another thread that opened
    /// the same target connects afresh when it shows it.
    pub(crate) fn vm_close(&mut self, cx: &mut Context<'_, Self>) {
        self.vm.intercept = None;
        let selected = self.vm.selected.take().map(|target| target.key());
        if self
            .vm
            .stream
            .as_ref()
            .is_none_or(|stream| Some(&stream.key) == selected.as_ref())
        {
            self.vm_stop_stream(cx);
        }
        self.vm.note = None;
        self.vm_announce_focus();
        cx.notify();
    }

    fn vm_stop_stream(&mut self, _cx: &mut Context<'_, Self>) {
        self.vm.stream_gen = self.vm.stream_gen.wrapping_add(1);
        self.vm.reset_input();
        self.vm.pastes.reset();
        self.vm.stream_tasks.clear();
        self.vm.park_expiry = None;
        if let Some(mut stream) = self.vm.stream.take() {
            stream.stop();
        }
        self.vm.frame = None;
        self.vm.forget_shown();
        self.vm.configured = false;
        self.vm.requested_size = None;
        self.vm.config = None;
        self.vm.hello = None;
        if !matches!(self.vm.status, VmStatus::Disconnected(_)) {
            self.vm.status = VmStatus::Connecting(None);
        }
        self.vm_announce_focus();
    }

    /// Runs the stream exactly while the panel shows a selected VM, and parks it otherwise.
    fn vm_sync_stream(&mut self, cx: &mut Context<'_, Self>) {
        let Some(target) = self
            .screen_visible
            .then(|| self.vm.selected.clone())
            .flatten()
        else {
            self.vm_park(cx);
            return;
        };
        let key = target.key();
        if let Some(stream) = &self.vm.stream
            && stream.key == key
        {
            if stream.is_parked() {
                self.vm_resume(cx);
            }
            return;
        }
        // Hiding and showing a displaced viewer, or showing other targets meanwhile, must
        // never take the session back. The window keeps the one session it shows.
        if let Some(detail) = self.vm.ended.get(&key).cloned() {
            self.vm_stop_stream(cx);
            self.vm.status = VmStatus::Disconnected(detail);
            return;
        }
        self.vm_stop_stream(cx);
        self.vm.status = VmStatus::Connecting(None);
        self.vm.stream_gen = self.vm.stream_gen.wrapping_add(1);
        let generation = self.vm.stream_gen;
        let (handle, receivers) = start_vm_stream(&target);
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
                        // A late frame of a layout the helper already left is not shown, and
                        // nor is one decoded from before the newest park ended.
                        if is_stale_frame(frame.epoch, panel.vm.config.as_ref())
                            || panel.vm.stream.as_ref().is_none_or(|stream| {
                                stream.is_parked() || frame.generation != stream.generation()
                            })
                        {
                            return true;
                        }
                        // The previous buffer goes back to the decoder's pool once GPUI's last
                        // frame that drew it is done with it. Input waits for its paint.
                        panel.vm.frame = Some(frame);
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
        let log_label = target.log_label();
        let stats = Rc::new(RefCell::new(VmStreamStats::new(
            Instant::now(),
            log_label.clone(),
        )));
        self.vm.stats = Rc::clone(&stats);
        let reports = cx.spawn(async move |this, cx| {
            while this
                .read_with(cx, |panel, _| panel.vm.stream_gen == generation)
                .unwrap_or(false)
            {
                cx.background_executor().timer(REPORT_INTERVAL).await;
                let Ok(Some((sample, config))) = this.read_with(cx, |panel, _| {
                    panel
                        .vm
                        .stream
                        .as_ref()
                        .filter(|_| panel.vm.stream_gen == generation)
                        .map(|stream| (stream.take_sample(), panel.vm.config))
                }) else {
                    break;
                };
                let fallbacks = sample.transport.udp_fallbacks;
                let line = stats
                    .borrow_mut()
                    .flush(Instant::now(), sample, config.as_ref());
                if line.is_some() || fallbacks > 0 {
                    let target = log_label.clone();
                    // Keep the diagnostics file write off the paint thread.
                    cx.background_spawn(async move {
                        if fallbacks > 0 {
                            diagnostic(format_args!(
                                "event=udp_fallback target={target} count={fallbacks}"
                            ));
                        }
                        if let Some(line) = line {
                            log::info!(target: "conn::vm_stream_stats", "{line}");
                        }
                    })
                    .detach();
                }
            }
        });
        self.vm.stream_tasks = vec![frames, events, reports];
    }

    /// Parks a connected session while nothing shows it; one still connecting stops instead,
    /// and connects afresh when it shows again. Nothing stays held or pending on the hidden
    /// screen: `release_all` goes before `pause`, which only a helper that reports it gets.
    fn vm_park(&mut self, cx: &mut Context<'_, Self>) {
        let Some(stream) = self.vm.stream.as_ref() else {
            return;
        };
        if stream.is_parked() {
            return;
        }
        let Some(hello) = self.vm.hello.filter(|_| self.vm_connected()) else {
            self.vm_stop_stream(cx);
            return;
        };
        // First, so a socket the release drops ends instead of reconnecting.
        stream.park();
        diagnostic(format_args!(
            "event=parked target={} pause={}",
            stream.log_label(),
            hello.pause
        ));
        self.vm.reset_input();
        self.vm_send_release(ScreenClientMessage::ReleaseAll);
        if hello.pause {
            self.vm_send(ScreenClientMessage::Pause);
        }
        // Input waits for a frame relayed after the resume to be painted.
        self.vm.forget_shown();
        self.vm.park_expiry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PARK_TIMEOUT).await;
            let _ = this.update(cx, |panel, cx| {
                // Only the park that set this timer: a resume or stop dropped it otherwise.
                if let Some(expiry) = panel.vm.park_expiry.take() {
                    expiry.detach();
                }
                if let Some(stream) = panel.vm.stream.as_ref().filter(|s| s.is_parked()) {
                    diagnostic(format_args!(
                        "event=park_expired target={}",
                        stream.log_label()
                    ));
                    panel.vm_stop_stream(cx);
                    cx.notify();
                }
            });
        }));
        self.vm_announce_focus();
    }

    /// Resumes the parked session: `resume` to a helper that reports it, else a keyframe
    /// request, so the decoder starts again from a fresh picture. A helper without Screen
    /// Recording sends no video, so nothing asks it for a keyframe.
    fn vm_resume(&mut self, _cx: &mut Context<'_, Self>) {
        let Some(stream) = self.vm.stream.as_ref() else {
            return;
        };
        self.vm.park_expiry = None;
        stream.resume();
        let pause = self.vm.hello.is_some_and(|hello| hello.pause);
        let capture = self.vm.hello.is_some_and(|hello| hello.tcc.screen_capture);
        diagnostic(format_args!(
            "event=resumed target={} pause={pause}",
            stream.log_label()
        ));
        if pause {
            self.vm_send(ScreenClientMessage::Resume);
        } else if capture {
            self.vm_send(ScreenClientMessage::RequestKeyframe);
        }
        self.vm.forget_shown();
        self.vm_announce_focus();
    }

    /// The viewport painted a frame of `epoch` relayed in `generation`. Input goes to the
    /// layout on screen from then on; a frame of an older socket, or of before the newest
    /// resume, is not it, even when its epoch matches.
    pub(super) fn vm_painted(&mut self, epoch: u64, generation: u64, cx: &mut Context<'_, Self>) {
        let current = self
            .vm
            .stream
            .as_ref()
            .filter(|stream| !stream.is_parked())
            .map(VmStreamHandle::generation);
        if current != Some(generation) || self.vm.frame_epoch == Some(epoch) {
            return;
        }
        self.vm.frame_epoch = Some(epoch);
        self.vm_announce_focus();
        cx.notify();
    }

    pub(super) fn vm_apply_event(&mut self, event: VmEvent, cx: &mut Context<'_, Self>) {
        match event {
            VmEvent::Status(status) => {
                if matches!(status, VmStatus::Connecting(_) | VmStatus::Disconnected(_)) {
                    // A new socket starts with nothing held or asked for, and the last
                    // socket's notice no longer applies.
                    self.vm.reset_input();
                    self.vm.pastes.reset();
                    if matches!(status, VmStatus::Connecting(_)) {
                        self.vm.note = None;
                    }
                    self.vm.configured = false;
                    self.vm.requested_size = None;
                    // The next socket numbers its epochs afresh; input waits for its config
                    // and a painted frame of it. The last socket's picture goes: it is not of
                    // the desktop the next socket shows.
                    self.vm.config = None;
                    self.vm.frame = None;
                    self.vm.forget_shown();
                }
                if let VmStatus::Disconnected(detail) = &status
                    && let Some(stream) = self.vm.stream.as_ref()
                {
                    self.vm.ended.insert(stream.key.clone(), detail.clone());
                }
                if matches!(status, VmStatus::Disconnected(_)) {
                    // Invalidate queued frame wakes before clearing the last image.
                    self.vm.stream_gen = self.vm.stream_gen.wrapping_add(1);
                    self.vm.park_expiry = None;
                    self.vm.stream = None;
                    self.vm.frame = None;
                    self.vm.hello = None;
                }
                self.vm.status = status;
            }
            VmEvent::Hello(hello) => {
                self.vm.hello = Some(hello);
                // A new socket starts on the helper's own display; ask for the chosen mode.
                if !self.vm.configured {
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
                // Capture stays on; it drops input until a frame of this epoch shows.
                self.vm.capture.forget_held();
                // A paste of either path must not land on the new layout; its write keeps
                // its place for the late answer.
                self.vm.pastes.cancel_all();
                // A new epoch supersedes what the last one reported.
                self.vm.note = None;
                if self.vm.mode == VmDisplayMode::Dynamic
                    && self.vm.requested_size.is_some()
                    && config.mode.is_none()
                {
                    self.vm.note = Some(
                        "Remote Control on this VM cannot resize its display, so it is fitted instead."
                            .to_owned(),
                    );
                }
                self.vm.config = Some(config);
            }
            // Only the answer to this session's pending Copy; anything else is ignored.
            VmEvent::Clipboard(text) => {
                if self.vm.copy_pending.take().is_some() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            VmEvent::ClipboardAck => {
                // The oldest write's answer; a paste dropped meanwhile stays dropped. Its V
                // goes out before the next paste's write.
                let answer = self.vm.pastes.ack();
                match answer.paste {
                    Some(PasteKey::Tap { mods: key_mods }) => self.vm_tap("v", key_mods),
                    Some(PasteKey::Raw {
                        mods: key_mods,
                        released,
                    }) => self.vm_raw_paste_ack(key_mods, released),
                    None => {}
                }
                if let Some(write) = answer.write {
                    self.vm_write_paste(write, cx);
                }
            }
            VmEvent::VideoIssue(message) => self.vm.note = Some(message),
            VmEvent::ServerError { code, message } => {
                // The oldest write failed: its paste with it, and the next may be written.
                if CLIPBOARD_WRITE_ERRORS.contains(&code.as_str())
                    && let Some(write) = self.vm.pastes.fail()
                {
                    self.vm_write_paste(write, cx);
                }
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
            // After the release chord or a click outside, only a click on the viewport
            // hands keys over again.
            in_key_window: self.vm.in_key_window && !self.vm_capture_latched(),
            showing: self.screen_visible && self.vm.selected.is_some(),
            connected: self.vm_connected(),
            epoch: self.vm_epoch(),
        }
    }

    /// Posts the viewer's focus to the Annotator when it changed, and starts or ends full
    /// keyboard capture to match.
    pub(super) fn vm_announce_focus(&mut self) {
        let focused = self.vm_focus_gate().focused();
        self.vm.announce(focused);
        self.vm_sync_capture();
    }

    /// Reads whether the viewport has focus in the key window, after a focus, blur or window
    /// activation change, and announces the result.
    pub(super) fn vm_track_focus(&mut self, window: &Window) {
        let focused = self.vm.focus.is_focused(window) && window.is_window_active();
        // A grant made in System Settings shows once Conn is active again.
        if window.is_window_active() {
            self.vm_refresh_permission();
        }
        if self.vm.in_key_window && !focused {
            self.vm.reset_input();
            self.vm_send_release(ScreenClientMessage::ReleaseAll);
        }
        self.vm.in_key_window = focused;
        self.vm_announce_focus();
    }

    /// Taps a chord the Annotator handed back on the VM: one key press, down then up, while
    /// the viewer is focused on a connected session; ignored otherwise.
    pub(super) fn vm_forward_hotkey(&self, info: &UserInfo) {
        if let Some(chord) = self.vm_focus_gate().forward(info) {
            self.vm_tap(chord.key, chord.mods);
        }
    }

    pub(super) fn vm_send(&self, message: ScreenClientMessage) -> bool {
        self.vm.stream.as_ref().is_some_and(|s| s.send(message))
    }

    /// Sends a release (`release_all`, a key up, a button up). One that cannot be sent may
    /// leave input held on the VM, so the socket is dropped and the server releases it all.
    pub(super) fn vm_send_release(&self, message: ScreenClientMessage) {
        if !self.vm_send(message)
            && let Some(stream) = self.vm.stream.as_ref()
        {
            stream.fail_socket();
        }
    }

    /// The epoch input goes out with, or `None` while it must not: no `config` yet, or the
    /// frame on screen is not of the current one.
    pub(super) fn vm_epoch(&self) -> Option<u64> {
        input_epoch(self.vm.config.as_ref(), self.vm.frame_epoch)
    }

    /// The shell yields its own shortcuts only while this viewport can receive keys.
    fn vm_keyboard_epoch(&self) -> Option<u64> {
        if self.screen_visible && self.vm_connected() && !self.vm_capture_latched() {
            self.vm_epoch()
        } else {
            None
        }
    }

    /// Sends text macOS finished composing, and drops what it was composing.
    fn vm_insert_text(&mut self, text: &str, cx: &mut Context<'_, Self>) {
        self.vm.marked.clear();
        if let Some(epoch) = self.vm_keyboard_epoch()
            && !text.is_empty()
        {
            self.vm_send(ScreenClientMessage::Text {
                epoch,
                text: text.to_owned(),
            });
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
    fn vm_paste(&mut self, key_mods: u32, cx: &mut Context<'_, Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        match clipboard_payload(text) {
            Err(message) => self.vm.note = Some(message),
            Ok(None) => self.vm_tap("v", key_mods),
            Ok(Some(text)) => self.vm_queue_paste(text, PasteKey::Tap { mods: key_mods }, cx),
        }
        cx.notify();
    }

    /// Queues a paste of `text`; its write goes out once the paste ahead pressed its V.
    pub(super) fn vm_queue_paste(
        &mut self,
        text: String,
        key: PasteKey,
        cx: &mut Context<'_, Self>,
    ) {
        let (_, write) = self.vm.pastes.push(text, key);
        if let Some(write) = write {
            self.vm_write_paste(write, cx);
        }
    }

    /// Sends a paste's write and starts waiting for its answer.
    fn vm_write_paste(&mut self, write: Write, cx: &mut Context<'_, Self>) {
        let Write { id, text } = write;
        if !self.vm_send(ScreenClientMessage::SetClipboard { text }) {
            self.vm.pastes.cancel_all();
            self.vm.note = Some("Not connected; nothing pasted.".to_owned());
            return;
        }
        self.vm.pastes.written(id);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLIPBOARD_ACK_TIMEOUT).await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.vm.pastes.waiting(id) {
                    return;
                }
                // Its write's late answer is still taken off the queue.
                let next = panel.vm.pastes.cancel(id);
                panel.vm.note =
                    Some("The VM did not confirm the clipboard; nothing pasted.".to_owned());
                if let Some(next) = next {
                    panel.vm_write_paste(next, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A new nonce for a Paste or Copy, so a late answer to an older one is ignored.
    pub(super) fn vm_next_clipboard_nonce(&mut self) -> u64 {
        self.vm.clipboard_nonce = self.vm.clipboard_nonce.wrapping_add(1);
        self.vm.clipboard_nonce
    }

    /// After `Cmd+C` goes up, gives the guest time to copy, then asks for its clipboard.
    pub(super) fn vm_schedule_copy(&mut self, cx: &mut Context<'_, Self>) {
        self.vm.copy_delay = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_DELAY).await;
            let _ = this.update(cx, |panel, cx| panel.vm_copy(cx));
        }));
    }

    /// Asks the VM for its clipboard; the answer goes to the host clipboard.
    fn vm_copy(&mut self, cx: &mut Context<'_, Self>) {
        if !self.vm_send(ScreenClientMessage::GetClipboard) {
            return;
        }
        let nonce = self.vm_next_clipboard_nonce();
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
        let size = match self.vm.mode {
            VmDisplayMode::Dynamic => match self.vm_viewport_size() {
                Some(size) => Some(size),
                None => return,
            },
            VmDisplayMode::Fit => None,
        };
        let host = self.vm.selected.as_ref().is_some_and(ScreenTarget::is_host);
        if let Some(message) = configure_message(self.vm.mode, size, host)
            && self.vm_send(message)
        {
            self.vm.requested_size = size;
        }
        cx.notify();
    }

    /// The viewport changed size. In Dynamic, once it keeps a size for [`RESIZE_DEBOUNCE`]
    /// that is far enough from the last one asked for, the Mac's display follows it. The
    /// socket's first size goes at once: nothing on screen is being resized yet, and the helper
    /// waits for it before it starts capturing.
    pub(super) fn vm_viewport_resized(&mut self, cx: &mut Context<'_, Self>) {
        if self.vm.mode != VmDisplayMode::Dynamic || !self.vm.configured {
            return;
        }
        let Some(size) = self.vm_viewport_size() else {
            return;
        };
        if self.vm.requested_size.is_none() {
            self.vm_send_mode(cx);
            return;
        }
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
    fn vm_key_down(&mut self, keystroke: &Keystroke, cx: &mut Context<'_, Self>) -> bool {
        let Some(epoch) = self.vm_keyboard_epoch() else {
            return false;
        };
        match route_key_down(keystroke) {
            KeyRoute::Host | KeyRoute::Text(_) => false,
            KeyRoute::Key {
                key,
                mods: key_mods,
            } => {
                self.vm.held_keys.press(&key, key_mods);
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
        let Some(press_mods) = self.vm.held_keys.release(&key) else {
            return;
        };
        self.vm_release_key(key, press_mods, mods_of(&event.keystroke.modifiers), cx);
        cx.stop_propagation();
    }

    fn vm_release_key(
        &mut self,
        key: String,
        press_mods: u32,
        release_mods: u32,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        let copy = key == "c" && press_mods == mods::COMMAND;
        self.vm_send_release(ScreenClientMessage::Key {
            epoch,
            phase: KeyPhase::Up,
            key,
            mods: release_mods,
        });
        if copy {
            self.vm_schedule_copy(cx);
        }
    }

    pub(super) fn vm_point(&self, position: Point<Pixels>, clamp: bool) -> Option<(f32, f32)> {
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
        key_mods: u32,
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
            mods: key_mods,
            fixed_dx: None,
            fixed_dy: None,
            is_continuous: None,
            scroll_phase: None,
            momentum_phase: None,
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
        // Only a click on the viewport captures the keyboard again.
        self.vm_capture_click();
        window.focus(&self.vm.focus, cx);
        self.vm_track_focus(window);
        let (Some(button), Some(epoch)) = (
            screen_button(event.button, self.vm_raw_input()),
            self.vm_epoch(),
        ) else {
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
            self.vm_pointer_mods(&event.modifiers),
            epoch,
        );
        cx.stop_propagation();
    }

    fn vm_on_mouse_up(&mut self, event: &MouseUpEvent, _cx: &mut Context<'_, Self>) {
        let (Some(button), Some(epoch)) = (
            screen_button(event.button, self.vm_raw_input()),
            self.vm_epoch(),
        ) else {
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
            self.vm_pointer_mods(&event.modifiers),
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
            self.vm_pointer_mods(&event.modifiers),
            epoch,
        );
    }

    fn vm_on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<'_, Self>) {
        // Capture sends gestures that began over the viewport itself. A hardware gesture that
        // began outside stays this Mac's, momentum included; another app's posted scroll
        // takes this path.
        if self.vm.capture.on
            && !conn_video::event_tap::forwards_gpui_scroll(self.vm_scroll_source())
        {
            return;
        }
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
            self.vm_pointer_mods(&event.modifiers),
            epoch,
        );
        cx.stop_propagation();
    }

    /// The **Virtual Machines** section above the device list, or `None` while there is
    /// nothing to show.
    pub(super) fn render_vm_section(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        if self.vm.entries.is_empty() && !self.vm.searched {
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
            let (id, a11y_id, text) = (
                "vm-empty-state",
                "panel.device.vm-empty",
                "No Mac VMs found on your nodes",
            );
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
        for (idx, candidate) in self.vm.entries.iter().enumerate() {
            let key = candidate.key();
            let source = match candidate {
                ScreenTarget::Instance(vm) => vm.host.as_deref().unwrap_or("Orbit"),
                ScreenTarget::Node { .. } => "Hub",
            };
            let action = format!("Open {} screen", candidate.label());
            let mut subtitle = vec![source.to_owned()];
            if candidate.current() {
                subtitle.push("this thread".to_owned());
            }
            subtitle.push("Screen ready".to_owned());
            let entity_open = entity.clone();
            card = card.child(
                h_flex()
                    .id(SharedString::from(format!("vm-row-{key}")))
                    .a11y_button(
                        SharedString::from(format!("panel.device.vm.{key}")),
                        SharedString::from(action),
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
                        entity_open.update(cx, |p, cx| {
                            // A fleet update may have removed the row since it was painted.
                            if let Some(vm) = p.vm.entries.iter().find(|vm| vm.key() == key) {
                                p.vm_open(vm.clone(), window, cx);
                            }
                        });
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
                                    .child(candidate.label().to_owned()),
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
                    Some("superhero/refresh.svg"),
                    "Refresh",
                    tokens,
                    false,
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
        let connected = self.vm_connected();
        let dot_color = match &self.vm.status {
            VmStatus::Connected => to_hsla(tokens.success),
            VmStatus::Connecting(_) => to_hsla(tokens.warning),
            VmStatus::TccRequired(_) => to_hsla(tokens.destructive),
            VmStatus::Disconnected(_) => muted,
        };
        let status_label = self.vm.status.label();

        let identity = chrome::toolbar_group(tokens)
            .flex_1()
            .min_w_0()
            .px(px(10.0))
            .gap(px(8.0))
            .child(
                div()
                    .id("vm-status")
                    .a11y(
                        gpui_kit::Role::Status,
                        "panel.device.vm-status",
                        status_label.clone(),
                    )
                    .flex_shrink_0()
                    .size(px(8.0))
                    .rounded(px(PILL_RADIUS_PX))
                    .bg(dot_color)
                    .conn_tooltip(status_label, tokens)
                    .test_support(),
            )
            .child(
                div()
                    .id("vm-name")
                    .a11y(
                        gpui_kit::Role::Label,
                        "panel.device.vm-name",
                        candidate.label().to_owned(),
                    )
                    .min_w_0()
                    .truncate()
                    .text_size(px(SM_TEXT_PX))
                    .line_height(px(SM_LINE_HEIGHT_PX))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(to_hsla(tokens.foreground))
                    .child(candidate.label().to_owned())
                    .test_support(),
            );

        let dynamic = self.vm.mode == VmDisplayMode::Dynamic;
        let switch = if connected {
            let entity = entity.clone();
            pill_switch_labeled(
                "vm-mode-dynamic",
                "Dynamic",
                dynamic,
                tokens,
                move |_, cx| {
                    entity.update(cx, |p, cx| {
                        let mode = match p.vm.mode {
                            VmDisplayMode::Dynamic => VmDisplayMode::Fit,
                            VmDisplayMode::Fit => VmDisplayMode::Dynamic,
                        };
                        p.vm_set_mode(mode, cx);
                    });
                },
            )
            .into_any_element()
        } else {
            disabled_pill_switch("vm-mode-dynamic", "Dynamic", dynamic, tokens).into_any_element()
        };
        let display = chrome::toolbar_group(tokens)
            .gap(px(8.0))
            .pl(px(10.0))
            .pr(px(6.0))
            .text_size(px(SM_TEXT_PX))
            .line_height(px(SM_LINE_HEIGHT_PX))
            .text_color(to_hsla(tokens.foreground))
            .child("Dynamic")
            .child(switch);

        let mut actions = chrome::toolbar_group(tokens);
        if matches!(
            self.vm.status,
            VmStatus::Disconnected(_) | VmStatus::Connecting(Some(_))
        ) {
            let entity = entity.clone();
            actions = actions.child(
                chrome::text_button(
                    "vm-reconnect",
                    None,
                    "Reconnect",
                    tokens,
                    move |_, _, cx| {
                        entity.update(cx, |p, cx| {
                            if matches!(p.vm.status, VmStatus::Disconnected(_)) {
                                if let Some(target) = &p.vm.selected {
                                    p.vm.ended.remove(&target.key());
                                }
                                p.vm_stop_stream(cx);
                                p.vm.status = VmStatus::Connecting(None);
                                p.vm_sync_stream(cx);
                            } else if let Some(stream) = p.vm.stream.as_ref() {
                                stream.reconnect_now();
                            }
                            cx.notify();
                        });
                    },
                )
                .test_support(),
            );
        }
        if self.vm_permission_button_shown() {
            let tooltip = self.vm_permission_tooltip();
            actions = actions.child(
                chrome::icon_button(
                    "vm-keyboard-access",
                    "superhero/keyboard.svg",
                    tokens,
                    false,
                    cx.listener(|p, _, _, cx| p.vm_open_capture_settings(cx)),
                )
                .a11y_button("panel.device.vm-keyboard-access", PERMISSION_LABEL)
                .conn_tooltip(tooltip, tokens)
                .test_support(),
            );
        }
        let disconnect = chrome::icon_button(
            "vm-disconnect",
            "superhero/unplug.svg",
            tokens,
            false,
            cx.listener(|p, _, _, cx| p.vm_close(cx)),
        )
        .a11y_button("panel.device.vm-disconnect", "Disconnect")
        .conn_tooltip("Disconnect", tokens)
        .test_support();
        let toolbar = chrome::toolbar_row(tokens)
            .id("vm-toolbar")
            .a11y(
                gpui_kit::Role::Toolbar,
                "panel.device.vm-toolbar",
                "VM screen toolbar",
            )
            .child(identity)
            .child(display)
            .child(actions.child(disconnect))
            .test_support();

        let notice = match (&self.vm.status, self.vm.hello, self.vm.note.as_ref()) {
            (VmStatus::TccRequired(detail), _, _) => Some((detail.clone(), true)),
            (VmStatus::Disconnected(detail), _, _) => Some((detail.clone(), true)),
            // While a socket connects, `hello` is the last one's: its lock state may be over.
            (VmStatus::Connected, Some(hello), _) if hello.screen_locked => {
                Some((SCREEN_LOCKED.to_owned(), false))
            }
            (_, Some(hello), _) if hello.secure_input => Some((
                "A secure text field on the VM is blocking typed input.".to_owned(),
                false,
            )),
            (_, _, Some(note)) => Some((note.clone(), false)),
            _ => None,
        };

        let viewport_bounds = self.vm.viewport.clone();
        let viewport_on_screen = self.vm.capture.viewport_on_screen.clone();
        let tap_control = Arc::clone(&self.vm.capture.control);
        let input_focus = self.vm.focus.clone();
        let input_entity = entity.clone();
        let resize_entity = entity.clone();
        let surface = self.vm.frame.as_ref().map(PaintableFrame::new);
        let stats = Rc::clone(&self.vm.stats);
        let painted = Rc::clone(&self.vm.painted);
        let paint_entity = entity;
        let bounds_tracker = canvas(
            move |bounds, window, cx| {
                let resized = viewport_bounds
                    .get()
                    .is_none_or(|old| old.size != bounds.size);
                viewport_bounds.set(Some(bounds));
                place_viewport(&viewport_on_screen, &tap_control, window, bounds);
                if resized {
                    cx.defer(move |cx| {
                        resize_entity.update(cx, |panel, cx| panel.vm_viewport_resized(cx));
                    });
                }
            },
            move |bounds, (), window, cx| {
                // The decoder's own buffer, fitted: Metal samples its planes directly.
                if let Some(surface) = surface {
                    let shown = (surface.epoch, surface.generation);
                    if surface.paint(bounds, window, &stats)
                        && painted.replace(Some(shown)) != Some(shown)
                    {
                        // Input may follow what is on screen once it is.
                        cx.defer(move |cx| {
                            paint_entity.update(cx, |panel, cx| {
                                panel.vm_painted(shown.0, shown.1, cx);
                            });
                        });
                    }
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
            .when(self.vm_keyboard_epoch().is_some(), |el| {
                el.key_context("VmScreen")
            })
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                this.vm_on_mouse_down(event, window, cx);
            }))
            .on_mouse_down_out(cx.listener(|this, _event: &MouseDownEvent, window, cx| {
                this.vm_capture_click_outside(window, cx);
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, _cx| {
                this.vm_on_mouse_move(event);
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _window, cx| {
                this.vm_on_scroll(event, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                this.vm_on_key_up(event, window, cx);
            }))
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui_kit::ModifiersChangedEvent, window, cx| {
                    if !event.modifiers.platform && this.vm.focus.is_focused(window) {
                        for (key, press_mods) in this.vm.held_keys.release_command_keys() {
                            this.vm_release_key(key, press_mods, mods_of(&event.modifiers), cx);
                        }
                    }
                },
            ));
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Navigate(NavigationDirection::Back),
            MouseButton::Navigate(NavigationDirection::Forward),
        ] {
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
                    .id("vm-notice")
                    .a11y(
                        gpui_kit::Role::Status,
                        "panel.device.vm-notice",
                        message.clone(),
                    )
                    .test_support()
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
        if !self.vm.entries.is_empty() || self.vm.searched {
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
        self.vm_keyboard_epoch().is_some()
    }
}

/// A decoded frame as the viewport's paint step draws it.
struct PaintableFrame {
    stamp: FrameStamp,
    epoch: u64,
    generation: u64,
    /// Its socket's first-frame watchdog stands down once this is painted.
    presented: super::vm_stream::Presented,
    #[cfg(target_os = "macos")]
    buffer: conn_video::CFRetained<conn_video::CVPixelBuffer>,
    aspect: f32,
}

impl PaintableFrame {
    fn new(frame: &VmFrame) -> Self {
        Self {
            stamp: frame.stamp,
            epoch: frame.epoch,
            generation: frame.generation,
            presented: frame.presented.clone(),
            #[cfg(target_os = "macos")]
            buffer: frame.surface.pixel_buffer(),
            aspect: frame.surface.width() as f32 / frame.surface.height().max(1) as f32,
        }
    }

    /// Paints the frame fitted into `bounds` (`object-fit: contain`), the same rectangle
    /// pointer input maps to. True once it is on screen.
    fn paint(
        self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        stats: &RefCell<VmStreamStats>,
    ) -> bool {
        let rect = fitted_frame_rect(frame_rect(bounds), self.aspect);
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return false;
        }
        let fitted = Bounds {
            origin: point(px(rect.x), px(rect.y)),
            size: size(px(rect.width), px(rect.height)),
        };
        #[cfg(target_os = "macos")]
        {
            window.paint_surface(fitted, self.buffer);
            // Metal submits later in this draw. A next-frame callback would add a refresh.
            stats.borrow_mut().present(self.stamp, Instant::now());
            self.presented.mark();
            true
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (fitted, window, stats, self.stamp, self.presented);
            false
        }
    }
}
