//! Full keyboard capture for the Mac screen view, through `conn_video::event_tap`.
//!
//! While Conn is the active app, the viewport has focus in the key window, the helper
//! reports `raw_input` and this Mac grants Accessibility, an active event tap takes every
//! hardware key from this Mac and the view sends it as `raw_key`: Cmd+Space, Cmd+Tab,
//! Mission Control keys and lone modifiers act on the viewed Mac only. Capture first starts
//! on a `Connected` session (its one viewer always controls) and a frame of the current epoch; during a display
//! change it stays on, forgets held keys and drops input until the new epoch shows.
//!
//! Scroll gestures that began over the viewport go out with every field the protocol has
//! (phases, momentum, fixed-point deltas); a completed sideways Spaces swipe becomes one
//! Ctrl+Left or Ctrl+Right there. Clicks carry the modifiers capture holds.
//!
//! Control+Option (without Command or Shift), a click outside the viewport, or losing focus,
//! the window, the app or the stream ends capture and sends `release_all`. After the chord or
//! a click outside, only a new click on the viewport captures again; until then no key, text
//! or Annotator hotkey reaches the VM, even if focus comes back. Without the grant, or when
//! macOS refuses the tap, today's GPUI input path runs unchanged and the toolbar offers the
//! System Settings page.
//!
//! `Cmd+V` sends the host clipboard first and holds the physical V back; the paste goes out
//! once, after the `clipboard_ack` of its own write (the VM answers writes in order), and its
//! V never repeats.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use conn_client::screen::{
    MomentumPhase, PointerKind, RawKeyPhase, ScreenClientMessage, ScrollPhase, mods,
};
#[cfg(not(test))]
use conn_video::event_tap::EventTap;
use conn_video::event_tap::{
    SpaceDirection, TapControl, TapKeyPhase, TapModifiers, TapOutput, TapPermission, TapPoint,
    TapRect, TapScroll, TapSink, keycode,
};
use gpui_kit::{Context, Pixels, Point, Window, px};

use super::DevicePanel;
use super::vm_paste::PasteKey;
use super::vm_stream::{VmStatus, clipboard_payload, mods_of};

/// The toolbar button's label.
pub(super) const PERMISSION_LABEL: &str = "Allow full keyboard control";

/// What decides whether capture runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CaptureGate {
    /// The viewport has focus and its window is the key window of the active app.
    pub(super) in_key_window: bool,
    /// The panel shows a selected VM.
    pub(super) showing: bool,
    /// The helper replays raw input.
    pub(super) raw_input: bool,
    /// This Mac grants Accessibility.
    pub(super) accessibility: bool,
    /// The session is `Connected` (not `TccRequired`).
    pub(super) connected: bool,
    /// A frame of the current epoch shows.
    pub(super) epoch: bool,
    /// The release chord or a click outside ended capture; only a click on the viewport lifts it.
    pub(super) latched: bool,
    /// macOS refused to create the tap.
    pub(super) refused: bool,
}

impl CaptureGate {
    /// Whether capture should run, given whether it runs now: once on, it stays on while a
    /// display change waits for its first frame.
    pub(super) const fn wanted(&self, on: bool) -> bool {
        self.in_key_window
            && self.showing
            && self.raw_input
            && self.accessibility
            && self.connected
            && !self.latched
            && !self.refused
            && (self.epoch || on)
    }
}

/// The screen protocol's `mods` bits for what capture holds.
pub(super) const fn mods_bits(held: TapModifiers) -> u32 {
    let mut bits = 0;
    if held.shift {
        bits |= mods::SHIFT;
    }
    if held.control {
        bits |= mods::CONTROL;
    }
    if held.option {
        bits |= mods::OPTION;
    }
    if held.command {
        bits |= mods::COMMAND;
    }
    if held.caps_lock {
        bits |= mods::CAPS_LOCK;
    }
    if held.function {
        bits |= mods::FUNCTION;
    }
    bits
}

/// A complete scroll event at `(x, y)` of the frame.
pub(super) fn scroll_message(
    epoch: u64,
    (x, y): (f32, f32),
    scroll: TapScroll,
    key_mods: u32,
) -> ScreenClientMessage {
    ScreenClientMessage::Pointer {
        epoch,
        kind: PointerKind::Scroll,
        x,
        y,
        button: None,
        click_count: None,
        dx: Some(scroll.point_dx as f32),
        dy: Some(scroll.point_dy as f32),
        precise: None,
        mods: key_mods,
        fixed_dx: Some(scroll.fixed_dx),
        fixed_dy: Some(scroll.fixed_dy),
        is_continuous: Some(scroll.continuous),
        scroll_phase: ScrollPhase::try_from(scroll.phase).ok(),
        momentum_phase: MomentumPhase::try_from(scroll.momentum).ok(),
    }
}

/// The arrow that switches to the Space a swipe would have shown.
pub(super) const fn space_key(direction: SpaceDirection) -> u16 {
    match direction {
        SpaceDirection::Left => keycode::LEFT_ARROW,
        SpaceDirection::Right => keycode::RIGHT_ARROW,
    }
}

/// Whether `Cmd+V` with these `mods` is a paste: Command without Control or Option.
const fn is_paste(key: u16, key_mods: u32) -> bool {
    key == keycode::ANSI_V
        && key_mods & (mods::COMMAND | mods::CONTROL | mods::OPTION) == mods::COMMAND
}

/// Whether releasing a key pressed with `press_mods` copies: `Cmd+C` alone.
const fn is_copy(key: u16, press_mods: u32) -> bool {
    key == keycode::ANSI_C && press_mods & !mods::CAPS_LOCK == mods::COMMAND
}

/// A raw key down on the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawHeld {
    /// The modifiers at the press.
    mods: u32,
    /// Its physical repeats go out too; a paste's V never repeats, so it pastes once.
    repeats: bool,
    /// Already released on the VM (a paste that put back the modifiers lifted meanwhile):
    /// the physical release sends nothing.
    released_on_vm: bool,
}

/// Why capture ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// `release_all` still has to go out.
    Release,
    /// The caller already sent it.
    Released,
}

/// A tap that never starts: tests drive capture through [`DevicePanel::vm_tap_output`].
#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct FakeTap {
    /// Why `start` fails, if it does.
    pub(super) refuse: Option<String>,
    pub(super) enabled: bool,
    pub(super) starts: usize,
    pub(super) enables: usize,
    /// A tap exists, and how many were created.
    pub(super) created: bool,
    pub(super) creations: usize,
    /// What `permission()` would read.
    pub(super) os_permission: TapPermission,
    pub(super) prompts: usize,
    pub(super) opened: Vec<&'static str>,
    /// Where the scroll GPUI is dispatching came from, as AppKit's current event says.
    pub(super) scroll_source: Option<i64>,
}

/// Capture's state on the panel.
pub(super) struct Capture {
    pub(super) control: Arc<TapControl>,
    #[cfg_attr(test, expect(dead_code, reason = "tests never start a tap"))]
    sink: TapSink,
    #[cfg(not(test))]
    tap: Option<EventTap>,
    #[cfg(test)]
    pub(super) fake: FakeTap,
    /// The tap captures for this view.
    pub(super) on: bool,
    pub(super) latched: bool,
    refused: bool,
    /// The note that says why macOS refused the tap, cleared once a tap starts.
    refused_note: Option<String>,
    pub(super) permission: TapPermission,
    prompted: bool,
    /// The modifiers capture holds, as its last output said.
    pub(super) mods: TapModifiers,
    /// Raw keys down on the VM, and their modifiers at the press.
    raw_down: HashMap<u16, RawHeld>,
    /// The viewport in the tap's global coordinates, as its last layout placed it.
    pub(super) viewport_on_screen: Rc<std::cell::Cell<Option<TapRect>>>,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("on", &self.on)
            .field("latched", &self.latched)
            .field("permission", &self.permission)
            .finish_non_exhaustive()
    }
}

impl Capture {
    pub(super) fn new(sink: TapSink) -> Self {
        Self {
            control: Arc::default(),
            sink,
            #[cfg(not(test))]
            tap: None,
            #[cfg(test)]
            fake: FakeTap::default(),
            on: false,
            latched: false,
            refused: false,
            refused_note: None,
            #[cfg(not(test))]
            permission: conn_video::event_tap::permission(),
            #[cfg(test)]
            permission: TapPermission::default(),
            prompted: false,
            mods: TapModifiers::default(),
            raw_down: HashMap::new(),
            viewport_on_screen: Rc::default(),
        }
    }

    /// Forgets what is held on the VM. Held-back pastes live in the panel's paste queue.
    pub(super) fn forget_input(&mut self) {
        self.raw_down.clear();
        self.mods = TapModifiers::default();
    }

    /// A display change: the helper released everything, so the tap forgets it too.
    pub(super) fn forget_held(&mut self) {
        self.forget_input();
        self.control.forget_held();
    }

    /// Starts capture, creating the tap on first use.
    fn start(&mut self) -> Result<(), String> {
        #[cfg(not(test))]
        if self.tap.is_none() {
            let tap = EventTap::start(Arc::clone(&self.control), Arc::clone(&self.sink))
                .map_err(|error| error.to_string())?;
            self.tap = Some(tap);
        }
        #[cfg(test)]
        {
            if let Some(reason) = &self.fake.refuse {
                return Err(reason.clone());
            }
            if !self.fake.created {
                self.fake.created = true;
                self.fake.creations += 1;
            }
            self.fake.starts += 1;
        }
        self.control.capture();
        self.enable();
        Ok(())
    }

    fn enable(&mut self) {
        #[cfg(not(test))]
        if let Some(tap) = &self.tap {
            tap.enable();
        }
        #[cfg(test)]
        {
            self.fake.enabled = true;
            self.fake.enables += 1;
        }
    }

    fn stop(&mut self) {
        self.control.stop_capture();
        #[cfg(not(test))]
        if let Some(tap) = &self.tap {
            tap.disable();
        }
        #[cfg(test)]
        {
            self.fake.enabled = false;
        }
    }

    /// Stops the tap and its thread, as panel teardown does.
    pub(super) fn shutdown(&mut self) {
        self.stop();
        self.on = false;
        self.discard_tap();
    }

    /// Drops the tap and its thread; the next start creates a new one. macOS fixes a tap's
    /// events when it is created (without Input Monitoring it may get no keys), so a grant
    /// changed since needs a new tap.
    fn discard_tap(&mut self) {
        #[cfg(not(test))]
        {
            self.tap = None;
        }
        #[cfg(test)]
        {
            self.fake.created = false;
        }
    }

    /// What `permission()` reads now.
    fn read_permission(&self) -> TapPermission {
        #[cfg(not(test))]
        {
            conn_video::event_tap::permission()
        }
        #[cfg(test)]
        {
            self.fake.os_permission
        }
    }
}

impl DevicePanel {
    pub(super) fn vm_capture_gate(&self) -> CaptureGate {
        let capture = &self.vm.capture;
        CaptureGate {
            in_key_window: self.vm.in_key_window,
            showing: self.vm.shown.is_some(),
            raw_input: self.vm_raw_input(),
            accessibility: capture.permission.accessibility,
            connected: self
                .vm
                .shown_session()
                .is_some_and(|session| session.status == VmStatus::Connected),
            epoch: self.vm_epoch().is_some(),
            latched: capture.latched || capture.control.is_latched(),
            refused: capture.refused,
        }
    }

    /// Whether the helper replays raw input.
    pub(super) fn vm_raw_input(&self) -> bool {
        self.vm
            .shown_session()
            .and_then(|session| session.hello)
            .is_some_and(|hello| hello.raw_input)
    }

    /// Starts or ends capture to match the view, and blocks input while no frame of the
    /// current epoch shows.
    pub(super) fn vm_sync_capture(&mut self) {
        let wanted = self.vm_capture_gate().wanted(self.vm.capture.on);
        if wanted && !self.vm.capture.on {
            match self.vm.capture.start() {
                Ok(()) => {
                    self.vm.capture.on = true;
                    self.vm.capture.forget_input();
                    if let Some(reason) = self.vm.capture.refused_note.take()
                        && let Some(session) = self.vm.shown_session_mut()
                    {
                        session.note.take_if(|note| *note == reason);
                    }
                }
                Err(reason) => {
                    self.vm.capture.refused = true;
                    self.vm_set_note(reason.clone());
                    self.vm.capture.refused_note = Some(reason);
                }
            }
        } else if !wanted && self.vm.capture.on {
            self.vm_capture_off(Exit::Release);
        }
        if self.vm.capture.on {
            if self.vm_epoch().is_some() {
                self.vm.capture.control.unblock();
            } else {
                self.vm.capture.control.block();
            }
        }
    }

    fn vm_capture_off(&mut self, exit: Exit) {
        self.vm.capture.stop();
        self.vm.capture.on = false;
        self.vm.capture.forget_input();
        // `release_all` drops what waits too; the writes keep their places for late answers.
        self.vm_cancel_pastes();
        // A focus loss already released everything.
        if exit == Exit::Release && self.vm.in_key_window {
            self.vm_send_release(ScreenClientMessage::ReleaseAll);
        }
    }

    /// The shown session leaves the screen: capture ends with it, and its park or close releases
    /// everything. The next session's own frame starts capture again.
    pub(super) fn vm_capture_leave(&mut self) {
        if self.vm.capture.on {
            self.vm_capture_off(Exit::Released);
        }
    }

    fn vm_cancel_pastes(&mut self) {
        if let Some(session) = self.vm.shown_session_mut() {
            session.pastes.cancel_all();
        }
    }

    /// A click on the viewport: the only thing that lifts the latch, and a new try at a tap
    /// macOS refused.
    pub(super) fn vm_capture_click(&mut self) {
        self.vm.capture.latched = false;
        self.vm.capture.refused = false;
        self.vm.capture.control.unlatch();
    }

    /// A click outside the viewport gives the keyboard back while capture runs.
    pub(super) fn vm_capture_click_outside(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.vm.capture.on {
            return;
        }
        self.vm.capture.latched = true;
        if self.vm.focus.is_focused(window) {
            window.blur(cx);
        }
        self.vm.in_key_window = false;
        self.vm.reset_input();
        self.vm_send_release(ScreenClientMessage::ReleaseAll);
        self.vm_capture_off(Exit::Released);
        self.vm_announce_focus();
        cx.notify();
    }

    /// Reads Accessibility and Input Monitoring again, as Conn becomes active.
    /// A change ends capture and drops the tap, so the next capture asks macOS for a new one
    /// with what is granted now.
    pub(super) fn vm_refresh_permission(&mut self) {
        let permission = self.vm.capture.read_permission();
        if permission == self.vm.capture.permission {
            return;
        }
        self.vm.capture.permission = permission;
        if self.vm.capture.on {
            self.vm_capture_off(Exit::Release);
        }
        self.vm.capture.discard_tap();
    }

    /// Whether the toolbar offers the System Settings page.
    pub(super) fn vm_permission_button_shown(&self) -> bool {
        self.vm_raw_input() && self.vm.capture.permission.missing()
    }

    /// The tooltip of the toolbar's permission button.
    pub(super) fn vm_permission_tooltip(&self) -> &'static str {
        if self.vm.capture.permission.accessibility {
            "Allow Input Monitoring so every key goes to the viewed Mac"
        } else {
            "Allow Accessibility so every key goes to the viewed Mac"
        }
    }

    /// Opens the System Settings page for what is missing. The first click asks for
    /// Accessibility too, so Conn appears in its list.
    pub(super) fn vm_open_capture_settings(&mut self, cx: &mut Context<'_, Self>) {
        let permission = self.vm.capture.permission;
        if !permission.accessibility && !self.vm.capture.prompted {
            self.vm.capture.prompted = true;
            #[cfg(not(test))]
            conn_video::event_tap::prompt_accessibility();
            #[cfg(test)]
            {
                self.vm.capture.fake.prompts += 1;
            }
        }
        let url = permission.settings_url();
        #[cfg(not(test))]
        cx.open_url(url);
        #[cfg(test)]
        {
            self.vm.capture.fake.opened.push(url);
            let _ = cx;
        }
    }

    /// Places the viewport in the tap's global coordinates, after a layout or a window move.
    pub(super) fn vm_update_viewport_on_screen(&self, window: &Window) {
        let Some(bounds) = self.vm.viewport.get() else {
            return;
        };
        place_viewport(
            &self.vm.capture.viewport_on_screen,
            &self.vm.capture.control,
            window,
            bounds,
        );
    }

    /// The modifiers a pointer event carries. While capture runs, the ones it swallowed join
    /// the event's own, so Cmd+click works whether or not the tap gets keys (Input Monitoring
    /// refused, secure input).
    pub(super) fn vm_pointer_mods(&self, modifiers: &gpui_kit::Modifiers) -> u32 {
        if self.vm.capture.on {
            mods_bits(self.vm.capture.mods) | mods_of(modifiers)
        } else {
            mods_of(modifiers)
        }
    }

    /// The release chord or a click outside ended capture, and no click on the viewport
    /// lifted it yet: no key, text or hotkey goes to the VM meanwhile.
    pub(super) fn vm_capture_latched(&self) -> bool {
        self.vm.capture.latched || self.vm.capture.control.is_latched()
    }

    /// Handles what the tap hands over.
    pub(super) fn vm_tap_output(
        &mut self,
        output: TapOutput,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match output {
            TapOutput::Released => self.vm_capture_released(window, cx),
            TapOutput::Disabled => self.vm_capture_disabled(),
            // Late output of a capture the view already ended.
            _ if !self.vm.capture.on => {}
            TapOutput::Key {
                phase,
                keycode: key,
                mods: held,
                repeat,
            } => {
                self.vm.capture.mods = held;
                self.vm_raw_key(phase, key, mods_bits(held), repeat, cx);
            }
            TapOutput::Scroll {
                location,
                scroll,
                mods: held,
            } => self.vm_raw_scroll(location, scroll, mods_bits(held)),
            TapOutput::SwitchSpace {
                direction,
                mods: held,
            } => self.vm_raw_space(direction, mods_bits(held)),
        }
        cx.notify();
    }

    /// Control+Option: stop forwarding, release everything on the VM and blur the viewport.
    fn vm_capture_released(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.vm.capture.latched = true;
        if self.vm.capture.on {
            self.vm.reset_input();
            self.vm_send_release(ScreenClientMessage::ReleaseAll);
            self.vm_capture_off(Exit::Released);
        }
        // The blur that follows must not release again.
        self.vm.in_key_window = false;
        if self.vm.focus.is_focused(window) {
            window.blur(cx);
        }
        self.vm_announce_focus();
    }

    /// macOS turned the tap off: release everything, and turn it on again only if every
    /// condition still holds.
    fn vm_capture_disabled(&mut self) {
        if !self.vm.capture.on {
            return;
        }
        self.vm.capture.forget_input();
        // The tap forgot the held V too: a paste waiting for it must not land later.
        self.vm_cancel_pastes();
        self.vm_send_release(ScreenClientMessage::ReleaseAll);
        if self.vm_capture_gate().wanted(true) {
            self.vm.capture.enable();
        } else {
            self.vm_capture_off(Exit::Released);
        }
    }

    fn vm_raw_key(
        &mut self,
        phase: TapKeyPhase,
        key: u16,
        key_mods: u32,
        repeat: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        let message = |phase| ScreenClientMessage::RawKey {
            epoch,
            phase,
            keycode: key,
            mods: key_mods,
        };
        match phase {
            TapKeyPhase::Flags => {
                self.vm_send(message(RawKeyPhase::Flags));
            }
            TapKeyPhase::Down if repeat => {
                // A held-back, dropped or pasted V does not repeat on the VM.
                if self
                    .vm
                    .capture
                    .raw_down
                    .get(&key)
                    .is_some_and(|held| held.repeats)
                {
                    self.vm_send(message(RawKeyPhase::Down));
                }
            }
            TapKeyPhase::Down => {
                if is_paste(key, key_mods) {
                    self.vm_raw_paste(key_mods, cx);
                    return;
                }
                self.vm.capture.raw_down.insert(
                    key,
                    RawHeld {
                        mods: key_mods,
                        repeats: true,
                        released_on_vm: false,
                    },
                );
                self.vm_send(message(RawKeyPhase::Down));
            }
            TapKeyPhase::Up => {
                // The physical V of the newest paste still waiting went up.
                if key == keycode::ANSI_V
                    && !self.vm.capture.raw_down.contains_key(&key)
                    && self
                        .vm
                        .shown_session_mut()
                        .is_some_and(|session| session.pastes.release_v())
                {
                    return;
                }
                let Some(held) = self.vm.capture.raw_down.remove(&key) else {
                    return;
                };
                if held.released_on_vm {
                    return;
                }
                self.vm_send_release(message(RawKeyPhase::Up));
                if is_copy(key, held.mods) {
                    self.vm_schedule_copy(cx);
                }
            }
        }
    }

    /// `Cmd+V`: the host clipboard goes over first; V waits for the acknowledgement.
    fn vm_raw_paste(&mut self, key_mods: u32, cx: &mut Context<'_, Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        match clipboard_payload(text) {
            Err(message) => self.vm_set_note(message),
            // Nothing to send (an image, or nothing): paste the VM's own clipboard at once,
            // still once, through V-up.
            Ok(None) => {
                if let Some(epoch) = self.vm_epoch() {
                    self.vm.capture.raw_down.insert(
                        keycode::ANSI_V,
                        RawHeld {
                            mods: key_mods,
                            repeats: false,
                            released_on_vm: false,
                        },
                    );
                    self.vm_send(ScreenClientMessage::RawKey {
                        epoch,
                        phase: RawKeyPhase::Down,
                        keycode: keycode::ANSI_V,
                        mods: key_mods,
                    });
                }
            }
            // Each press pastes once, after its own write is acknowledged.
            Ok(Some(text)) => self.vm_queue_paste(
                text,
                PasteKey::Raw {
                    mods: key_mods,
                    released: false,
                },
                cx,
            ),
        }
    }

    /// The VM has the clipboard: press the held-back V once, and release it if it is up.
    /// Its press carries the paste's Command even if Command went up meanwhile; its release
    /// carries what is held now, so the VM lets go of that Command again.
    pub(super) fn vm_raw_paste_ack(&mut self, paste_mods: u32, released: bool) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        self.vm_send(ScreenClientMessage::RawKey {
            epoch,
            phase: RawKeyPhase::Down,
            keycode: keycode::ANSI_V,
            mods: paste_mods,
        });
        if released {
            self.vm_send_release(ScreenClientMessage::RawKey {
                epoch,
                phase: RawKeyPhase::Up,
                keycode: keycode::ANSI_V,
                mods: mods_bits(self.vm.capture.mods),
            });
        } else {
            let now = mods_bits(self.vm.capture.mods);
            // A modifier changed before the answer (Command or Shift went up): release V at
            // once with what is held now, so the VM lets go of what V brought back; the
            // physical release sends nothing.
            let restore = now != paste_mods;
            if restore {
                self.vm_send_release(ScreenClientMessage::RawKey {
                    epoch,
                    phase: RawKeyPhase::Up,
                    keycode: keycode::ANSI_V,
                    mods: now,
                });
            }
            // Still held: its repeats never go out.
            self.vm.capture.raw_down.insert(
                keycode::ANSI_V,
                RawHeld {
                    mods: paste_mods,
                    repeats: false,
                    released_on_vm: restore,
                },
            );
        }
    }

    /// Where the scroll GPUI is dispatching came from (see `event_tap::current_scroll_source`).
    pub(super) fn vm_scroll_source(&self) -> Option<i64> {
        #[cfg(not(test))]
        {
            conn_video::event_tap::current_scroll_source()
        }
        #[cfg(test)]
        {
            self.vm.capture.fake.scroll_source
        }
    }

    /// A window point for a point in the tap's global coordinates.
    fn vm_local_point(&self, location: TapPoint) -> Option<Point<Pixels>> {
        let on_screen = self.vm.capture.viewport_on_screen.get()?;
        let viewport = self.vm.viewport.get()?;
        Some(Point {
            x: viewport.origin.x + px((location.x - on_screen.x) as f32),
            y: viewport.origin.y + px((location.y - on_screen.y) as f32),
        })
    }

    fn vm_raw_scroll(&self, location: TapPoint, scroll: TapScroll, key_mods: u32) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        // A gesture that began inside keeps going at the frame's edge.
        let Some(point) = self
            .vm_local_point(location)
            .and_then(|local| self.vm_point(local, true))
        else {
            return;
        };
        self.vm_send(scroll_message(epoch, point, scroll, key_mods));
    }

    /// A completed Spaces swipe: one Ctrl+arrow, with what is held besides.
    fn vm_raw_space(&self, direction: SpaceDirection, key_mods: u32) {
        let Some(epoch) = self.vm_epoch() else {
            return;
        };
        let key = space_key(direction);
        self.vm_send(ScreenClientMessage::RawKey {
            epoch,
            phase: RawKeyPhase::Down,
            keycode: key,
            mods: key_mods | mods::CONTROL,
        });
        self.vm_send_release(ScreenClientMessage::RawKey {
            epoch,
            phase: RawKeyPhase::Up,
            keycode: key,
            mods: key_mods,
        });
    }
}

/// Stores where `bounds` (window coordinates) is on screen, for the tap and for scrolls.
pub(super) fn place_viewport(
    slot: &std::cell::Cell<Option<TapRect>>,
    control: &TapControl,
    window: &Window,
    bounds: gpui_kit::Bounds<Pixels>,
) {
    let local = TapRect {
        x: f64::from(f32::from(bounds.origin.x)),
        y: f64::from(f32::from(bounds.origin.y)),
        width: f64::from(f32::from(bounds.size.width)),
        height: f64::from(f32::from(bounds.size.height)),
    };
    if let Some(on_screen) = conn_video::event_tap::viewport_on_screen(window, local)
        && slot.get() != Some(on_screen)
    {
        slot.set(Some(on_screen));
        control.set_viewport(Some(on_screen));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY: CaptureGate = CaptureGate {
        in_key_window: true,
        showing: true,
        raw_input: true,
        accessibility: true,
        connected: true,
        epoch: true,
        latched: false,
        refused: false,
    };

    #[test]
    fn vm_capture_gate_needs_every_condition_and_holds_through_a_display_change() {
        assert!(READY.wanted(false), "starts");
        for (gate, why) in [
            (
                CaptureGate {
                    in_key_window: false,
                    ..READY
                },
                "focus, window or app",
            ),
            (
                CaptureGate {
                    showing: false,
                    ..READY
                },
                "hidden or closed",
            ),
            (
                CaptureGate {
                    raw_input: false,
                    ..READY
                },
                "an older helper",
            ),
            (
                CaptureGate {
                    accessibility: false,
                    ..READY
                },
                "no Accessibility",
            ),
            (
                CaptureGate {
                    connected: false,
                    ..READY
                },
                "TCC required or reconnecting",
            ),
            (
                CaptureGate {
                    latched: true,
                    ..READY
                },
                "released by the chord",
            ),
            (
                CaptureGate {
                    refused: true,
                    ..READY
                },
                "macOS refused the tap",
            ),
        ] {
            assert!(!gate.wanted(false), "{why}: does not start");
            assert!(!gate.wanted(true), "{why}: ends");
        }
        let no_frame = CaptureGate {
            epoch: false,
            ..READY
        };
        assert!(!no_frame.wanted(false), "first needs a frame of the epoch");
        assert!(no_frame.wanted(true), "stays on through a display change");
    }

    #[test]
    fn vm_capture_maps_modifiers_paste_copy_and_scroll_fields() {
        let all = TapModifiers {
            shift: true,
            control: true,
            option: true,
            command: true,
            function: true,
            caps_lock: true,
        };
        assert_eq!(mods_bits(all), mods::ALL);
        assert_eq!(mods_bits(TapModifiers::default()), 0);
        assert!(is_paste(keycode::ANSI_V, mods::COMMAND | mods::SHIFT));
        assert!(!is_paste(keycode::ANSI_V, mods::COMMAND | mods::OPTION));
        assert!(!is_paste(keycode::ANSI_C, mods::COMMAND));
        assert!(is_copy(keycode::ANSI_C, mods::COMMAND | mods::CAPS_LOCK));
        assert!(!is_copy(keycode::ANSI_C, mods::COMMAND | mods::SHIFT));
        assert_eq!(space_key(SpaceDirection::Left), keycode::LEFT_ARROW);
        let unknown = scroll_message(
            3,
            (0.5, 0.5),
            TapScroll {
                phase: 3,
                momentum: 9,
                ..TapScroll::default()
            },
            0,
        );
        assert!(
            matches!(
                unknown,
                ScreenClientMessage::Pointer {
                    scroll_phase: None,
                    momentum_phase: None,
                    is_continuous: Some(false),
                    ..
                }
            ),
            "an unknown phase is left out"
        );
    }
}
