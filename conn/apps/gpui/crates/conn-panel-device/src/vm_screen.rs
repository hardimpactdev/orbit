//! The Devices panel's **Virtual Machines** list and the Mac desktop viewport.
//!
//! A docked bar shows the Mac's name, which opens the switcher, and Disconnect above the live
//! desktop, and says the connection's state to assistive technology. `conn-video` decodes the
//! desktop into `420f` `IOSurface`s, which the viewport paints with `Window::paint_surface`,
//! fitted with `conn_video::fit` without a CPU copy.
//!
//! Always 2× Retina. The Mac's display follows the viewport: a size the viewport keeps for
//! 200 ms, at least 8 pt from the last one asked for, becomes a `configure` for a display of
//! that many points at 2×, so the desktop fills the panel 1:1. A Mac whose display cannot be
//! resized streams it as it is, fitted, and a notice says so.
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
//! Each `(environment, thread)` remembers the screen it opened, in memory only. The sessions are
//! the window's, one per target ([`super::vm_session`]): threads that opened the same target
//! share it. Showing another target, or hiding the viewer (another tab or thread, a closed
//! panel), parks a connected session instead of closing it: input is released and cancelled, a
//! helper whose `hello` reports `pause` is paused, and nothing is decoded or painted while the
//! socket, its pings and UDP reports go on. Showing the target within [`PARK_TIMEOUT`] resumes it
//! (`resume`, or a keyframe request to an older helper); input waits for a frame relayed after
//! the resume to be painted.
//!
//! Each park ends with a clean disconnect after its own [`PARK_TIMEOUT`], or when more than
//! [`MAX_PARKED_REMOTE_SESSIONS`] targets are parked and it is the least recently used one;
//! showing the target then connects again. After Disconnect, a revoked grant, a takeover or a
//! socket that closed while parked, only the user connects again (Reconnect, or opening the
//! target); a hidden viewer never reconnects or takes the screen back by itself.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use conn_client::screen::{
    KeyPhase, MouseButton as ScreenButton, PointerKind, ScreenClientMessage, ScreenDisplayMode,
    mods,
};
use conn_state::PanelOwner;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, BarButtonState, BarEdge, ConnTooltipExt as _, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_video::distributed::{self, UserInfo};
use conn_video::event_tap::TapOutput;
use conn_video::fit::{FrameRect, fitted_frame_rect, map_window_point_to_screen};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler,
    FocusHandle, InteractiveElement, IntoElement, KeyUpEvent, Keystroke, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, ParentElement, Pixels,
    Point, ScrollDelta, ScrollEvent, Styled, Subscription, Task, UTF16Selection, Window, canvas,
    div, point, px, size,
};

use super::DevicePanel;
use super::layout::{
    Card, Kind, Label, Look, Palette, button, copy, note, row, section, section_header, status_row,
    tile,
};
use super::search::Search;
use super::ui::{
    DeviceMenuEntry, DeviceMenuRow, MenuAnchor, SM_LINE_HEIGHT_PX, SM_TEXT_PX,
    device_dropdown_menu, icon_button, icon_button_untipped,
};
use super::vm_capture::{Capture, PERMISSION_LABEL, place_viewport};
use super::vm_hotkey::{FORWARD_NOTIFICATION, FocusAnnouncer, FocusGate};
use super::vm_paste::{CLIPBOARD_READ_REFUSED, CLIPBOARD_WRITE_ERRORS, PasteKey, Write};
use super::vm_session::{
    CANNOT_RESIZE, MAX_PARKED_REMOTE_SESSIONS, ParkTimer, RemoteControlSession, SessionId,
    StreamTasks, TargetKey,
};
use super::vm_stream::{
    KeyRoute, ORBIT_REFUSED, PARK_TIMEOUT, RESIZE_DEBOUNCE, RESIZE_FAILED, ScreenTarget, VmEvent,
    VmFrame, VmStatus, clipboard_payload, diagnostic, dynamic_configure, dynamic_size, input_epoch,
    is_stale_frame, mods_of, route_key_down, start_vm_stream,
};
use super::vm_stream_stats::{FrameStamp, REPORT_INTERVAL, VmStreamStats};
use super::workspace::WorkspaceMenu;

/// How long Paste waits for `clipboard_ack` before giving up on the keystroke.
const CLIPBOARD_ACK_TIMEOUT: Duration = Duration::from_millis(1500);
/// Allow the guest application to update its pasteboard after Cmd+C.
const COPY_DELAY: Duration = Duration::from_millis(250);
/// How long Copy waits for the VM's clipboard before a late reply is ignored.
const CLIPBOARD_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
/// The lock notice. The target is a VM or a host Mac.
pub(super) const SCREEN_LOCKED: &str = "The remote Mac's screen is locked.";
/// Why a target the user disconnected shows no screen, to another thread that opened it too.
const USER_DISCONNECTED: &str = "You disconnected from this screen.";
/// The Virtual Machines list and the window's Remote Control sessions, kept on [`DevicePanel`].
pub(super) struct VmState {
    entries: Vec<ScreenTarget>,
    /// The user looked for VMs, so an empty result shows "No Mac VMs found on your nodes" instead of nothing.
    pub(super) searched: bool,
    /// The target that was asked for by name: its row, Reconnect or an agent's request. It connects once it is shown, which
    /// ends the request, as does looking elsewhere.
    pub(super) asked: Option<TargetKey>,

    /// The last generation handed out. It only grows, so none ever repeats.
    next_gen: u64,
    /// One session for every target a thread opened, until the target leaves the Hub's list.
    pub(super) sessions: HashMap<TargetKey, RemoteControlSession>,
    /// The target on screen, which input goes to; `None` while the viewer is hidden.
    pub(super) shown: Option<TargetKey>,
    /// Whose screen the panel shows.
    owner: Option<PanelOwner>,
    /// The target each `(environment, thread)` opened. Each has an entry in `sessions`.
    selected_by_thread: HashMap<Option<PanelOwner>, TargetKey>,
    pub(super) focus: FocusHandle,
    pub(super) viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// What the notice that the picture is fitted takes of the panel over the viewport, else 0.
    fit_notice: Rc<Cell<Pixels>>,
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
            .field("sessions", &self.sessions.len())
            .field("selected", &self.selected_key())
            .field("shown", &self.shown)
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
            asked: None,
            next_gen: 0,
            sessions: HashMap::new(),
            shown: None,
            owner: None,
            selected_by_thread: HashMap::new(),
            focus,
            viewport: Rc::new(Cell::new(None)),
            fit_notice: Rc::default(),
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

    /// A generation no session and no park had before.
    pub(super) const fn next_generation(&mut self) -> u64 {
        self.next_gen += 1;
        self.next_gen
    }

    /// The target the panel's thread opened.
    pub(super) fn selected_key(&self) -> Option<&TargetKey> {
        self.selected_by_thread.get(&self.owner)
    }

    /// Remembers `key` for the panel's thread without showing it.
    #[cfg(test)]
    pub(super) fn select_for_test(&mut self, key: TargetKey) {
        self.selected_by_thread.insert(self.owner.clone(), key);
    }

    /// The session of the target the panel's thread opened, on screen or not.
    pub(super) fn selected_session(&self) -> Option<&RemoteControlSession> {
        self.sessions.get(self.selected_key()?)
    }

    /// The session on screen: the only one input goes to.
    pub(super) fn shown_session(&self) -> Option<&RemoteControlSession> {
        self.sessions.get(self.shown.as_ref()?)
    }

    pub(super) fn shown_session_mut(&mut self) -> Option<&mut RemoteControlSession> {
        self.sessions.get_mut(self.shown.as_ref()?)
    }

    /// The running session a callback was started for, parked or shown.
    pub(super) fn live(&mut self, id: &SessionId) -> Option<&mut RemoteControlSession> {
        self.sessions
            .get_mut(&id.key)
            .filter(|session| session.stream.is_some() && session.stream_gen == id.generation)
    }

    /// [`Self::live`], only while that session is on screen.
    fn live_shown(&mut self, id: &SessionId) -> Option<&mut RemoteControlSession> {
        if self.shown.as_ref() != Some(&id.key) {
            return None;
        }
        self.live(id)
    }

    /// Closes the least recently used parked sessions beyond [`MAX_PARKED_REMOTE_SESSIONS`].
    fn evict_parked(&mut self) {
        loop {
            let parked = |s: &RemoteControlSession| s.park_timer.as_ref().map(|p| p.generation);
            if self.sessions.values().filter_map(parked).count() <= MAX_PARKED_REMOTE_SESSIONS {
                return;
            }
            let Some(oldest) = self
                .sessions
                .values_mut()
                .filter(|session| session.park_timer.is_some())
                .min_by_key(|session| parked(session))
            else {
                return;
            };
            diagnostic(format_args!(
                "event=park_evicted target={}",
                oldest.target.log_label()
            ));
            oldest.close();
        }
    }

    /// Forget the input held on the shown session when focus goes away.
    pub(super) fn reset_input(&mut self) {
        if let Some(session) = self.shown_session_mut() {
            session.reset_input();
        }
        self.capture.forget_input();
    }

    /// Closes every session (sending `release_all` first) and tells the Annotator the viewer
    /// lost focus. Panel teardown calls this.
    pub(super) fn shutdown(&mut self) {
        self.reset_input();
        self.capture.shutdown();
        self.intercept = None;
        self.forward = None;
        self.in_key_window = false;
        self.announce(false);
        for session in self.sessions.values_mut() {
            session.close();
        }
        self.shown = None;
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
    /// Replace the list of ready Hub screens and close the sessions whose target disappeared.
    #[cfg(test)]
    pub(super) fn set_screen_candidates(
        &mut self,
        candidates: Vec<impl Into<ScreenTarget>>,
        cx: &mut Context<'_, Self>,
    ) {
        let candidates = candidates.into_iter().map(Into::into).collect();
        self.set_screens(candidates, &HashMap::new(), cx);
    }

    /// Replaces the list of ready screens. A session whose target is `away`, with the reason, disconnects and stays the
    /// thread's: it connects again once the target is listed. Any other session without a listed target is over.
    pub(super) fn set_screens(
        &mut self,
        candidates: Vec<ScreenTarget>,
        away: &HashMap<TargetKey, String>,
        cx: &mut Context<'_, Self>,
    ) {
        let leaves = |key: &TargetKey| away.contains_key(key);
        if self.vm.shown.as_ref().is_some_and(leaves) {
            // The keyboard comes back to this Mac until the screen does.
            self.vm_capture_leave();
        }
        let vm = &mut self.vm;
        vm.sessions.retain(|key, session| {
            if let Some(listed) = candidates.iter().find(|c| c.key() == *key) {
                session.target = listed.clone();
                session.come_back();
                return true;
            }
            let Some(why) = away.get(key) else {
                return false;
            };
            session.go_away(why);
            true
        });
        vm.selected_by_thread
            .retain(|_, key| vm.sessions.contains_key(key));
        vm.entries = candidates;
        vm.sort_entries();
        self.vm_follow_selection(cx);
        cx.notify();
    }

    /// Looks for Mac VMs. An empty result says so.
    pub(crate) fn vm_find(&mut self, cx: &mut Context<'_, Self>) {
        self.vm.searched = true;
        cx.emit(super::RefreshVirtualMachines);
        cx.notify();
    }

    /// Shows the screen `owner` opened while `shown`. Owner and visibility land together before
    /// the sessions follow them once: the same target stays or resumes, another one parks it,
    /// and none (or a hidden panel) parks it too.
    pub(super) fn vm_set_view(
        &mut self,
        owner: Option<PanelOwner>,
        shown: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.vm.owner == owner && self.screen_visible == shown {
            return;
        }
        // A menu belongs to the thread it was opened in, also when the next one has the same id
        // on another environment.
        self.vm_dismiss_switcher(cx);
        if self.vm.owner != owner || !shown {
            self.vm.asked = None;
        }
        self.vm.owner = owner;
        if self.screen_visible && !shown {
            self.vm.searched = false;
        }
        self.screen_visible = shown;
        self.vm_follow_selection(cx);
    }

    /// A deleted thread's screen is forgotten. Its session parks like any hidden one: another
    /// thread may have opened the same target.
    pub fn forget_owner(&mut self, owner: &PanelOwner, cx: &mut Context<'_, Self>) {
        let owner = Some(owner.clone());
        self.forget_device(&owner);
        if self.vm.selected_by_thread.remove(&owner).is_some() && self.vm.owner == owner {
            self.vm_follow_selection(cx);
            cx.notify();
        }
    }

    /// Whether `owner` opened a screen the panel still remembers.
    #[must_use]
    pub fn remembers_screen(&self, owner: &PanelOwner) -> bool {
        self.vm
            .selected_by_thread
            .contains_key(&Some(owner.clone()))
    }

    /// Whose remembered screen the panel shows.
    #[must_use]
    pub fn screen_owner(&self) -> Option<&PanelOwner> {
        self.vm.owner.as_ref()
    }

    /// The panel's thread, its screen or the visibility changed: the shortcut interceptor, the
    /// switcher and the sessions follow.
    fn vm_follow_selection(&mut self, cx: &mut Context<'_, Self>) {
        if self.vm.selected_key().is_none() {
            self.vm.intercept = None;
            self.vm_dismiss_switcher(cx);
        } else if self.vm.intercept.is_none() {
            self.vm_intercept_keys(cx);
        }
        self.vm_sync_sessions(cx);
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

    /// Opens `candidate`'s screen in the panel's thread, on the session it has or a new one.
    pub(crate) fn vm_open(
        &mut self,
        candidate: impl Into<ScreenTarget>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.vm_select(candidate.into(), cx);
        self.vm_capture_click();
        window.focus(&self.vm.focus, cx);
        self.vm_track_focus(window);
        cx.notify();
    }

    /// Opens the listed screen `key` as its row does, for someone other than the user: the keyboard stays where it is.
    pub(super) fn vm_open_unfocused(&mut self, key: &TargetKey, cx: &mut Context<'_, Self>) {
        let Some(target) = self.vm.entries.iter().find(|vm| vm.key() == *key).cloned() else {
            return;
        };
        self.vm_dismiss_switcher(cx);
        if self.vm.shown.as_ref() != Some(key) {
            // The user may be typing into the Mac this replaces. The new one gets keys after a click on it.
            self.vm.capture.latched = true;
        }
        self.vm_select(target, cx);
    }

    /// Puts `candidate`'s screen in the panel's thread, on the session it has or a new one.
    fn vm_select(&mut self, candidate: ScreenTarget, cx: &mut Context<'_, Self>) {
        let key = candidate.key();
        let session = self
            .vm
            .sessions
            .entry(key.clone())
            .or_insert_with(|| RemoteControlSession::new(candidate.clone()));
        session.target = candidate;
        // Opening a target is the user's own reconnect.
        if session.ended() {
            session.status = VmStatus::Connecting(None);
        }
        self.vm
            .selected_by_thread
            .insert(self.vm.owner.clone(), key.clone());
        self.vm.asked = Some(key);
        self.vm_follow_selection(cx);
        cx.notify();
    }

    /// Switches the panel's thread to the listed target `key`; the one shown stays as it is.
    pub(super) fn vm_switch(
        &mut self,
        key: &TargetKey,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.vm_dismiss_switcher(cx);
        if self.vm.selected_key() == Some(key) {
            return;
        }
        // A fleet update may have removed the row since it was painted.
        if let Some(target) = self.vm.entries.iter().find(|vm| vm.key() == *key) {
            self.vm_open(target.clone(), window, cx);
        }
    }

    /// Closes the device switcher's menu. True when it was open.
    fn vm_dismiss_switcher(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let open = self.workspace_menu == Some(WorkspaceMenu::RemoteTarget);
        if open {
            self.workspace_menu = None;
            cx.notify();
        }
        open
    }

    /// Disconnect: closes the shown thread's screen and returns to the lists. Every other
    /// target keeps its park; another thread that opened this one shows Reconnect.
    pub(crate) fn vm_close(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(key) = self.vm.selected_by_thread.remove(&self.vm.owner)
            && let Some(session) = self.vm.sessions.get_mut(&key)
        {
            session.end(USER_DISCONNECTED.to_owned());
        }
        self.vm_follow_selection(cx);
        cx.notify();
    }

    /// Reconnect: starts an ended session over, or skips the rest of a reconnect wait.
    pub(super) fn vm_reconnect(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(session) = self.vm.shown_session_mut() {
            if session.ended() {
                session.status = VmStatus::Connecting(None);
            } else if let Some(stream) = session.stream.as_ref() {
                stream.reconnect_now();
            }
        }
        self.vm.asked = self.vm.shown.clone();
        self.vm_sync_sessions(cx);
        cx.notify();
    }

    /// Puts the selected target's session on screen exactly while the panel shows, and parks the
    /// one that leaves it.
    fn vm_sync_sessions(&mut self, cx: &mut Context<'_, Self>) {
        let next = self
            .screen_visible
            .then(|| self.vm.selected_key().cloned())
            .flatten();
        // An agent's Mac is selected before Devices shows: the request waits for that.
        let asked = next.is_some() && self.vm.asked.take() == next;
        let waits = self.hub.fleet.refused && !asked;
        if self.vm.shown != next {
            self.vm_park_shown(cx);
            // Another thread's panel, or this one shown again, may have another size: the first
            // layout with the new session on screen says which.
            self.vm.viewport.set(None);
            self.vm.shown = next;
        }
        if let Some(session) = self.vm.shown_session_mut()
            // Hiding and showing a displaced viewer must never take the session back.
            && !session.ended()
        {
            if session.away {
                // Connects once the Mac is listed again.
            } else if session.stream.is_none() && waits {
                // Coming into view or back to the list is no request of the user: Reconnect is.
                session.end(ORBIT_REFUSED.to_owned());
            } else if session.stream.is_none() {
                self.vm_connect(cx);
            } else {
                session.resume();
            }
        }
        // After the resume, so the target coming back is never the one evicted.
        self.vm.evict_parked();
        self.vm_announce_focus();
    }

    /// Tells every connection whether the Hub refuses this device now.
    pub(super) fn vm_set_refused(&self) {
        for stream in self.vm.sessions.values().filter_map(|s| s.stream.as_ref()) {
            stream.set_refused(self.hub.fleet.refused);
        }
    }

    /// Connects the shown target.
    fn vm_connect(&mut self, cx: &mut Context<'_, Self>) {
        let generation = self.vm.next_generation();
        let Some(session) = self.vm.shown_session_mut() else {
            return;
        };
        session.stream_gen = generation;
        let id = session.id();
        let (handle, receivers) = start_vm_stream(&session.target);
        handle.set_refused(self.hub.fleet.refused);
        session.stream = Some(handle);

        let slot = receivers.surface_slot;
        let mut wake = receivers.frame_wake_rx;
        let frames_id = id.clone();
        let frames = cx.spawn(async move |this, cx| {
            while wake.recv().await.is_some() {
                let Some(frame) = slot.take() else {
                    continue;
                };
                let keep = this
                    .update(cx, |panel, cx| {
                        let Some(session) = panel.vm.live(&frames_id) else {
                            return false;
                        };
                        // A late frame of a layout the helper already left is not shown, and
                        // nor is one decoded from before the newest park ended.
                        if is_stale_frame(frame.epoch, session.config.as_ref())
                            || session.stream.as_ref().is_none_or(|stream| {
                                stream.is_parked() || frame.generation != stream.generation()
                            })
                        {
                            return true;
                        }
                        // The previous buffer goes back to the decoder's pool once GPUI's last
                        // frame that drew it is done with it. Input waits for its paint.
                        session.frame = Some(frame);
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
        let events_id = id.clone();
        let events = cx.spawn(async move |this, cx| {
            while let Some(event) = events.recv().await {
                let keep = this
                    .update(cx, |panel, cx| {
                        panel.vm_session_event(&events_id, event, cx)
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        });
        let log_label = session.target.log_label();
        let stats = Rc::new(RefCell::new(VmStreamStats::new(
            Instant::now(),
            log_label.clone(),
        )));
        session.stats = Rc::clone(&stats);
        let reports = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REPORT_INTERVAL).await;
                let Ok(Some((sample, config))) = this.update(cx, |panel, _| {
                    let session = panel.vm.live(&id)?;
                    let sample = session.stream.as_ref()?.take_sample();
                    Some((sample, session.config))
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
        session.stream_tasks = StreamTasks {
            _tasks: vec![frames, events, reports],
            #[cfg(test)]
            _probe: None,
        };
    }

    /// Parks the session leaving the screen for [`PARK_TIMEOUT`]; one still connecting closes
    /// instead, and connects afresh when it shows again.
    fn vm_park_shown(&mut self, cx: &mut Context<'_, Self>) {
        let Some(key) = self.vm.shown.clone() else {
            return;
        };
        // The keyboard comes back until the next target's own frame shows.
        self.vm_capture_leave();
        let generation = self.vm.next_generation();
        let Some(session) = self.vm.sessions.get_mut(&key) else {
            return;
        };
        if !session.park() {
            session.close();
            return;
        }
        let park = SessionId { key, generation };
        session.park_timer = Some(ParkTimer {
            generation,
            expiry: cx.spawn(async move |this, cx| {
                cx.background_executor().timer(PARK_TIMEOUT).await;
                let _ = this.update(cx, |panel, cx| panel.vm_park_expired(&park, cx));
            }),
        });
    }

    /// Ends `park`. A resume, a later park or a close since then left nothing for it to end.
    pub(super) fn vm_park_expired(&mut self, park: &SessionId, cx: &mut Context<'_, Self>) {
        let Some(session) = self.vm.sessions.get_mut(&park.key) else {
            return;
        };
        let Some(timer) = session
            .park_timer
            .take_if(|timer| timer.generation == park.generation)
        else {
            return;
        };
        // This runs in the timer's own task.
        timer.expiry.detach();
        diagnostic(format_args!(
            "event=park_expired target={}",
            session.target.log_label()
        ));
        session.close();
        cx.notify();
    }

    /// The viewport painted a frame of session `id`, of `epoch` and relayed in `generation`.
    /// Input goes to the layout on screen from then on; a frame of another session or an older
    /// socket, or of before the newest resume, is not it, even when its epoch matches.
    pub(super) fn vm_painted(
        &mut self,
        id: &SessionId,
        epoch: u64,
        generation: u64,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(session) = self.vm.live_shown(id) else {
            return;
        };
        let current = session
            .stream
            .as_ref()
            .is_some_and(|s| !s.is_parked() && s.generation() == generation);
        if !current || session.frame_epoch == Some(epoch) {
            return;
        }
        session.frame_epoch = Some(epoch);
        self.vm_announce_focus();
        cx.notify();
    }

    /// Applies an event of session `id`. False once that session is over.
    pub(super) fn vm_session_event(
        &mut self,
        id: &SessionId,
        event: VmEvent,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.vm.live(id).is_none() {
            return false;
        }
        self.vm_apply_event(&id.key, event, cx);
        cx.notify();
        true
    }

    /// Applies `event` to target `key`'s session, on screen or parked.
    pub(super) fn vm_apply_event(
        &mut self,
        key: &TargetKey,
        event: VmEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let shown = self.vm.shown.as_ref() == Some(key);
        let Some(session) = self.vm.sessions.get_mut(key) else {
            return;
        };
        match event {
            VmEvent::Status(status) => {
                if shown && matches!(status, VmStatus::Connecting(_) | VmStatus::Disconnected(_)) {
                    self.vm.capture.forget_input();
                }
                match status {
                    VmStatus::Disconnected(detail) => session.end(detail),
                    VmStatus::Connecting(_) => {
                        session.forget_socket();
                        session.status = status;
                    }
                    VmStatus::Connected | VmStatus::TccRequired(_) => session.status = status,
                }
            }
            VmEvent::Hello(hello) => {
                session.hello = Some(hello);
                // A new socket starts on the helper's own display; ask for the viewport's size.
                if !session.configured {
                    session.configured = true;
                    session.requested_size = None;
                    if shown {
                        self.vm_send_size(cx);
                    }
                }
            }
            VmEvent::Config(config) => {
                // Coordinates from the old epoch are dropped by the helper, which releases
                // everything; forget what was held here too.
                session.held_keys.clear();
                session.held_buttons.clear();
                // A paste of either path must not land on the new layout; its write keeps
                // its place for the late answer.
                session.pastes.cancel_all();
                // A new epoch supersedes what the last one reported, but not why its picture is fitted.
                if config.mode == Some(ScreenDisplayMode::Dynamic) {
                    session.resize_error = None;
                }
                session.note = match config.mode {
                    // Only an older helper leaves the mode out: it cannot resize at all.
                    None if session.requested_size.is_some() => Some(CANNOT_RESIZE.to_owned()),
                    Some(ScreenDisplayMode::Fixed) => session.resize_error.clone(),
                    _ => None,
                };
                session.config = Some(config);
                if shown {
                    // Capture stays on; it drops input until a frame of this epoch shows.
                    self.vm.capture.forget_held();
                }
            }
            // Only the answer to the Copy still waiting; one to a cancelled or older read, or to
            // none, is ignored.
            VmEvent::Clipboard(text) => {
                if session.copy_answered() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            VmEvent::ClipboardAck => {
                // The oldest write's answer; a paste dropped meanwhile (a park drops them all)
                // stays dropped. Its V goes out before the next paste's write.
                let answer = session.pastes.ack();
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
            VmEvent::VideoIssue(message) => session.note = Some(message),
            VmEvent::ServerError { code, message } => {
                session.note = Some(format!("{message} ({code})"));
                if code == RESIZE_FAILED {
                    session.resize_error.clone_from(&session.note);
                }
                if code == CLIPBOARD_READ_REFUSED {
                    session.copy_refused();
                }
                // The oldest write failed: its paste with it, and the next may be written.
                if CLIPBOARD_WRITE_ERRORS.contains(&code.as_str())
                    && let Some(write) = session.pastes.fail()
                {
                    self.vm_write_paste(write, cx);
                }
            }
        }
        self.vm_announce_focus();
    }

    /// Whether the session on screen is connected (input may still wait for an epoch).
    fn vm_connected(&self) -> bool {
        self.vm
            .shown_session()
            .is_some_and(RemoteControlSession::connected)
    }

    /// What decides whether the viewer counts as focused for the Annotator.
    pub(super) fn vm_focus_gate(&self) -> FocusGate {
        FocusGate {
            // After the release chord or a click outside, only a click on the viewport
            // hands keys over again.
            in_key_window: self.vm.in_key_window && !self.vm_capture_latched(),
            showing: self.vm.shown.is_some(),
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

    /// Sends `message` to the session on screen.
    pub(super) fn vm_send(&self, message: ScreenClientMessage) -> bool {
        self.vm.shown_session().is_some_and(|s| s.send(message))
    }

    /// [`RemoteControlSession::send_release`] to the session on screen.
    pub(super) fn vm_send_release(&self, message: ScreenClientMessage) {
        if let Some(session) = self.vm.shown_session() {
            session.send_release(message);
        }
    }

    /// Shows `note` under the toolbar of the session on screen.
    pub(super) fn vm_set_note(&mut self, note: impl Into<String>) {
        if let Some(session) = self.vm.shown_session_mut() {
            session.note = Some(note.into());
        }
    }

    /// The epoch input goes out with, or `None` while it must not: no `config` yet, or the
    /// frame on screen is not of the current one.
    pub(super) fn vm_epoch(&self) -> Option<u64> {
        let session = self.vm.shown_session()?;
        input_epoch(session.config.as_ref(), session.frame_epoch)
    }

    /// The shell yields its own shortcuts only while this viewport can receive keys.
    fn vm_keyboard_epoch(&self) -> Option<u64> {
        if self.vm_connected() && !self.vm_capture_latched() {
            self.vm_epoch()
        } else {
            None
        }
    }

    /// Sends text macOS finished composing, and drops what it was composing.
    fn vm_insert_text(&mut self, text: &str, cx: &mut Context<'_, Self>) {
        self.vm_set_marked("");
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

    /// What macOS is composing for the session on screen.
    fn vm_marked(&self) -> &str {
        self.vm.shown_session().map_or("", |s| s.marked.as_str())
    }

    fn vm_set_marked(&mut self, text: &str) {
        if let Some(session) = self.vm.shown_session_mut() {
            text.clone_into(&mut session.marked);
        }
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
            Err(message) => self.vm_set_note(message),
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
        let Some(session) = self.vm.shown_session_mut() else {
            return;
        };
        let (_, write) = session.pastes.push(text, key);
        if let Some(write) = write {
            self.vm_write_paste(write, cx);
        }
    }

    /// Sends a paste's write and starts waiting for its answer.
    fn vm_write_paste(&mut self, write: Write, cx: &mut Context<'_, Self>) {
        let Some(session) = self.vm.shown_session_mut() else {
            return;
        };
        let Write { id: paste, text } = write;
        if !session.send(ScreenClientMessage::SetClipboard { text }) {
            session.pastes.cancel_all();
            session.note = Some("Not connected; nothing pasted.".to_owned());
            return;
        }
        session.pastes.written(paste);
        let id = session.id();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLIPBOARD_ACK_TIMEOUT).await;
            let _ = this.update(cx, |panel, cx| {
                let Some(session) = panel
                    .vm
                    .live_shown(&id)
                    .filter(|session| session.pastes.waiting(paste))
                else {
                    return;
                };
                // Its write's late answer is still taken off the queue.
                let next = session.pastes.cancel(paste);
                session.note =
                    Some("The VM did not confirm the clipboard; nothing pasted.".to_owned());
                if let Some(next) = next {
                    panel.vm_write_paste(next, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// After `Cmd+C` goes up, gives the guest time to copy, then asks for its clipboard.
    pub(super) fn vm_schedule_copy(&mut self, cx: &mut Context<'_, Self>) {
        let Some(session) = self.vm.shown_session_mut() else {
            return;
        };
        let id = session.id();
        session.copy_delay = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_DELAY).await;
            let _ = this.update(cx, |panel, cx| panel.vm_copy(&id, cx));
        }));
    }

    /// Asks the VM of session `id` for its clipboard; the answer goes to the host clipboard.
    fn vm_copy(&mut self, id: &SessionId, cx: &mut Context<'_, Self>) {
        let Some(session) = self.vm.live_shown(id) else {
            return;
        };
        if !session.send(ScreenClientMessage::GetClipboard) {
            return;
        }
        let nonce = session.copy_sent();
        let id = id.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(CLIPBOARD_REPLY_TIMEOUT)
                .await;
            let _ = this.update(cx, |panel, _cx| {
                if let Some(session) = panel.vm.live(&id) {
                    session.copy_pending.take_if(|pending| *pending == nonce);
                }
            });
        })
        .detach();
    }

    /// The display size to ask for: the viewport's, in points. The notice that the picture is fitted does not count:
    /// it comes with a size that failed and goes with one that works, so counting it would ask for one after the other
    /// without end.
    fn vm_viewport_size(&self) -> Option<(u32, u32)> {
        let bounds = self.vm.viewport.get()?;
        Some(dynamic_size(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height + self.vm.fit_notice.get()),
        ))
    }

    /// Asks the live socket for a display of the viewport's current size at once. Without one yet, the next layout asks.
    fn vm_send_size(&mut self, cx: &mut Context<'_, Self>) {
        let Some(size) = self.vm_viewport_size() else {
            return;
        };
        let Some(session) = self.vm.shown_session_mut() else {
            return;
        };
        if session.send(dynamic_configure(size)) {
            session.requested_size = Some(size);
        }
        cx.notify();
    }

    /// The viewport changed size. Once it keeps a size for [`RESIZE_DEBOUNCE`] that is far enough
    /// from the last one asked for, the Mac's display follows it. The socket's first size goes at
    /// once, and so does the first layout after a resume: nothing on screen is being resized yet,
    /// and the helper waits for it before it starts capturing.
    pub(super) fn vm_viewport_resized(&mut self, cx: &mut Context<'_, Self>) {
        let Some(size) = self.vm_viewport_size() else {
            return;
        };
        let Some(session) = self.vm.shown_session_mut() else {
            return;
        };
        let at_once = std::mem::take(&mut session.size_due) || session.requested_size.is_none();
        if !session.follows_viewport(size) {
            return;
        }
        if at_once {
            self.vm_send_size(cx);
            return;
        }
        session.resize_nonce = session.resize_nonce.wrapping_add(1);
        let (id, nonce) = (session.id(), session.resize_nonce);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_DEBOUNCE).await;
            let _ = this.update(cx, |panel, cx| {
                let Some(size) = panel.vm_viewport_size() else {
                    return;
                };
                if panel.vm.live_shown(&id).is_some_and(|session| {
                    session.resize_nonce == nonce && session.follows_viewport(size)
                }) {
                    panel.vm_send_size(cx);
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
                if let Some(session) = self.vm.shown_session_mut() {
                    session.held_keys.press(&key, key_mods);
                }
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
        let Some(press_mods) = self
            .vm
            .shown_session_mut()
            .and_then(|session| session.held_keys.release(&key))
        else {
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

    /// Whether the viewport shows at `position`: the card's corners cut it off.
    fn vm_shows(&self, position: Point<Pixels>) -> bool {
        self.vm.viewport.get().is_none_or(|viewport| {
            let corners = self.card_clip.frame_corners(viewport);
            chrome::rounded_contains(viewport, corners, position)
        })
    }

    pub(super) fn vm_point(&self, position: Point<Pixels>, clamp: bool) -> Option<(f32, f32)> {
        let viewport = self.vm.viewport.get()?;
        let aspect = self.vm.shown_session()?.config?.aspect();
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
        // A press beyond the card's curve is on the outer shell: it leaves the VM as any press
        // outside the viewport does, and `track_focus` must not take the keyboard for it.
        if !self.vm_shows(event.position) {
            window.prevent_default();
            self.vm_capture_click_outside(window, cx);
            return;
        }
        // The click that closes the switcher does only that.
        if self.vm_dismiss_switcher(cx) {
            cx.stop_propagation();
            return;
        }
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
        if let Some(session) = self.vm.shown_session_mut()
            && !session.held_buttons.contains(&button)
        {
            session.held_buttons.push(button);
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
        let Some(session) = self
            .vm
            .shown_session_mut()
            .filter(|session| session.held_buttons.contains(&button))
        else {
            return;
        };
        session.held_buttons.retain(|b| *b != button);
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
        let dragging = event.pressed_button.is_some()
            && self
                .vm
                .shown_session()
                .is_some_and(|session| !session.held_buttons.is_empty());
        if !dragging && !self.vm_shows(event.position) {
            return;
        }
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
        if !self.vm_shows(event.position) {
            return;
        }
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

    /// Whether the list has a VM.
    pub(super) fn lists_vms(&self) -> bool {
        let is_vm = |target: &ScreenTarget| matches!(target, ScreenTarget::Instance(_));
        self.vm.entries.iter().any(is_vm)
    }

    /// The Mac VMs that accept viewers, with a refresh, or a way to look for some. They have no switches: a running one
    /// shares its screen. `None` when `search` leaves none.
    pub(super) fn render_vm_section(
        &self,
        search: &Search,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let palette = Palette::of(&self.tokens);
        let mut card = Card::new(&palette);
        for target in &self.vm.entries {
            let ScreenTarget::Instance(vm) = target else {
                continue;
            };
            let key = target.key();
            let about = format!(
                "Mac virtual machine · {}",
                vm.host.as_deref().unwrap_or("Orbit")
            );
            let state = if vm.current {
                "Ready · this thread"
            } else {
                "Ready"
            };
            if !search.finds(&[&vm.label, &about, "VM Screen Mac desktop", state]) {
                continue;
            }
            card = card.row(
                row(
                    format!("device-vm-{key}"),
                    format!("{}, {about}, {state}", vm.label),
                )
                .conn_tooltip(about, &self.tokens)
                .child(tile(&palette, "superhero/desktop.svg", Kind::Mac))
                .child(copy(&palette, vm.label.clone()).child(note(&palette, state).truncate()))
                .children(self.open_screen_button(key, &vm.label, cx)),
            );
        }
        if card.is_empty() && search.is_on() {
            return None;
        }
        if card.is_empty() && !self.vm.searched {
            let label = Label {
                id: "vm-find".into(),
                spoken: "Find VMs".into(),
                icon: Some("superhero/desktop.svg"),
                text: "Find VMs",
            };
            let find = cx.listener(|panel, _, _, cx| panel.vm_find(cx));
            return Some(
                h_flex()
                    .w_full()
                    .justify_center()
                    .child(button(
                        &palette,
                        Look::Plain,
                        label,
                        &self.tokens,
                        false,
                        find,
                    ))
                    .into_any_element(),
            );
        }
        if card.is_empty() {
            let text = "No Mac VMs found on your nodes";
            card = card.row(status_row("vm-empty-state", text).child(note(&palette, text)));
        }
        let title = "Virtual Machines";
        let refresh = icon_button(
            "vm-refresh-list",
            "panel.vm-refresh-list",
            "superhero/refresh.svg",
            "Refresh VMs",
            &self.tokens,
            BarButtonState::Idle,
            cx.listener(|panel, _, _, cx| panel.vm_find(cx)),
        );
        let header = section_header(&palette, Some("superhero/desktop.svg"), title)
            .child(div().flex_1())
            .child(refresh.test_support());
        Some(section("vm-section", title, header, card))
    }

    /// Whether the Hub lists the screen `key` as ready to open.
    pub(super) fn has_screen(&self, key: &str) -> bool {
        self.vm.entries.iter().any(|target| target.key() == key)
    }

    /// Opens the listed screen `key`. A fleet update may have removed it since its row was drawn.
    pub(super) fn open_screen(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(target) = self.vm.entries.iter().find(|target| target.key() == key) {
            self.vm_open(target.clone(), window, cx);
        }
    }

    /// The open VM's toolbar and live desktop.
    pub(super) fn render_vm_screen(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let Some(session) = self.vm.selected_session() else {
            return div().into_any_element();
        };
        let tokens = &self.tokens;
        let entity = cx.entity();
        let muted = to_hsla(tokens.muted_foreground);
        // The picture and the notices show the state; assistive technology reads it here, where it takes no room.
        let status = div()
            .id("vm-status")
            .a11y(
                gpui_kit::Role::Status,
                "panel.device.vm-status",
                session.status.label(),
            )
            .absolute()
            .top_0()
            .left_0()
            .size(px(1.0))
            .test_support();
        let mut toolbar = chrome::bar(tokens, BarEdge::Top)
            .id("vm-toolbar")
            .a11y(
                gpui_kit::Role::Toolbar,
                "panel.device.vm-toolbar",
                "VM screen toolbar",
            )
            .relative()
            .child(status)
            .child(self.render_vm_switcher(session, cx));
        if matches!(
            session.status,
            VmStatus::Disconnected(_) | VmStatus::Connecting(Some(_))
        ) {
            toolbar = toolbar.child(
                chrome::bar_loose_button("vm-reconnect", tokens, BarButtonState::Idle)
                    .a11y_button("panel.vm-reconnect", "Reconnect")
                    .px(px(8.0))
                    .on_click(cx.listener(|p, _, _, cx| p.vm_reconnect(cx)))
                    .child("Reconnect")
                    .test_support(),
            );
        }
        let mut actions = chrome::bar_group(tokens);
        if self.vm_permission_button_shown() {
            actions = actions.child(
                icon_button_untipped(
                    "vm-keyboard-access",
                    "panel.device.vm-keyboard-access",
                    "superhero/keyboard.svg",
                    PERMISSION_LABEL,
                    tokens,
                    BarButtonState::Idle,
                    cx.listener(|p, _, _, cx| p.vm_open_capture_settings(cx)),
                )
                .conn_tooltip(self.vm_permission_tooltip(), tokens)
                .test_support(),
            );
        }
        let disconnect = icon_button(
            "vm-disconnect",
            "panel.device.vm-disconnect",
            "superhero/unplug.svg",
            "Disconnect",
            tokens,
            BarButtonState::Idle,
            cx.listener(|p, _, _, cx| p.vm_close(cx)),
        );
        let toolbar = toolbar
            .child(actions.child(disconnect.test_support()))
            .test_support();

        let notice = match (&session.status, session.hello, session.note.as_ref()) {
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

        let on_screen = self.vm.shown.is_some();
        let fit_notice = self.vm.fit_notice.clone();
        // The notice is laid out before the viewport, which reads what it took.
        let notes_fit =
            session.notes_fit() && notice.as_ref().map(|(text, _)| text) == session.note.as_ref();
        let viewport_bounds = self.vm.viewport.clone();
        let viewport_on_screen = self.vm.capture.viewport_on_screen.clone();
        let tap_control = Arc::clone(&self.vm.capture.control);
        let input_focus = self.vm.focus.clone();
        let input_entity = entity.clone();
        let resize_entity = entity.clone();
        let surface = session.frame.as_ref().map(PaintableFrame::new);
        let stats = Rc::clone(&session.stats);
        let painted = Rc::clone(&session.painted);
        let painted_id = session.id();
        let paint_entity = entity;
        let card_clip = self.card_clip.clone();
        let bounds_tracker = canvas(
            move |bounds, window, cx| {
                // A closing panel may still lay out: its size is not the next viewport's.
                if !on_screen {
                    return;
                }
                let resized = viewport_bounds
                    .get()
                    .is_none_or(|old| old.size != bounds.size);
                viewport_bounds.set(Some(bounds));
                if !notes_fit {
                    fit_notice.set(px(0.0));
                }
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
                    let corners = card_clip.frame_corners(bounds);
                    if surface.paint(bounds, corners, window, &stats)
                        && painted.replace(Some(shown)) != Some(shown)
                    {
                        // Input may follow what is on screen once it is.
                        cx.defer(move |cx| {
                            paint_entity.update(cx, |panel, cx| {
                                panel.vm_painted(&painted_id, shown.0, shown.1, cx);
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
        if session.frame.is_none() {
            let message = match &session.status {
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
            .child(self.card_clip.background(to_hsla(tokens.background)))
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
                    if !event.modifiers.platform
                        && this.vm.focus.is_focused(window)
                        && let Some(session) = this.vm.shown_session_mut()
                    {
                        for (key, press_mods) in session.held_keys.release_command_keys() {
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
            .on_any_mouse_down(cx.listener(|this, _, _, cx| {
                this.vm_dismiss_switcher(cx);
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.vm_dismiss_switcher(cx);
            }))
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
                    .relative()
                    .when(notes_fit, |el| {
                        let height = self.vm.fit_notice.clone();
                        el.child(
                            canvas(
                                move |bounds, _, _| height.set(bounds.size.height),
                                |_, (), _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                    })
                    .w_full()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(chrome::bar_line(tokens))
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

    /// The bar's selector: the Mac on screen, which opens the menu that switches to another target. It takes the width
    /// the other controls leave.
    fn render_vm_switcher(
        &self,
        session: &RemoteControlSession,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let open = self.workspace_menu == Some(WorkspaceMenu::RemoteTarget);
        let label = session.target.label().to_owned();
        let state = if open {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        let trigger = chrome::bar_button("vm-name", tokens, state)
            .a11y_desc(
                gpui_kit::Role::Button,
                "panel.device.vm-name",
                label.clone(),
                session.status.label(),
            )
            .aria_expanded(open)
            .flex_1()
            .min_w_0()
            .px(px(8.0))
            .gap(px(6.0))
            .text_color(to_hsla(tokens.foreground))
            // The press would close the menu that the click toggles.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(
                cx.listener(|p, _, _, cx| {
                    p.toggle_workspace_menu(WorkspaceMenu::RemoteTarget, cx);
                }),
            )
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(chrome::bar_icon(
                "vm-name",
                "superhero/chevron-down.svg",
                tokens,
                state,
            ))
            .test_support();
        let mut anchor = div()
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .child(chrome::bar_group(tokens).flex_1().min_w_0().child(trigger));
        if open {
            let rows = self.vm.entries.iter().map(|target| {
                let key = target.key();
                let parked = self
                    .vm
                    .sessions
                    .get(&key)
                    .is_some_and(|session| session.park_timer.is_some());
                let entity = cx.entity();
                DeviceMenuEntry::Row(DeviceMenuRow {
                    id: format!("vm-switch-{key}").into(),
                    label: target.label().to_owned().into(),
                    icon: Some("superhero/desktop.svg"),
                    detail: parked.then(|| "Parked".into()),
                    checkbox: false,
                    checked: self.vm.selected_key() == Some(&key),
                    destructive: false,
                    on_select: Box::new(move |window, cx| {
                        entity.update(cx, |p, cx| p.vm_switch(&key, window, cx));
                    }),
                })
            });
            anchor = anchor.child(device_dropdown_menu(
                "vm-switch-menu",
                tokens,
                rows.collect(),
                MenuAnchor::BelowStart(chrome::BAR_CONTROL_PX),
            ));
        }
        anchor.into_any_element()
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
        let utf16: Vec<u16> = self.vm_marked().encode_utf16().collect();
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
        let end = self.vm_marked().encode_utf16().count();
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
        let marked = self.vm_marked();
        (!marked.is_empty()).then(|| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        self.vm_set_marked("");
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
        self.vm_set_marked(new_text);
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
    /// pointer input maps to, within the `corners` of `bounds`. True once it is on screen.
    fn paint(
        self,
        bounds: Bounds<Pixels>,
        corners: gpui_kit::Corners<Pixels>,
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
            chrome::paint_rounded(bounds, corners, window, |window| {
                window.paint_surface(fitted, self.buffer.clone());
            });
            // Metal submits later in this draw. A next-frame callback would add a refresh.
            stats.borrow_mut().present(self.stamp, Instant::now());
            self.presented.mark();
            true
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (fitted, corners, window, stats, self.stamp, self.presented);
            false
        }
    }
}
