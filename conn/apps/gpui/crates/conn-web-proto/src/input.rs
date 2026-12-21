//! Sequenced controller input.

use crate::ids::{ControllerEpoch, InputSeq, PageId};
use serde::{Deserialize, Serialize};

/// One input event from the controller. The host applies events in `seq` order and drops one
/// whose epoch is stale or whose `seq` is not above the last it applied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputEnvelope {
    /// The page the event targets.
    pub page: PageId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// The event's position in the controller's sequence.
    pub seq: InputSeq,
    /// The event itself.
    pub event: InputEvent,
    /// Set when a new controller replays input an outgoing controller sent during a handover:
    /// the host applies each replay id at most once per page until
    /// [`ClientToHost::FinalizeHandoverReplay`](crate::ClientToHost::FinalizeHandoverReplay).
    #[serde(default)]
    pub replay_id: Option<ReplayId>,
}

/// Identifies one replayed input across controller epochs: the handover it belongs to and the
/// input's position within it. The host records every applied id until the handover is
/// finalized or the page closes, so a replay retried after a crash applies at most once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplayId {
    /// The handover this replay belongs to.
    pub handover_nonce: u64,
    /// The input's position within the handover.
    pub seq: u64,
}

/// An input event in view coordinates (logical points, origin top-left).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    /// The pointer moved, entered or left.
    Pointer {
        /// What happened to the pointer.
        phase: PointerPhase,
        /// Horizontal position.
        x: f32,
        /// Vertical position.
        y: f32,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A mouse button went down or up.
    Button {
        /// Which button.
        button: MouseButton,
        /// True for down, false for up.
        down: bool,
        /// Click count (1 for a single click).
        clicks: u8,
        /// Horizontal position.
        x: f32,
        /// Vertical position.
        y: f32,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A scroll by a pixel delta.
    Wheel {
        /// Horizontal position.
        x: f32,
        /// Vertical position.
        y: f32,
        /// Horizontal delta.
        delta_x: f32,
        /// Vertical delta.
        delta_y: f32,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A key event.
    Key {
        /// Down, up or character.
        phase: KeyPhase,
        /// Platform key code.
        key_code: u32,
        /// Text the key produced, if any.
        text: Option<String>,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// Committed IME text.
    ImeCommit {
        /// The committed text.
        text: String,
    },
    /// The view gained or lost keyboard focus.
    Focus {
        /// True when focused.
        focused: bool,
    },
}

/// What happened to the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerPhase {
    /// It moved within the view.
    Move,
    /// It entered the view.
    Enter,
    /// It left the view.
    Leave,
}

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    /// Primary button.
    Left,
    /// Middle button.
    Middle,
    /// Secondary button.
    Right,
}

/// Key event phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyPhase {
    /// Key pressed.
    Down,
    /// Key released.
    Up,
    /// Character produced.
    Char,
}

/// Held modifier keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control.
    pub control: bool,
    /// Option / Alt.
    pub alt: bool,
    /// Command.
    pub command: bool,
}
