//! Full keyboard and trackpad capture for the Mac screen view: an active `CGEventTap` at
//! `kCGHIDEventTap` (head insert, default option) behind a safe API.
//!
//! While the view captures, every hardware key, modifier change, scroll over the viewport and
//! sideways Spaces swipe that began over it is taken from this Mac and handed to the view as a
//! [`TapOutput`]. Events other apps post (a source process ID other than 0, such as dictation
//! or a text expander) always pass, so the view's normal input path sees them once.
//!
//! The decisions live in [`TapCore`], plain Rust tested without any permission. The view
//! steers it through [`TapControl`]'s atomics and never shares a lock the callback waits for:
//! the callback runs on its own thread and run loop, so a stalled main thread can never trap
//! the keyboard. Control+Option (without Command or Shift) ends capture inside the callback.
//!
//! [`EventTap`] owns the tap and its thread. [`permission`] reads Accessibility and Input
//! Monitoring, [`prompt_accessibility`] adds the app to the Accessibility list, and
//! [`viewport_on_screen`] places a window-local rectangle in the tap's global coordinates.
//! Off macOS the tap cannot start and permission reads as missing.
//!
//! Nothing here logs or stores what is typed.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// How far apart (points) a scroll the view sees may be from the posted one the tap passed.
const POSTED_SCROLL_SLOP: f64 = 1.0;
/// How many posted scrolls the view may not have seen yet.
const POSTED_SCROLL_BACKLOG: usize = 64;

/// macOS virtual key codes (`kVK_*`) the capture rules name.
pub mod keycode {
    pub const ANSI_C: u16 = 0x08;
    pub const ANSI_V: u16 = 0x09;
    pub const TAB: u16 = 0x30;
    pub const SPACE: u16 = 0x31;
    pub const ESCAPE: u16 = 0x35;
    pub const RIGHT_COMMAND: u16 = 0x36;
    pub const COMMAND: u16 = 0x37;
    pub const SHIFT: u16 = 0x38;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const OPTION: u16 = 0x3A;
    pub const CONTROL: u16 = 0x3B;
    pub const RIGHT_SHIFT: u16 = 0x3C;
    pub const RIGHT_OPTION: u16 = 0x3D;
    pub const RIGHT_CONTROL: u16 = 0x3E;
    pub const FUNCTION: u16 = 0x3F;
    pub const LEFT_ARROW: u16 = 0x7B;
    pub const RIGHT_ARROW: u16 = 0x7C;
}

/// `CGEventFlags` bits: the generic modifier masks and the device-dependent side of each key
/// (`NX_DEVICE*KEYMASK`).
pub mod flags {
    pub const ALPHA_SHIFT: u64 = 0x0001_0000;
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const OPTION: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;
    pub const FUNCTION: u64 = 0x0080_0000;
    pub const DEVICE_LEFT_CONTROL: u64 = 0x0000_0001;
    pub const DEVICE_LEFT_SHIFT: u64 = 0x0000_0002;
    pub const DEVICE_RIGHT_SHIFT: u64 = 0x0000_0004;
    pub const DEVICE_LEFT_COMMAND: u64 = 0x0000_0008;
    pub const DEVICE_RIGHT_COMMAND: u64 = 0x0000_0010;
    pub const DEVICE_LEFT_OPTION: u64 = 0x0000_0020;
    pub const DEVICE_RIGHT_OPTION: u64 = 0x0000_0040;
    pub const DEVICE_RIGHT_CONTROL: u64 = 0x0000_2000;
}

/// The undocumented Dock gesture fields of event types 29 (gesture) and 30 (Dock control).
pub mod gesture {
    /// Field 110, the IOHID event type: [`DOCK_SWIPE`] for a Spaces or Mission Control swipe.
    pub const DOCK_SWIPE: i64 = 23;
    /// Field 123, the swipe's axis.
    pub const AXIS_HORIZONTAL: i64 = 1;
    pub const AXIS_VERTICAL: i64 = 2;
    /// Field 132, the gesture phase.
    pub const PHASE_BEGAN: i64 = 1;
    pub const PHASE_CHANGED: i64 = 2;
    pub const PHASE_ENDED: i64 = 4;
    pub const PHASE_CANCELLED: i64 = 8;
    /// How far (field 124) a swipe must be when the fingers lift to switch Spaces.
    pub const COMMIT_PROGRESS: f64 = 0.2;
}

/// `kCGScrollWheelEventScrollPhase` values that start a gesture.
const SCROLL_PHASE_BEGAN: u8 = 1;
const SCROLL_PHASE_MAY_BEGIN: u8 = 128;

/// A point in the tap's global coordinates: points, origin at the top left of the main display.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapPoint {
    pub x: f64,
    pub y: f64,
}

/// A rectangle in the tap's global coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl TapRect {
    /// Whether `point` lies inside, edges included on the top and left.
    #[must_use]
    pub fn contains(&self, point: TapPoint) -> bool {
        point.x >= self.x
            && point.y >= self.y
            && point.x < self.x + self.width
            && point.y < self.y + self.height
    }
}

/// The modifiers capture holds, from the keys it saw go down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TapModifiers {
    pub shift: bool,
    pub control: bool,
    pub option: bool,
    pub command: bool,
    pub function: bool,
    pub caps_lock: bool,
}

/// What kind of event the tap saw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TapEventKind {
    #[default]
    Other,
    KeyDown,
    KeyUp,
    FlagsChanged,
    ScrollWheel,
    /// Type 29, a gesture's companion event.
    Gesture,
    /// Type 30, the Dock's control event.
    DockControl,
    /// macOS turned the tap off: its callback took too long, or input arrived it may not see.
    TapDisabled,
}

impl TapEventKind {
    /// The kind of a `CGEventType`.
    #[must_use]
    pub const fn from_cg(event_type: u32) -> Self {
        match event_type {
            10 => Self::KeyDown,
            11 => Self::KeyUp,
            12 => Self::FlagsChanged,
            22 => Self::ScrollWheel,
            29 => Self::Gesture,
            30 => Self::DockControl,
            0xFFFF_FFFE | 0xFFFF_FFFF => Self::TapDisabled,
            _ => Self::Other,
        }
    }
}

/// A scroll event's fields, as macOS gives them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapScroll {
    /// Whole point deltas (`kCGScrollWheelEventPointDeltaAxis2` / `Axis1`).
    pub point_dx: i64,
    pub point_dy: i64,
    /// Fractional fixed-point deltas (`kCGScrollWheelEventFixedPtDeltaAxis2` / `Axis1`).
    pub fixed_dx: f64,
    pub fixed_dy: f64,
    /// A trackpad or Magic Mouse, not a wheel.
    pub continuous: bool,
    /// `kCGScrollWheelEventScrollPhase` and `kCGScrollWheelEventMomentumPhase`.
    pub phase: u8,
    pub momentum: u8,
}

/// A Dock gesture's fields (undocumented: 110, 123, 124 and 132).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapGesture {
    pub hid_type: i64,
    pub axis: i64,
    pub progress: f64,
    pub phase: i64,
}

/// One event, read from the `CGEvent` the callback got.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapEvent {
    pub kind: TapEventKind,
    pub keycode: u16,
    pub flags: u64,
    pub autorepeat: bool,
    /// `kCGEventSourceUnixProcessID`: 0 for hardware, the poster's process otherwise.
    pub source_pid: i64,
    pub location: TapPoint,
    pub scroll: TapScroll,
    pub gesture: TapGesture,
}

/// What the callback does with an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// This Mac gets it.
    Pass,
    /// This Mac never sees it.
    Swallow,
}

/// What a captured key does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapKeyPhase {
    Down,
    Up,
    /// Caps Lock toggled: `mods.caps_lock` is the new state.
    Flags,
}

/// The Space a completed sideways swipe would have shown here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceDirection {
    Left,
    Right,
}

/// What capture hands the view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TapOutput {
    /// A key went down (again, for `repeat`) or up. `mods` is the whole set capture holds
    /// after it.
    Key {
        phase: TapKeyPhase,
        keycode: u16,
        mods: TapModifiers,
        repeat: bool,
    },
    /// A scroll of a gesture that began over the viewport, or a wheel turn over it.
    Scroll {
        location: TapPoint,
        scroll: TapScroll,
        mods: TapModifiers,
    },
    /// A completed sideways Spaces swipe.
    SwitchSpace {
        direction: SpaceDirection,
        mods: TapModifiers,
    },
    /// Control+Option: capture ended. The rest of the chord is swallowed until both are up.
    Released,
    /// macOS turned the tap off; what was held is forgotten.
    Disabled,
}

/// The view's side of capture: atomics the callback reads without waiting.
#[derive(Debug)]
pub struct TapControl {
    want: AtomicBool,
    generation: AtomicU64,
    blocked: AtomicBool,
    forget: AtomicU64,
    latched: AtomicBool,
    releasing: AtomicBool,
    /// Where scrolls other apps posted over the viewport were, sent without waiting by the
    /// callback. Only these take the view's own scroll path; hardware scrolls the tap leaves
    /// to this Mac (a gesture that began outside) do not.
    posted_scrolls: Sender<TapPoint>,
    /// The view's end, and the posted scrolls it has not seen yet.
    posted_seen: Mutex<(Receiver<TapPoint>, VecDeque<TapPoint>)>,
    viewport: Mutex<Option<TapRect>>,
}

impl Default for TapControl {
    fn default() -> Self {
        let (posted_scrolls, receiver) = mpsc::channel();
        Self {
            want: AtomicBool::default(),
            generation: AtomicU64::default(),
            blocked: AtomicBool::default(),
            forget: AtomicU64::default(),
            latched: AtomicBool::default(),
            releasing: AtomicBool::default(),
            posted_scrolls,
            posted_seen: Mutex::new((receiver, VecDeque::new())),
            viewport: Mutex::default(),
        }
    }
}

/// What the callback reads from [`TapControl`] for one event.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapInputs {
    /// The view wants capture.
    pub want: bool,
    /// Bumped each time the view starts capture; a new one starts afresh.
    pub generation: u64,
    /// Input is dropped (a display change waits for its first frame).
    pub blocked: bool,
    /// Bumped when held keys must be forgotten.
    pub forget: u64,
    /// The release chord ended capture; only the view lifts it.
    pub latched: bool,
    /// The viewport in global coordinates.
    pub viewport: Option<TapRect>,
}

impl TapControl {
    /// Starts capture afresh, unless it already runs.
    pub fn capture(&self) {
        if !self.want.swap(true, Ordering::AcqRel) {
            if let Ok(mut seen) = self.posted_seen.lock() {
                let (receiver, pending) = &mut *seen;
                while receiver.try_recv().is_ok() {}
                pending.clear();
            }
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Whether the scroll the view's own path sees at `at` (global coordinates) is one another
    /// app posted over the viewport. Each posted scroll answers once; ones the view never saw
    /// before it are dropped. Anything else is a hardware scroll the tap left to this Mac.
    /// Called by the view only.
    pub fn take_posted_scroll(&self, at: TapPoint) -> bool {
        let Ok(mut seen) = self.posted_seen.lock() else {
            return false;
        };
        let (receiver, pending) = &mut *seen;
        pending.extend(receiver.try_iter());
        while pending.len() > POSTED_SCROLL_BACKLOG {
            pending.pop_front();
        }
        let Some(found) = pending.iter().position(|p| {
            (p.x - at.x).abs() <= POSTED_SCROLL_SLOP && (p.y - at.y).abs() <= POSTED_SCROLL_SLOP
        }) else {
            return false;
        };
        pending.drain(..=found);
        true
    }

    /// Stops capture: the callback passes everything but the rest of a release chord.
    pub fn stop_capture(&self) {
        self.want.store(false, Ordering::Release);
    }

    #[must_use]
    pub fn wants_capture(&self) -> bool {
        self.want.load(Ordering::Acquire)
    }

    /// Drops input (still swallowed) until [`Self::unblock`], as a display change needs.
    pub fn block(&self) {
        self.blocked.store(true, Ordering::Release);
    }

    pub fn unblock(&self) {
        self.blocked.store(false, Ordering::Release);
    }

    /// Forgets every held key: their releases are swallowed and not sent.
    pub fn forget_held(&self) {
        self.forget.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether the release chord ended capture.
    #[must_use]
    pub fn is_latched(&self) -> bool {
        self.latched.load(Ordering::Acquire)
    }

    /// Lets capture start again, after a new click on the viewport.
    pub fn unlatch(&self) {
        self.latched.store(false, Ordering::Release);
    }

    /// Whether the callback still swallows the rest of a release chord.
    #[must_use]
    pub fn is_releasing(&self) -> bool {
        self.releasing.load(Ordering::Acquire)
    }

    /// The viewport's place in global coordinates, `None` when unknown.
    pub fn set_viewport(&self, viewport: Option<TapRect>) {
        if let Ok(mut slot) = self.viewport.lock() {
            *slot = viewport;
        }
    }

    /// The inputs for one event. The viewport is read without waiting: while the view writes
    /// it, the callback keeps the one it read last (`cache`).
    pub fn read(&self, cache: &mut Option<TapRect>) -> TapInputs {
        if let Ok(slot) = self.viewport.try_lock() {
            *cache = *slot;
        }
        TapInputs {
            want: self.want.load(Ordering::Acquire),
            generation: self.generation.load(Ordering::Acquire),
            blocked: self.blocked.load(Ordering::Acquire),
            forget: self.forget.load(Ordering::Acquire),
            latched: self.latched.load(Ordering::Acquire),
            viewport: *cache,
        }
    }

    /// Publishes what the callback decided, before its outputs reach the view: a release
    /// latches capture off, so the view can never start it again by mistake.
    pub fn publish(&self, core: &TapCore, outputs: &[TapOutput]) {
        if outputs.contains(&TapOutput::Released) {
            self.latched.store(true, Ordering::Release);
        }
        if let Some(at) = core.posted_scroll_over_viewport {
            let _ = self.posted_scrolls.send(at);
        }
        self.releasing.store(core.is_releasing(), Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CaptureState {
    #[default]
    Off,
    Capturing,
    /// The release chord ended capture; the rest of it is swallowed until both are up.
    Releasing,
}

/// How a key capture saw go down is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// Sent to the view; its release is too.
    Sent,
    /// Swallowed but not sent (input was blocked, or the key was forgotten).
    Dropped,
}

/// Where a gesture is going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Viewport,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Swipe {
    Viewport { progress: f64 },
    Local,
}

/// The capture decisions: plain Rust, fed one [`TapEvent`] at a time.
#[derive(Debug, Default)]
pub struct TapCore {
    generation: u64,
    forget: u64,
    state: CaptureState,
    held: HashMap<u16, Hold>,
    caps_lock: bool,
    scroll: Option<Owner>,
    swipe: Option<Swipe>,
    /// The last event was a scroll another app posted over the viewport, at this point.
    posted_scroll_over_viewport: Option<TapPoint>,
}

/// The modifier a modifier key stands for, and the flag that says which side is down.
const fn modifier_key(keycode: u16) -> Option<(Modifier, u64)> {
    Some(match keycode {
        keycode::SHIFT => (Modifier::Shift, flags::DEVICE_LEFT_SHIFT),
        keycode::RIGHT_SHIFT => (Modifier::Shift, flags::DEVICE_RIGHT_SHIFT),
        keycode::CONTROL => (Modifier::Control, flags::DEVICE_LEFT_CONTROL),
        keycode::RIGHT_CONTROL => (Modifier::Control, flags::DEVICE_RIGHT_CONTROL),
        keycode::OPTION => (Modifier::Option, flags::DEVICE_LEFT_OPTION),
        keycode::RIGHT_OPTION => (Modifier::Option, flags::DEVICE_RIGHT_OPTION),
        keycode::COMMAND => (Modifier::Command, flags::DEVICE_LEFT_COMMAND),
        keycode::RIGHT_COMMAND => (Modifier::Command, flags::DEVICE_RIGHT_COMMAND),
        keycode::FUNCTION => (Modifier::Function, flags::FUNCTION),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Modifier {
    Shift,
    Control,
    Option,
    Command,
    Function,
}

/// Control and Option held, Command and Shift not: the release chord.
const fn is_release_chord(event_flags: u64) -> bool {
    event_flags & flags::CONTROL != 0
        && event_flags & flags::OPTION != 0
        && event_flags & (flags::COMMAND | flags::SHIFT) == 0
}

const fn is_chord_key(keycode: u16) -> bool {
    matches!(
        keycode,
        keycode::CONTROL | keycode::RIGHT_CONTROL | keycode::OPTION | keycode::RIGHT_OPTION
    )
}

impl TapCore {
    /// Decides `event`, pushing what the view must hear to `out`.
    pub fn handle(
        &mut self,
        inputs: &TapInputs,
        event: &TapEvent,
        out: &mut Vec<TapOutput>,
    ) -> Verdict {
        self.posted_scroll_over_viewport = None;
        if event.kind == TapEventKind::TapDisabled {
            // While off, keys went down and up on this Mac unseen.
            self.held.clear();
            self.scroll = None;
            self.swipe = None;
            out.push(TapOutput::Disabled);
            return Verdict::Pass;
        }
        self.sync(inputs);
        // Another app posted it: the view's own input path takes it. A posted scroll over the
        // viewport is marked so that path tells it from hardware scrolls left to this Mac.
        if event.source_pid != 0 {
            if event.kind == TapEventKind::ScrollWheel
                && self.state == CaptureState::Capturing
                && inputs.viewport.is_some_and(|v| v.contains(event.location))
            {
                self.posted_scroll_over_viewport = Some(event.location);
            }
            return Verdict::Pass;
        }
        match self.state {
            CaptureState::Off => Verdict::Pass,
            CaptureState::Releasing => self.releasing(event),
            CaptureState::Capturing => self.capture(inputs, event, out),
        }
    }

    /// Whether capture ended with a release chord whose keys are still down.
    #[must_use]
    pub fn is_releasing(&self) -> bool {
        self.state == CaptureState::Releasing
    }

    /// The modifiers capture holds.
    #[must_use]
    pub fn modifiers(&self) -> TapModifiers {
        let mut mods = TapModifiers {
            caps_lock: self.caps_lock,
            ..TapModifiers::default()
        };
        for (&key, &hold) in &self.held {
            if hold != Hold::Sent {
                continue;
            }
            match modifier_key(key) {
                Some((Modifier::Shift, _)) => mods.shift = true,
                Some((Modifier::Control, _)) => mods.control = true,
                Some((Modifier::Option, _)) => mods.option = true,
                Some((Modifier::Command, _)) => mods.command = true,
                Some((Modifier::Function, _)) => mods.function = true,
                None => {}
            }
        }
        mods
    }

    fn reset(&mut self) {
        self.held.clear();
        self.scroll = None;
        self.swipe = None;
    }

    fn sync(&mut self, inputs: &TapInputs) {
        if inputs.generation != self.generation {
            self.generation = inputs.generation;
            self.reset();
            if inputs.want && !inputs.latched {
                self.state = CaptureState::Capturing;
            }
        }
        if inputs.forget != self.forget {
            self.forget = inputs.forget;
            for hold in self.held.values_mut() {
                *hold = Hold::Dropped;
            }
        }
        if self.state == CaptureState::Capturing && (!inputs.want || inputs.latched) {
            self.state = CaptureState::Off;
            self.reset();
        }
    }

    /// After the release chord: Control, Option and Esc stay here until both modifiers are
    /// up; everything else goes to this Mac.
    fn releasing(&mut self, event: &TapEvent) -> Verdict {
        match event.kind {
            TapEventKind::FlagsChanged => {
                if event.flags & (flags::CONTROL | flags::OPTION) == 0 {
                    self.state = CaptureState::Off;
                }
                if is_chord_key(event.keycode) {
                    Verdict::Swallow
                } else {
                    Verdict::Pass
                }
            }
            TapEventKind::KeyDown | TapEventKind::KeyUp if event.keycode == keycode::ESCAPE => {
                Verdict::Swallow
            }
            _ => Verdict::Pass,
        }
    }

    fn capture(
        &mut self,
        inputs: &TapInputs,
        event: &TapEvent,
        out: &mut Vec<TapOutput>,
    ) -> Verdict {
        match event.kind {
            TapEventKind::KeyDown => self.key_down(inputs, event, out),
            TapEventKind::KeyUp => self.key_up(inputs, event, out),
            TapEventKind::FlagsChanged => self.flags_changed(inputs, event, out),
            TapEventKind::ScrollWheel => self.scroll(inputs, event, out),
            TapEventKind::Gesture | TapEventKind::DockControl => self.swipe(inputs, event, out),
            TapEventKind::Other | TapEventKind::TapDisabled => Verdict::Pass,
        }
    }

    fn key_down(
        &mut self,
        inputs: &TapInputs,
        event: &TapEvent,
        out: &mut Vec<TapOutput>,
    ) -> Verdict {
        let key = event.keycode;
        if let Some(&hold) = self.held.get(&key) {
            if hold == Hold::Sent && !inputs.blocked {
                out.push(TapOutput::Key {
                    phase: TapKeyPhase::Down,
                    keycode: key,
                    mods: self.modifiers(),
                    repeat: true,
                });
            }
            return Verdict::Swallow;
        }
        // The repeat of a key held before capture started goes nowhere: this Mac's focused
        // app is the viewer, which would send it on. Its release still reaches this Mac.
        if event.autorepeat {
            return Verdict::Swallow;
        }
        if inputs.blocked {
            self.held.insert(key, Hold::Dropped);
            return Verdict::Swallow;
        }
        self.held.insert(key, Hold::Sent);
        out.push(TapOutput::Key {
            phase: TapKeyPhase::Down,
            keycode: key,
            mods: self.modifiers(),
            repeat: false,
        });
        Verdict::Swallow
    }

    fn key_up(
        &mut self,
        inputs: &TapInputs,
        event: &TapEvent,
        out: &mut Vec<TapOutput>,
    ) -> Verdict {
        match self.held.remove(&event.keycode) {
            // Pressed before capture started: its release reaches this Mac.
            None => Verdict::Pass,
            Some(Hold::Dropped) => Verdict::Swallow,
            Some(Hold::Sent) => {
                if !inputs.blocked {
                    out.push(TapOutput::Key {
                        phase: TapKeyPhase::Up,
                        keycode: event.keycode,
                        mods: self.modifiers(),
                        repeat: false,
                    });
                }
                Verdict::Swallow
            }
        }
    }

    fn flags_changed(
        &mut self,
        inputs: &TapInputs,
        event: &TapEvent,
        out: &mut Vec<TapOutput>,
    ) -> Verdict {
        let key = event.keycode;
        if is_release_chord(event.flags) && is_chord_key(key) {
            // The chord's second key is never sent.
            self.state = CaptureState::Releasing;
            self.reset();
            out.push(TapOutput::Released);
            return Verdict::Swallow;
        }
        if key == keycode::CAPS_LOCK {
            self.caps_lock = event.flags & flags::ALPHA_SHIFT != 0;
            if !inputs.blocked {
                out.push(TapOutput::Key {
                    phase: TapKeyPhase::Flags,
                    keycode: key,
                    mods: self.modifiers(),
                    repeat: false,
                });
            }
            return Verdict::Swallow;
        }
        let Some((_, side)) = modifier_key(key) else {
            return Verdict::Pass;
        };
        let down = event.flags & side != 0;
        match (down, self.held.get(&key).copied()) {
            (true, Some(_)) => Verdict::Swallow,
            (true, None) => {
                if inputs.blocked {
                    self.held.insert(key, Hold::Dropped);
                } else {
                    self.held.insert(key, Hold::Sent);
                    out.push(TapOutput::Key {
                        phase: TapKeyPhase::Down,
                        keycode: key,
                        mods: self.modifiers(),
                        repeat: false,
                    });
                }
                Verdict::Swallow
            }
            // Held before capture started: its release reaches this Mac.
            (false, None) => Verdict::Pass,
            (false, Some(hold)) => {
                self.held.remove(&key);
                if hold == Hold::Sent && !inputs.blocked {
                    out.push(TapOutput::Key {
                        phase: TapKeyPhase::Up,
                        keycode: key,
                        mods: self.modifiers(),
                        repeat: false,
                    });
                }
                Verdict::Swallow
            }
        }
    }

    /// A gesture belongs to where it began, momentum included; a wheel turn to where it is.
    fn scroll(
        &mut self,
        inputs: &TapInputs,
        event: &TapEvent,
        out: &mut Vec<TapOutput>,
    ) -> Verdict {
        let s = event.scroll;
        let inside = inputs.viewport.is_some_and(|v| v.contains(event.location));
        let here = if inside {
            Owner::Viewport
        } else {
            Owner::Local
        };
        let owner = if s.phase == SCROLL_PHASE_BEGAN || s.phase == SCROLL_PHASE_MAY_BEGIN {
            self.scroll = Some(here);
            here
        } else if s.phase == 0 && s.momentum == 0 {
            here
        } else {
            // A gesture that began before capture started stays this Mac's.
            self.scroll.unwrap_or(Owner::Local)
        };
        if owner == Owner::Local {
            return Verdict::Pass;
        }
        if !inputs.blocked {
            out.push(TapOutput::Scroll {
                location: event.location,
                scroll: s,
                mods: self.modifiers(),
            });
        }
        Verdict::Swallow
    }

    /// A sideways Dock swipe that began over the viewport becomes one Space switch there. A
    /// vertical or unrecognised gesture is left alone.
    fn swipe(&mut self, inputs: &TapInputs, event: &TapEvent, out: &mut Vec<TapOutput>) -> Verdict {
        let g = event.gesture;
        if g.hid_type != gesture::DOCK_SWIPE {
            return Verdict::Pass;
        }
        // The Dock control event decides; its companion follows a swipe already decided.
        if event.kind == TapEventKind::Gesture {
            return match self.swipe {
                Some(Swipe::Viewport { .. }) => Verdict::Swallow,
                Some(Swipe::Local) | None => Verdict::Pass,
            };
        }
        match g.phase {
            gesture::PHASE_BEGAN => {
                let inside = inputs.viewport.is_some_and(|v| v.contains(event.location));
                if inside && g.axis == gesture::AXIS_HORIZONTAL {
                    self.swipe = Some(Swipe::Viewport {
                        progress: g.progress,
                    });
                    Verdict::Swallow
                } else {
                    self.swipe = Some(Swipe::Local);
                    Verdict::Pass
                }
            }
            gesture::PHASE_ENDED | gesture::PHASE_CANCELLED => match self.swipe.take() {
                Some(Swipe::Viewport { progress }) => {
                    let progress = if g.phase == gesture::PHASE_ENDED {
                        g.progress
                    } else {
                        progress
                    };
                    if g.phase == gesture::PHASE_ENDED
                        && !inputs.blocked
                        && progress.abs() >= gesture::COMMIT_PROGRESS
                    {
                        let direction = if progress > 0.0 {
                            SpaceDirection::Right
                        } else {
                            SpaceDirection::Left
                        };
                        out.push(TapOutput::SwitchSpace {
                            direction,
                            mods: self.modifiers(),
                        });
                    }
                    Verdict::Swallow
                }
                Some(Swipe::Local) | None => Verdict::Pass,
            },
            _ => match &mut self.swipe {
                Some(Swipe::Viewport { progress }) => {
                    if g.phase == gesture::PHASE_CHANGED {
                        *progress = g.progress;
                    }
                    Verdict::Swallow
                }
                Some(Swipe::Local) | None => Verdict::Pass,
            },
        }
    }
}

/// Whether this app may tap and see keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TapPermission {
    /// An active tap needs Accessibility.
    pub accessibility: bool,
    /// Without Input Monitoring (`CGPreflightListenEventAccess`) a tap may get no keys.
    pub input_monitoring: bool,
}

impl TapPermission {
    /// Whether anything is missing.
    #[must_use]
    pub const fn missing(&self) -> bool {
        !self.accessibility || !self.input_monitoring
    }

    /// The System Settings page that grants what is missing first.
    #[must_use]
    pub const fn settings_url(&self) -> &'static str {
        if self.accessibility {
            INPUT_MONITORING_SETTINGS_URL
        } else {
            ACCESSIBILITY_SETTINGS_URL
        }
    }
}

pub const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
pub const INPUT_MONITORING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

/// Why [`EventTap::start`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapError {
    /// `CGEventTapCreate` returned nothing.
    Refused,
    /// Not macOS.
    Unsupported,
}

impl std::fmt::Display for TapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Refused => {
                "macOS refused full keyboard capture, so system shortcuts stay on this Mac."
            }
            Self::Unsupported => "Full keyboard capture needs macOS.",
        })
    }
}

impl std::error::Error for TapError {}

/// What the callback hands the view; called on the tap's own thread.
pub type TapSink = Arc<dyn Fn(TapOutput) + Send + Sync>;

/// The running tap and its thread. It starts disabled; dropping it stops both.
pub struct EventTap {
    #[cfg(target_os = "macos")]
    inner: imp::Inner,
}

impl std::fmt::Debug for EventTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventTap").finish_non_exhaustive()
    }
}

impl EventTap {
    /// Creates the tap, disabled, and its thread.
    ///
    /// # Errors
    /// [`TapError::Refused`] when macOS will not create it.
    pub fn start(control: Arc<TapControl>, sink: TapSink) -> Result<Self, TapError> {
        #[cfg(target_os = "macos")]
        {
            imp::Inner::start(control, sink).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (control, sink);
            Err(TapError::Unsupported)
        }
    }

    /// Turns the tap on.
    pub fn enable(&self) {
        #[cfg(target_os = "macos")]
        self.inner.set_enabled(true);
    }

    /// Turns the tap off, unless it still swallows the rest of a release chord: it then
    /// turns itself off once both keys are up.
    pub fn disable(&self) {
        #[cfg(target_os = "macos")]
        if !self.inner.control.is_releasing() {
            self.inner.set_enabled(false);
        }
    }
}

/// Accessibility and Input Monitoring, as this process has them now.
#[must_use]
pub fn permission() -> TapPermission {
    imp::permission()
}

/// Asks macOS for Accessibility, which also adds this app to the list in System Settings.
pub fn prompt_accessibility() {
    imp::prompt_accessibility();
}

/// `local` (a rectangle in `window`'s content, top-left origin, points) in the tap's global
/// coordinates. `None` without an AppKit window. Call on the main thread.
pub fn viewport_on_screen(
    window: &dyn raw_window_handle::HasWindowHandle,
    local: TapRect,
) -> Option<TapRect> {
    imp::viewport_on_screen(window, local)
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{self, NonNull};
    use std::sync::{Arc, Mutex};

    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::{
        TapControl, TapCore, TapError, TapEvent, TapEventKind, TapGesture, TapOutput,
        TapPermission, TapPoint, TapRect, TapScroll, TapSink, Verdict,
    };

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFMachPortRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CGEventRef = *mut c_void;
    type CGEventTapProxy = *mut c_void;
    type CGEventTapCallBack = unsafe extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    const HID_EVENT_TAP: u32 = 0;
    const HEAD_INSERT: u32 = 0;
    const OPTION_DEFAULT: u32 = 0;
    const EVENTS: u64 = (1 << 10) | (1 << 11) | (1 << 12) | (1 << 22) | (1 << 29) | (1 << 30);

    const FIELD_AUTOREPEAT: u32 = 8;
    const FIELD_KEYCODE: u32 = 9;
    const FIELD_SOURCE_PID: u32 = 41;
    const FIELD_SCROLL_CONTINUOUS: u32 = 88;
    const FIELD_SCROLL_FIXED_Y: u32 = 93;
    const FIELD_SCROLL_FIXED_X: u32 = 94;
    const FIELD_SCROLL_POINT_Y: u32 = 96;
    const FIELD_SCROLL_POINT_X: u32 = 97;
    const FIELD_SCROLL_PHASE: u32 = 99;
    const FIELD_SCROLL_MOMENTUM: u32 = 123;
    const FIELD_GESTURE_HID_TYPE: u32 = 110;
    const FIELD_GESTURE_AXIS: u32 = 123;
    const FIELD_GESTURE_PROGRESS: u32 = 124;
    const FIELD_GESTURE_PHASE: u32 = 132;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
        fn CGEventGetFlags(event: CGEventRef) -> u64;
        fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
        fn CGPreflightListenEventAccess() -> bool;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayBounds(display: u32) -> CGRect;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        static kCFRunLoopDefaultMode: CFStringRef;
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;

        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFMachPortCreateRunLoopSource(
            allocator: CFTypeRef,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFMachPortInvalidate(port: CFMachPortRef);
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source: u8) -> i32;
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFTypeRef;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn AXIsProcessTrusted() -> u8;
        fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
    }

    /// A CoreFoundation pointer moved to the tap thread. Mach ports, run loop sources and
    /// run loops may be used from any thread.
    #[derive(Clone, Copy)]
    struct CfPtr(*mut c_void);
    // SAFETY: only CoreFoundation objects documented as thread-safe (CFMachPort,
    // CFRunLoopSource, CFRunLoop for `CFRunLoopStop`) are wrapped.
    unsafe impl Send for CfPtr {}

    /// What the tap thread shares with the handle: its run loop, for stopping it.
    #[derive(Default)]
    struct Thread {
        stop: bool,
        run_loop: Option<CfPtr>,
    }

    /// What the callback owns: the decisions, and where their outputs go.
    struct Callback {
        core: TapCore,
        control: Arc<TapControl>,
        sink: TapSink,
        port: CFMachPortRef,
        viewport: Option<TapRect>,
        outputs: Vec<TapOutput>,
    }

    impl Callback {
        fn handle(&mut self, event: &TapEvent) -> Verdict {
            let inputs = self.control.read(&mut self.viewport);
            let was_releasing = self.core.is_releasing();
            self.outputs.clear();
            let verdict = self.core.handle(&inputs, event, &mut self.outputs);
            self.control.publish(&self.core, &self.outputs);
            for output in self.outputs.drain(..) {
                (self.sink)(output);
            }
            // The chord is over: turn off, unless the view already wants capture again.
            if was_releasing && !self.core.is_releasing() && !self.control.wants_capture() {
                // SAFETY: `port` is this callback's tap, alive while its run loop calls back.
                unsafe { CGEventTapEnable(self.port, false) };
                if self.control.wants_capture() {
                    // SAFETY: as above.
                    unsafe { CGEventTapEnable(self.port, true) };
                }
            }
            verdict
        }
    }

    pub(super) struct Inner {
        port: CFMachPortRef,
        thread: Arc<Mutex<Thread>>,
        pub(super) control: Arc<TapControl>,
    }

    impl Inner {
        pub(super) fn start(control: Arc<TapControl>, sink: TapSink) -> Result<Self, TapError> {
            let callback = Box::into_raw(Box::new(Callback {
                core: TapCore::default(),
                control: Arc::clone(&control),
                sink,
                port: ptr::null_mut(),
                viewport: None,
                outputs: Vec::with_capacity(4),
            }));
            // SAFETY: `tap_callback` matches `CGEventTapCallBack`; `callback` stays valid until
            // the tap thread frees it after invalidating the port.
            let port = unsafe {
                CGEventTapCreate(
                    HID_EVENT_TAP,
                    HEAD_INSERT,
                    OPTION_DEFAULT,
                    EVENTS,
                    tap_callback,
                    callback.cast(),
                )
            };
            if port.is_null() {
                // SAFETY: no tap holds `callback`; it came from `Box::into_raw` above.
                drop(unsafe { Box::from_raw(callback) });
                return Err(TapError::Refused);
            }
            // SAFETY: `port` is a live tap. It starts enabled; nothing runs it yet, so turn it
            // off before an event can wait on it.
            unsafe { CGEventTapEnable(port, false) };
            // SAFETY: `callback` is not shared with any thread yet.
            unsafe { (*callback).port = port };
            // SAFETY: `port` is a live CFMachPort; the source keeps its own reference.
            let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), port, 0) };
            if source.is_null() {
                // SAFETY: the port was never scheduled; invalidating it ends its callbacks,
                // so `callback` can be freed.
                unsafe {
                    CFMachPortInvalidate(port);
                    CFRelease(port.cast_const());
                    drop(Box::from_raw(callback));
                }
                return Err(TapError::Refused);
            }
            // SAFETY: the thread's own reference to the port, released when it ends.
            unsafe { CFRetain(port.cast_const()) };
            let thread = Arc::new(Mutex::new(Thread::default()));
            let shared = Arc::clone(&thread);
            let (port_ptr, source_ptr, callback_ptr) =
                (CfPtr(port), CfPtr(source), CfPtr(callback.cast()));
            let spawned = std::thread::Builder::new()
                .name("conn-event-tap".to_owned())
                .spawn(move || run(&shared, port_ptr, source_ptr, callback_ptr));
            if spawned.is_err() {
                // SAFETY: the port was never scheduled; drop both references and the callback.
                unsafe {
                    CFMachPortInvalidate(port);
                    CFRelease(source.cast_const());
                    CFRelease(port.cast_const());
                    CFRelease(port.cast_const());
                    drop(Box::from_raw(callback));
                }
                return Err(TapError::Refused);
            }
            Ok(Self {
                port,
                thread,
                control,
            })
        }

        pub(super) fn set_enabled(&self, enabled: bool) {
            // SAFETY: `self.port` is the live tap this handle holds a reference to.
            unsafe { CGEventTapEnable(self.port, enabled) };
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            self.control.stop_capture();
            self.set_enabled(false);
            if let Ok(mut thread) = self.thread.lock() {
                thread.stop = true;
                if let Some(run_loop) = thread.run_loop {
                    // SAFETY: the thread clears `run_loop` under this lock before it ends, so
                    // the run loop is alive; `CFRunLoopStop` may be called from any thread.
                    unsafe { CFRunLoopStop(run_loop.0) };
                }
            }
            // SAFETY: this handle's reference from `CGEventTapCreate`.
            unsafe { CFRelease(self.port.cast_const()) };
        }
    }

    /// The tap thread: runs the port's source until the handle stops it, then cleans up.
    fn run(thread: &Mutex<Thread>, port: CfPtr, source: CfPtr, callback: CfPtr) {
        // SAFETY: called on this thread, which owns its run loop.
        let run_loop = unsafe { CFRunLoopGetCurrent() };
        // SAFETY: the run loop mode constants are immutable CFStrings.
        let (common, default) = unsafe { (kCFRunLoopCommonModes, kCFRunLoopDefaultMode) };
        let stopped = match thread.lock() {
            Ok(mut t) => {
                t.run_loop = Some(CfPtr(run_loop));
                t.stop
            }
            Err(_) => true,
        };
        if !stopped {
            // SAFETY: `source` is the port's live run loop source; this thread's run loop
            // calls back only while it runs here.
            unsafe { CFRunLoopAddSource(run_loop, source.0, common) };
            while thread.lock().is_ok_and(|t| !t.stop) {
                // SAFETY: runs this thread's own run loop; a stop wakes it, the timeout
                // re-checks the flag if a stop came before the loop started.
                unsafe { CFRunLoopRunInMode(default, 1.0, 0) };
            }
            // SAFETY: as above, on this thread's run loop.
            unsafe { CFRunLoopRemoveSource(run_loop, source.0, common) };
        }
        if let Ok(mut t) = thread.lock() {
            t.run_loop = None;
        }
        // SAFETY: the run loop no longer runs the source and the port is invalidated before
        // the callback state is freed, so no callback can still use it. The references are
        // the source's and this thread's port retain.
        unsafe {
            CGEventTapEnable(port.0, false);
            CFMachPortInvalidate(port.0);
            CFRelease(source.0.cast_const());
            CFRelease(port.0.cast_const());
            drop(Box::from_raw(callback.0.cast::<Callback>()));
        }
    }

    unsafe extern "C" fn tap_callback(
        _proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef {
        let Some(mut callback) = NonNull::new(user_info.cast::<Callback>()) else {
            return event;
        };
        let kind = TapEventKind::from_cg(event_type);
        // SAFETY: `event` is the event macOS hands this callback, valid for the call.
        let tap_event = unsafe { read_event(kind, event) };
        // SAFETY: `user_info` is the `Callback` this tap was created with. Only this thread's
        // run loop calls back, one event at a time, and it is freed only after the port is
        // invalidated.
        let callback = unsafe { callback.as_mut() };
        match callback.handle(&tap_event) {
            Verdict::Pass => event,
            Verdict::Swallow => ptr::null_mut(),
        }
    }

    /// Reads the fields the decisions need.
    ///
    /// # Safety
    /// `event` must be null or a valid `CGEvent`.
    unsafe fn read_event(kind: TapEventKind, event: CGEventRef) -> TapEvent {
        let mut out = TapEvent {
            kind,
            ..TapEvent::default()
        };
        if event.is_null() || kind == TapEventKind::TapDisabled || kind == TapEventKind::Other {
            return out;
        }
        // SAFETY: the caller passes a valid event; these getters only read it.
        unsafe {
            let int = |field| CGEventGetIntegerValueField(event, field);
            let double = |field| CGEventGetDoubleValueField(event, field);
            out.source_pid = int(FIELD_SOURCE_PID);
            out.flags = CGEventGetFlags(event);
            let location = CGEventGetLocation(event);
            out.location = TapPoint {
                x: location.x,
                y: location.y,
            };
            match kind {
                TapEventKind::KeyDown | TapEventKind::KeyUp | TapEventKind::FlagsChanged => {
                    out.keycode = u16::try_from(int(FIELD_KEYCODE)).unwrap_or(u16::MAX);
                    out.autorepeat = int(FIELD_AUTOREPEAT) != 0;
                }
                TapEventKind::ScrollWheel => {
                    out.scroll = TapScroll {
                        point_dx: int(FIELD_SCROLL_POINT_X),
                        point_dy: int(FIELD_SCROLL_POINT_Y),
                        fixed_dx: double(FIELD_SCROLL_FIXED_X),
                        fixed_dy: double(FIELD_SCROLL_FIXED_Y),
                        continuous: int(FIELD_SCROLL_CONTINUOUS) != 0,
                        phase: u8::try_from(int(FIELD_SCROLL_PHASE)).unwrap_or(u8::MAX),
                        momentum: u8::try_from(int(FIELD_SCROLL_MOMENTUM)).unwrap_or(u8::MAX),
                    };
                }
                TapEventKind::Gesture | TapEventKind::DockControl => {
                    out.gesture = TapGesture {
                        hid_type: int(FIELD_GESTURE_HID_TYPE),
                        axis: int(FIELD_GESTURE_AXIS),
                        progress: double(FIELD_GESTURE_PROGRESS),
                        phase: int(FIELD_GESTURE_PHASE),
                    };
                }
                TapEventKind::Other | TapEventKind::TapDisabled => {}
            }
        }
        out
    }

    pub(super) fn permission() -> TapPermission {
        // SAFETY: both only read this process's TCC state.
        unsafe {
            TapPermission {
                accessibility: AXIsProcessTrusted() != 0,
                input_monitoring: CGPreflightListenEventAccess(),
            }
        }
    }

    pub(super) fn prompt_accessibility() {
        // SAFETY: a one-entry dictionary of CoreFoundation constants with the standard type
        // callbacks, released after the call.
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast(),
            );
            if options.is_null() {
                return;
            }
            AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
        }
    }

    pub(super) fn viewport_on_screen(
        window: &dyn HasWindowHandle,
        local: TapRect,
    ) -> Option<TapRect> {
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return None;
        };
        // SAFETY: an AppKit window handle's `ns_view` is the window's live `NSView`, used here
        // on the main thread while the window exists.
        let view: &AnyObject = unsafe { appkit.ns_view.cast::<AnyObject>().as_ref() };
        // SAFETY: `-[NSView window]`, `-bounds` and `-isFlipped` take no arguments and
        // return an `NSWindow` (or nil), an `NSRect` and a `BOOL`.
        let (ns_window, bounds, flipped): (*mut AnyObject, NSRect, bool) = unsafe {
            (
                msg_send![view, window],
                msg_send![view, bounds],
                msg_send![view, isFlipped],
            )
        };
        // SAFETY: a non-null result of `-window` is the view's live window.
        let ns_window = unsafe { ns_window.as_ref() }?;
        let y = if flipped {
            local.y
        } else {
            bounds.size.height - local.y - local.height
        };
        let in_view = NSRect::new(
            NSPoint::new(local.x, y),
            NSSize::new(local.width, local.height),
        );
        let nil: *const AnyObject = ptr::null();
        // SAFETY: `-convertRect:toView:` with nil converts to window coordinates, and
        // `-convertRectToScreen:` to screen coordinates; both take and return an `NSRect`.
        let on_screen: NSRect = unsafe {
            let in_window: NSRect = msg_send![view, convertRect: in_view, toView: nil];
            msg_send![ns_window, convertRectToScreen: in_window]
        };
        // AppKit's screen origin is the main display's bottom left; the tap's its top left.
        // SAFETY: reads the main display's bounds.
        let main = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        Some(TapRect {
            x: on_screen.origin.x,
            y: main.size.height - on_screen.origin.y - on_screen.size.height,
            width: on_screen.size.width,
            height: on_screen.size.height,
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::{TapPermission, TapRect};

    pub(super) fn permission() -> TapPermission {
        TapPermission::default()
    }

    pub(super) fn prompt_accessibility() {}

    pub(super) fn viewport_on_screen(
        _window: &dyn raw_window_handle::HasWindowHandle,
        _local: TapRect,
    ) -> Option<TapRect> {
        None
    }
}

#[cfg(test)]
mod tests;
