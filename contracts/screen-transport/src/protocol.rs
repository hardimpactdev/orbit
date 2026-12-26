//! The JSON control messages, the stateless modifier bits and the macOS input enums.

use serde::{Deserialize, Serialize};

/// Modifier bits of the stateless `mods` field. Every input event carries the full set held
/// at that moment; the helper sets the event's flags from it and keeps no modifier state of
/// its own beyond what it must release.
pub mod mods {
    /// Shift.
    pub const SHIFT: u32 = 1 << 0;
    /// Control.
    pub const CONTROL: u32 = 1 << 1;
    /// Option (Alt).
    pub const OPTION: u32 = 1 << 2;
    /// Command (Meta).
    pub const COMMAND: u32 = 1 << 3;
    /// Caps Lock: on `raw_key` `flags`, the new lock state.
    pub const CAPS_LOCK: u32 = 1 << 4;
    /// The Fn (Globe) key.
    pub const FUNCTION: u32 = 1 << 5;
    /// Every defined bit; the helper ignores the rest.
    pub const ALL: u32 = SHIFT | CONTROL | OPTION | COMMAND | CAPS_LOCK | FUNCTION;
}

/// The macOS privacy grants the helper holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenTccStatus {
    /// Screen Recording (`CGPreflightScreenCaptureAccess`).
    pub screen_capture: bool,
    /// Accessibility (`AXIsProcessTrusted`).
    pub accessibility: bool,
    /// Posting events (`CGPreflightPostEventAccess`).
    pub post_events: bool,
}

/// The captured display.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScreenDisplayInfo {
    /// The `CGDirectDisplayID`.
    pub display_id: u32,
    /// Width in points (`CGDisplayBounds`).
    pub logical_width: u32,
    /// Height in points.
    pub logical_height: u32,
    /// Width in pixels.
    pub pixel_width: u32,
    /// Height in pixels.
    pub pixel_height: u32,
    /// Pixels per point.
    pub scale: f32,
}

/// How the helper sizes the display it captures.
///
/// Both modes stream at 2× Retina when the client asks for it. A helper from before this field
/// ignores it and serves the fixed main display, and its `config` carries no `mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenDisplayMode {
    /// The Mac's own main display at its own size; the client fits it into its view.
    #[default]
    Fixed,
    /// A virtual display sized to the client's view (`logical_width` by `logical_height`
    /// points at 2×), so the Mac lays its desktop out for exactly that view.
    Dynamic,
}

/// Video codec negotiated for the screen stream.
///
/// Absent `codecs` in `configure` or absent `codec` in `config` means [`ScreenCodec::H264`],
/// so older and newer peers stay compatible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenCodec {
    /// H.264 with `avcC` records.
    #[default]
    H264,
    /// HEVC with `hvcC` records.
    Hevc,
}

/// Helper (and server) to client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScreenServerMessage {
    /// First message of a session, and again whenever its state changes.
    Hello {
        /// [`crate::SCREEN_PROTOCOL_VERSION`].
        protocol_version: u32,
        /// The privacy grants the helper holds.
        tcc: ScreenTccStatus,
        /// The lock screen is up and stayed up after the helper woke the display. A helper that
        /// wakes the display sends `hello` again when this changes; an older one reports it
        /// once, as it was when the session started.
        screen_locked: bool,
        /// Secure Event Input is on, so typed keys may not arrive.
        secure_input: bool,
        /// Legacy: Remote Control serves one viewer, which always controls, so the service
        /// sends `true`. Kept on the wire because installed viewers require the field; current
        /// viewers ignore it.
        control_granted: bool,
        /// The captured display, once there is one.
        display: Option<ScreenDisplayInfo>,
        /// Whether the helper replays `raw_key`, complete scroll events and the back and
        /// forward buttons. Absent from helpers that predate it, which do not.
        #[serde(default)]
        raw_input: bool,
        /// Whether the helper honours `pause` and `resume`. Absent from helpers that predate
        /// them, which do not: a viewer must not send either to such a helper.
        #[serde(default)]
        pause: bool,
    },
    /// The stream's geometry and codec for `epoch`; a decoder configuration record (`avcC` or
    /// `hvcC`) and a keyframe follow.
    Config {
        /// The epoch input must name.
        epoch: u64,
        /// The captured display.
        display_id: u32,
        /// Stream width in points.
        logical_width: u32,
        /// Stream height in points.
        logical_height: u32,
        /// Encoded width in pixels.
        encoded_width: u32,
        /// Encoded height in pixels.
        encoded_height: u32,
        /// Pixels per point.
        scale: f32,
        /// The mode this epoch runs in. Absent from helpers that predate it, which only serve
        /// [`ScreenDisplayMode::Fixed`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<ScreenDisplayMode>,
        /// The video codec this epoch uses. Absent from helpers that predate it, which only
        /// serve [`ScreenCodec::H264`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codec: Option<ScreenCodec>,
    },
    /// The Mac's clipboard text, in answer to `get_clipboard`.
    Clipboard {
        /// The clipboard's UTF-8 text, at most [`crate::MAX_SCREEN_CLIPBOARD_BYTES`].
        text: String,
    },
    /// `set_clipboard` was written.
    ClipboardAck,
    /// A refused or failed request.
    Error {
        /// A stable snake_case code, such as `invalid_message`.
        code: String,
        /// A human-readable explanation.
        message: String,
    },
    /// The answer to `ping`, echoing its `ts`.
    Pong {
        /// The `ts` of the `ping`, unchanged.
        ts: Option<u64>,
    },
}

/// What a pointer event does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerKind {
    /// Hover, or a drag while a button is held.
    Move,
    /// A button goes down.
    Down,
    /// A button goes up.
    Up,
    /// A scroll event.
    Scroll,
}

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    /// The primary button.
    Left,
    /// The secondary button.
    Right,
    /// The middle button (macOS button number 2).
    Middle,
    /// Button 4 (macOS button number 3): back in browsers.
    Back,
    /// Button 5 (macOS button number 4): forward in browsers.
    Forward,
}

/// Whether a named key goes down or up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyPhase {
    /// Pressed.
    Down,
    /// Released.
    Up,
}

/// What a `raw_key` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawKeyPhase {
    /// Pressed.
    Down,
    /// Released.
    Up,
    /// A modifier key changed (macOS `flagsChanged`): the helper presses it unless it holds
    /// it already, then it releases it. For Caps Lock, the `CAPS_LOCK` bit of `mods` is the
    /// new lock state.
    Flags,
}

/// A scroll or momentum phase value the protocol does not define.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownScrollPhase(pub u8);

impl std::fmt::Display for UnknownScrollPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown scroll phase {}", self.0)
    }
}

impl std::error::Error for UnknownScrollPhase {}

/// A scroll gesture's phase, as macOS's integer (`CGScrollPhase`,
/// `kCGScrollWheelEventScrollPhase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
#[repr(u8)]
pub enum ScrollPhase {
    /// Not part of a gesture.
    None = 0,
    /// A gesture starts.
    Began = 1,
    /// A gesture moves.
    Changed = 2,
    /// A gesture ends.
    Ended = 4,
    /// A gesture was cancelled.
    Cancelled = 8,
    /// Fingers rest on the trackpad; a scroll may follow.
    MayBegin = 128,
}

impl From<ScrollPhase> for u8 {
    fn from(phase: ScrollPhase) -> Self {
        phase as Self
    }
}

impl TryFrom<u8> for ScrollPhase {
    type Error = UnknownScrollPhase;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Began),
            2 => Ok(Self::Changed),
            4 => Ok(Self::Ended),
            8 => Ok(Self::Cancelled),
            128 => Ok(Self::MayBegin),
            other => Err(UnknownScrollPhase(other)),
        }
    }
}

/// The momentum after a gesture, as macOS's integer (`CGMomentumScrollPhase`,
/// `kCGScrollWheelEventMomentumPhase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
#[repr(u8)]
pub enum MomentumPhase {
    /// No momentum.
    None = 0,
    /// Momentum starts.
    Begin = 1,
    /// Momentum continues.
    Continue = 2,
    /// Momentum ends.
    End = 3,
}

impl From<MomentumPhase> for u8 {
    fn from(phase: MomentumPhase) -> Self {
        phase as Self
    }
}

impl TryFrom<u8> for MomentumPhase {
    type Error = UnknownScrollPhase;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Begin),
            2 => Ok(Self::Continue),
            3 => Ok(Self::End),
            other => Err(UnknownScrollPhase(other)),
        }
    }
}

/// Client to server (and server to helper).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScreenClientMessage {
    /// Asks for a stream size and rate; the helper clamps it and answers with a new epoch.
    ///
    /// `mode` picks the display (absent keeps the current one). With
    /// [`ScreenDisplayMode::Dynamic`], `logical_width` by `logical_height` is the view's size
    /// in points; the helper clamps it, sizes its virtual display to it at 2× and captures
    /// that. `max_width` and `max_height` still bound the encoded pixels in both modes.
    Configure {
        /// The widest encoded stream the viewer wants, in pixels.
        max_width: Option<u32>,
        /// The tallest encoded stream the viewer wants, in pixels.
        max_height: Option<u32>,
        /// The frame rate the viewer wants.
        fps: Option<u32>,
        /// The display to capture; absent keeps the current one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<ScreenDisplayMode>,
        /// The view's width in points, for [`ScreenDisplayMode::Dynamic`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_width: Option<u32>,
        /// The view's height in points, for [`ScreenDisplayMode::Dynamic`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_height: Option<u32>,
        /// Codecs the client can decode. Absent keeps the helper's current preference
        /// (defaulting to [`ScreenCodec::H264`] for older clients).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codecs: Option<Vec<ScreenCodec>>,
    },
    /// Asks for an IDR now, such as after a decoder error or dropped frames.
    RequestKeyframe,
    /// `x` and `y` are normalized to `0.0..=1.0` of the display. `button` and `click_count`
    /// apply to `down` and `up`; `dx`, `dy` and `precise` (pixels, not lines) to `scroll`.
    ///
    /// A scroll with any of `fixed_dx`, `fixed_dy`, `is_continuous`, `scroll_phase` or
    /// `momentum_phase` is a complete macOS scroll event (needs `hello.raw_input`): `dx` and
    /// `dy` are then its whole-number point deltas, `fixed_dx` and `fixed_dy` its fractional
    /// fixed-point deltas, and `precise` is ignored. A slow movement may have zero point
    /// deltas and a fractional fixed delta, and an event with no movement but a phase starts
    /// or ends a gesture.
    Pointer {
        /// The epoch `x` and `y` were computed in.
        epoch: u64,
        /// What the event does.
        kind: PointerKind,
        /// Horizontal position, `0.0..=1.0` of the display.
        x: f32,
        /// Vertical position, `0.0..=1.0` of the display.
        y: f32,
        /// The button, for `down` and `up`.
        button: Option<MouseButton>,
        /// 1 for a single click, 2 for a double click, and so on.
        click_count: Option<u8>,
        /// Horizontal scroll delta.
        dx: Option<f32>,
        /// Vertical scroll delta.
        dy: Option<f32>,
        /// Scroll deltas are pixels, not lines.
        precise: Option<bool>,
        /// The [`mods`] held.
        mods: u32,
        /// Fractional horizontal fixed-point delta of a complete scroll.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fixed_dx: Option<f64>,
        /// Fractional vertical fixed-point delta of a complete scroll.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fixed_dy: Option<f64>,
        /// A trackpad or Magic Mouse (`kCGScrollWheelEventIsContinuous`), not a wheel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_continuous: Option<bool>,
        /// The gesture phase of a complete scroll.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll_phase: Option<ScrollPhase>,
        /// The momentum phase of a complete scroll.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        momentum_phase: Option<MomentumPhase>,
    },
    /// A named key (`a`, `enter`, `f5`, `left`, `shift`, ...) going down or up.
    Key {
        /// The epoch the key belongs to.
        epoch: u64,
        /// Down or up.
        phase: KeyPhase,
        /// The key's name.
        key: String,
        /// The [`mods`] held.
        mods: u32,
    },
    /// A physical key as a macOS virtual keycode (`kVK_*`), replayed like local hardware
    /// input (needs `hello.raw_input`). A modifier key posts a real `flagsChanged`. `mods` is
    /// the full set held at this key, as on every input event: the helper adds a modifier it
    /// names without a press it saw (held before focus or across `release_all`) and releases
    /// one it no longer names. It also gives the Caps Lock state and confirms a `flags` change.
    RawKey {
        /// The epoch the key belongs to.
        epoch: u64,
        /// Down, up or a modifier change.
        phase: RawKeyPhase,
        /// The macOS virtual keycode.
        keycode: u16,
        /// The [`mods`] held after this key.
        mods: u32,
    },
    /// Text typed as Unicode, independent of the Mac's keyboard layout.
    Text {
        /// The epoch the text belongs to.
        epoch: u64,
        /// The text, never logged.
        text: String,
    },
    /// Releases every key and button this session holds. The service also sends it first for each
    /// viewer: the helper starts a session with the first message, not with the connection.
    ReleaseAll,
    /// Writes the Mac's clipboard; answered with `clipboard_ack`.
    SetClipboard {
        /// The text, at most [`crate::MAX_SCREEN_CLIPBOARD_BYTES`].
        text: String,
    },
    /// Asks for the Mac's clipboard; answered with `clipboard`.
    GetClipboard,
    /// Legacy: took a multi-viewer control lease. Remote Control's one viewer always controls,
    /// so the service accepts it and does nothing. Kept so installed viewers that still send it
    /// are not answered with `invalid_message`.
    ClaimControl,
    /// Asks for a `pong`.
    Ping {
        /// Echoed in the `pong`; Conn sends Unix milliseconds.
        ts: Option<u64>,
    },
    /// Stops capture and encoding but keeps the socket and the display (a virtual one too)
    /// in place, so `resume` restarts video without rebuilding either (needs `hello.pause`).
    /// While paused the helper sends no video, ignores input and keyframe requests, and
    /// queues a `configure` for `resume`.
    Pause,
    /// Ends a `pause`: the helper applies any queued `configure` and answers with a fresh
    /// `config`, decoder record and keyframe (needs `hello.pause`). A helper that is not
    /// paused ignores it.
    Resume,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SCREEN_PROTOCOL_VERSION, ScreenTag, decode_uds_frame, encode_uds_json};

    fn round_trip_client(message: &ScreenClientMessage) {
        let frame = encode_uds_json(message).unwrap();
        let decoded = decode_uds_frame(&frame).unwrap().unwrap();
        assert_eq!(decoded.tag, ScreenTag::Json, "a JSON frame keeps its tag");
        assert_eq!(decoded.consumed, frame.len(), "one frame uses the buffer");
        let back: ScreenClientMessage = serde_json::from_slice(decoded.payload).unwrap();
        assert_eq!(&back, message, "the message survives the frame");
    }

    #[test]
    fn client_messages_round_trip_with_snake_case_tags() {
        let pointer = ScreenClientMessage::Pointer {
            epoch: 3,
            kind: PointerKind::Down,
            x: 0.25,
            y: 0.75,
            button: Some(MouseButton::Left),
            click_count: Some(2),
            dx: None,
            dy: None,
            precise: None,
            mods: mods::COMMAND | mods::SHIFT,
            fixed_dx: None,
            fixed_dy: None,
            is_continuous: None,
            scroll_phase: None,
            momentum_phase: None,
        };
        let json = serde_json::to_value(&pointer).unwrap();
        assert_eq!(json["type"], "pointer", "the tag is snake_case");
        assert_eq!(json["kind"], "down", "enums are snake_case");
        assert_eq!(json["button"], "left", "buttons are snake_case");
        assert!(
            json.get("scroll_phase").is_none() && json.get("fixed_dx").is_none(),
            "unset scroll fields stay off the wire: {json}"
        );
        let scroll = ScreenClientMessage::Pointer {
            epoch: 3,
            kind: PointerKind::Scroll,
            x: 0.5,
            y: 0.5,
            button: None,
            click_count: None,
            dx: Some(0.0),
            dy: Some(-3.0),
            precise: None,
            mods: 0,
            fixed_dx: Some(0.0),
            fixed_dy: Some(-3.140_625),
            is_continuous: Some(true),
            scroll_phase: Some(ScrollPhase::Changed),
            momentum_phase: Some(MomentumPhase::None),
        };
        let json = serde_json::to_value(&scroll).unwrap();
        assert_eq!(json["scroll_phase"], 2, "phases are macOS's integers");
        assert_eq!(json["momentum_phase"], 0, "momentum is macOS's integer");
        assert_eq!(
            json["fixed_dy"], -3.140_625,
            "fixed deltas keep their fraction"
        );
        assert_eq!(json["is_continuous"], true, "the device kind");
        let back_button = ScreenClientMessage::Pointer {
            epoch: 3,
            kind: PointerKind::Down,
            x: 0.5,
            y: 0.5,
            button: Some(MouseButton::Back),
            click_count: Some(1),
            dx: None,
            dy: None,
            precise: None,
            mods: 0,
            fixed_dx: None,
            fixed_dy: None,
            is_continuous: None,
            scroll_phase: None,
            momentum_phase: None,
        };
        assert_eq!(
            serde_json::to_value(&back_button).unwrap()["button"],
            "back",
            "button 4 is back"
        );
        let raw_key = ScreenClientMessage::RawKey {
            epoch: 3,
            phase: RawKeyPhase::Flags,
            keycode: 0x37,
            mods: mods::COMMAND,
        };
        let json = serde_json::to_value(&raw_key).unwrap();
        assert_eq!(json["type"], "raw_key", "the raw key tag is snake_case");
        assert_eq!(json["phase"], "flags", "a modifier change");
        assert_eq!(json["keycode"], 0x37, "the virtual keycode");
        for message in [
            pointer,
            scroll,
            back_button,
            raw_key,
            ScreenClientMessage::Pointer {
                epoch: 4,
                kind: PointerKind::Scroll,
                x: 0.1,
                y: 0.9,
                button: None,
                click_count: None,
                dx: Some(0.0),
                dy: Some(0.0),
                precise: None,
                mods: 0,
                fixed_dx: None,
                fixed_dy: None,
                is_continuous: Some(true),
                scroll_phase: Some(ScrollPhase::Ended),
                momentum_phase: None,
            },
            ScreenClientMessage::Pointer {
                epoch: 4,
                kind: PointerKind::Up,
                x: 0.1,
                y: 0.9,
                button: Some(MouseButton::Forward),
                click_count: Some(1),
                dx: None,
                dy: None,
                precise: None,
                mods: 0,
                fixed_dx: None,
                fixed_dy: None,
                is_continuous: None,
                scroll_phase: None,
                momentum_phase: None,
            },
            ScreenClientMessage::RawKey {
                epoch: 4,
                phase: RawKeyPhase::Down,
                keycode: 0x7B,
                mods: mods::CONTROL,
            },
            ScreenClientMessage::RawKey {
                epoch: 4,
                phase: RawKeyPhase::Up,
                keycode: 0x31,
                mods: 0,
            },
            ScreenClientMessage::Configure {
                max_width: Some(2880),
                max_height: Some(1800),
                fps: Some(60),
                mode: None,
                logical_width: None,
                logical_height: None,
                codecs: None,
            },
            ScreenClientMessage::Configure {
                max_width: Some(1840),
                max_height: Some(2200),
                fps: None,
                mode: Some(ScreenDisplayMode::Dynamic),
                logical_width: Some(920),
                logical_height: Some(1100),
                codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
            },
            ScreenClientMessage::RequestKeyframe,
            ScreenClientMessage::Key {
                epoch: 1,
                phase: KeyPhase::Up,
                key: "enter".into(),
                mods: 0,
            },
            ScreenClientMessage::Text {
                epoch: 1,
                text: "héllo 👋".into(),
            },
            ScreenClientMessage::ReleaseAll,
            ScreenClientMessage::SetClipboard { text: "x".into() },
            ScreenClientMessage::GetClipboard,
            ScreenClientMessage::ClaimControl,
            ScreenClientMessage::Ping { ts: Some(9) },
            ScreenClientMessage::Pause,
            ScreenClientMessage::Resume,
        ] {
            round_trip_client(&message);
        }
        for (text, message) in [
            (r#"{"type":"pause"}"#, ScreenClientMessage::Pause),
            (r#"{"type":"resume"}"#, ScreenClientMessage::Resume),
        ] {
            assert_eq!(serde_json::to_string(&message).unwrap(), text);
            assert_eq!(
                serde_json::from_str::<ScreenClientMessage>(text).unwrap(),
                message
            );
        }
        let unit: ScreenClientMessage =
            serde_json::from_str(r#"{"type":"request_keyframe"}"#).unwrap();
        assert_eq!(
            unit,
            ScreenClientMessage::RequestKeyframe,
            "unit variants need only a type"
        );
        for (value, phase) in [
            (0, ScrollPhase::None),
            (1, ScrollPhase::Began),
            (2, ScrollPhase::Changed),
            (4, ScrollPhase::Ended),
            (8, ScrollPhase::Cancelled),
            (128, ScrollPhase::MayBegin),
        ] {
            assert_eq!(
                serde_json::from_value::<ScrollPhase>(value.into()).unwrap(),
                phase
            );
        }
        for (value, phase) in [
            (0, MomentumPhase::None),
            (1, MomentumPhase::Begin),
            (2, MomentumPhase::Continue),
            (3, MomentumPhase::End),
        ] {
            assert_eq!(
                serde_json::from_value::<MomentumPhase>(value.into()).unwrap(),
                phase
            );
        }
    }

    #[test]
    fn old_scroll_messages_decode_and_unknown_phases_are_refused() {
        // A viewer from before the complete scroll fields: the same message as always.
        let old = r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":1.5,"dy":-2.0,"precise":true,"mods":0}"#;
        let message: ScreenClientMessage = serde_json::from_str(old).unwrap();
        assert!(
            matches!(
                message,
                ScreenClientMessage::Pointer {
                    fixed_dx: None,
                    fixed_dy: None,
                    is_continuous: None,
                    scroll_phase: None,
                    momentum_phase: None,
                    precise: Some(true),
                    ..
                }
            ),
            "an old scroll has none of the new fields: {message:?}"
        );
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            old,
            "and re-encodes to the same bytes, so an old helper reads what it always did"
        );
        for refused in [
            r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":0,"dy":0,"precise":null,"mods":0,"scroll_phase":3}"#,
            r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":0,"dy":0,"precise":null,"mods":0,"momentum_phase":4}"#,
            r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":0,"dy":0,"precise":null,"mods":0,"scroll_phase":256}"#,
            r#"{"type":"raw_key","epoch":1,"phase":"repeat","keycode":0,"mods":0}"#,
            r#"{"type":"raw_key","epoch":1,"phase":"down","keycode":65536,"mods":0}"#,
        ] {
            assert!(
                serde_json::from_str::<ScreenClientMessage>(refused).is_err(),
                "{refused} is refused"
            );
        }
    }

    #[test]
    fn server_messages_round_trip() {
        let hello = ScreenServerMessage::Hello {
            protocol_version: SCREEN_PROTOCOL_VERSION,
            tcc: ScreenTccStatus {
                screen_capture: true,
                accessibility: false,
                post_events: true,
            },
            screen_locked: false,
            secure_input: false,
            control_granted: true,
            display: Some(ScreenDisplayInfo {
                display_id: 1,
                logical_width: 1440,
                logical_height: 900,
                pixel_width: 2880,
                pixel_height: 1800,
                scale: 2.0,
            }),
            raw_input: true,
            pause: true,
        };
        assert_eq!(
            serde_json::to_value(&hello).unwrap()["raw_input"],
            true,
            "hello names the raw input capability"
        );
        assert_eq!(
            serde_json::to_value(&hello).unwrap()["pause"],
            true,
            "hello names the pause capability"
        );
        let old_hello: ScreenServerMessage = serde_json::from_str(
            r#"{"type":"hello","protocol_version":1,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"screen_locked":false,"secure_input":false,"control_granted":false,"display":null}"#,
        )
        .unwrap();
        assert!(
            matches!(
                old_hello,
                ScreenServerMessage::Hello {
                    raw_input: false,
                    pause: false,
                    ..
                }
            ),
            "a helper without raw_input or pause has neither: {old_hello:?}"
        );
        for message in [
            hello,
            ScreenServerMessage::Config {
                epoch: 2,
                display_id: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
                scale: 2.0,
                mode: None,
                codec: None,
            },
            ScreenServerMessage::Config {
                epoch: 3,
                display_id: 7,
                logical_width: 920,
                logical_height: 1100,
                encoded_width: 1840,
                encoded_height: 2200,
                scale: 2.0,
                mode: Some(ScreenDisplayMode::Dynamic),
                codec: Some(ScreenCodec::Hevc),
            },
            ScreenServerMessage::Clipboard { text: "c".into() },
            ScreenServerMessage::ClipboardAck,
            ScreenServerMessage::Error {
                code: "c".into(),
                message: "m".into(),
            },
            ScreenServerMessage::Pong { ts: None },
        ] {
            let text = serde_json::to_string(&message).unwrap();
            let back: ScreenServerMessage = serde_json::from_str(&text).unwrap();
            assert_eq!(back, message, "{text} round-trips");
        }
        let ack: ScreenServerMessage = serde_json::from_str(r#"{"type":"clipboard_ack"}"#).unwrap();
        assert_eq!(
            ack,
            ScreenServerMessage::ClipboardAck,
            "clipboard_ack is snake_case"
        );
    }

    #[test]
    fn display_mode_fields_are_optional_both_ways() {
        // A client from before the mode fields: the helper reads no mode and keeps its display.
        let old: ScreenClientMessage = serde_json::from_str(
            r#"{"type":"configure","max_width":2880,"max_height":1800,"fps":null}"#,
        )
        .unwrap();
        assert_eq!(
            old,
            ScreenClientMessage::Configure {
                max_width: Some(2880),
                max_height: Some(1800),
                fps: None,
                mode: None,
                logical_width: None,
                logical_height: None,
                codecs: None,
            },
            "a v1 configure still decodes"
        );
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"type":"configure","max_width":2880,"max_height":1800,"fps":null}"#,
            "unset mode and codec fields stay off the wire, so a v1 helper sees what it always did"
        );
        let dynamic = serde_json::to_value(ScreenClientMessage::Configure {
            max_width: None,
            max_height: None,
            fps: None,
            mode: Some(ScreenDisplayMode::Dynamic),
            logical_width: Some(1280),
            logical_height: Some(760),
            codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
        })
        .unwrap();
        assert_eq!(dynamic["mode"], "dynamic", "modes are snake_case");
        assert_eq!(dynamic["logical_width"], 1280, "the view's width in points");
        assert_eq!(
            dynamic["codecs"],
            serde_json::json!(["hevc", "h264"]),
            "codecs serialize as snake_case strings"
        );

        // A helper from before the mode and codec fields: its config decodes with both absent.
        let old_config: ScreenServerMessage = serde_json::from_str(
            r#"{"type":"config","epoch":1,"display_id":1,"logical_width":1440,"logical_height":900,"encoded_width":2880,"encoded_height":1800,"scale":2.0}"#,
        )
        .unwrap();
        assert!(
            matches!(
                old_config,
                ScreenServerMessage::Config {
                    mode: None,
                    codec: None,
                    ..
                }
            ),
            "a v1 config has no mode or codec: {old_config:?}"
        );
        assert_eq!(
            ScreenDisplayMode::default(),
            ScreenDisplayMode::Fixed,
            "no mode means the fixed display"
        );
        assert_eq!(
            ScreenCodec::default(),
            ScreenCodec::H264,
            "no codec means H.264"
        );
    }

    #[test]
    fn dynamic_configure_carries_xdr_and_portrait_sizes_unchanged() {
        // A wide XDR panel past H.264's 9.44 MP at 2x, a full 6K Pro Display XDR panel in
        // landscape, a Studio Display panel in portrait, and the helper's largest size. The
        // relay passes them on as they are: the helper alone clamps.
        for (width, height) in [(1644, 1500), (3008, 1692), (1440, 2560), (3072, 2560)] {
            let json = format!(
                r#"{{"type":"configure","max_width":{},"max_height":{},"fps":60,"mode":"dynamic","logical_width":{width},"logical_height":{height},"codecs":["hevc","h264"]}}"#,
                width * 2,
                height * 2,
            );
            let configure: ScreenClientMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(
                configure,
                ScreenClientMessage::Configure {
                    max_width: Some(width * 2),
                    max_height: Some(height * 2),
                    fps: Some(60),
                    mode: Some(ScreenDisplayMode::Dynamic),
                    logical_width: Some(width),
                    logical_height: Some(height),
                    codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
                },
                "{width}x{height} pt decodes without clamping"
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    &serde_json::to_string(&configure).unwrap()
                )
                .unwrap(),
                serde_json::from_str::<serde_json::Value>(&json).unwrap(),
                "{width}x{height} pt serializes back to the same JSON"
            );
            round_trip_client(&configure);
        }
    }
}
