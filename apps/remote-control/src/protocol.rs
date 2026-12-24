//! The screen protocol, copied from `conn/apps/server/crates/conn-ws/src/screen.rs`. Remote Control
//! keeps its own copy so it builds without Conn's workspace; change both until "Remote Control 9"
//! removes Factory's. The helper's socket protocol and these messages stay byte for byte the same.
//!
//! The protocol: a Mac's desktop as H.264 or HEVC video plus input and clipboard messages.
//!
//! Three parties speak it. The helper (`Orbit Remote Control Helper.app`, executable `orbit-remote-control-helper`)
//! captures and encodes the desktop and injects input. The `remote-control` service relays
//! between that helper and one viewer on `GET /screen/ws`. Commander decodes the video and
//! sends input.
//!
//! Two framings carry the same messages:
//!
//! - **Unix socket** (helper ↔ server), a byte stream: `[u32 big-endian len][u8 tag][len - 1
//!   payload bytes]`. `len` counts the tag, so it is at least 1 and at most
//!   [`MAX_SCREEN_FRAME_BYTES`].
//! - **WebSocket** (server ↔ client): video as a binary message `[u8 tag][payload]`, control
//!   messages as a text message holding the JSON payload. A UDS frame without its length prefix
//!   is exactly the WebSocket binary message, so the server relays video without copying it.
//!
//! Tags ([`ScreenTag`]): `0x00` UTF-8 JSON ([`ScreenServerMessage`] or [`ScreenClientMessage`]),
//! `0x01` a decoder configuration record (ISO/IEC 14496-15 `avcC` when `config.codec` is absent
//! or `"h264"`, `hvcC` when `config.codec` is `"hevc"`), `0x02` a keyframe access unit (H.264
//! IDR or HEVC IRAP: BLA/IDR/CRA), `0x03` a delta access unit. Access units hold NAL units with
//! 4-byte big-endian length prefixes (AVCC/HVCC), matching `lengthSizeMinusOne = 3`.
//!
//! A configuration change bumps the `epoch`. The helper then sends `config`, the new decoder
//! configuration record (`avcC` or `hvcC`) and a keyframe, in that order. Input carries the epoch
//! its coordinates were computed in; the helper drops input from another epoch and releases every
//! held key and button.
//!
//! Raw input: a helper whose `hello` reports `raw_input` also replays `raw_key` (macOS virtual
//! keycodes and real modifier changes), complete scroll events (phases, momentum and fractional
//! deltas) and the back and forward buttons. Without it, a viewer sends only `key`, `text` and
//! scroll events without those fields.

use serde::{Deserialize, Serialize};

/// The protocol version `hello` reports.
pub const SCREEN_PROTOCOL_VERSION: u32 = 1;
/// The largest UDS frame `len` (tag plus payload) either side accepts.
pub const MAX_SCREEN_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// The size of a UDS frame's length prefix.
pub const SCREEN_LENGTH_PREFIX_BYTES: usize = 4;
/// The largest clipboard text `set_clipboard` and `clipboard` carry, in UTF-8 bytes.
pub const MAX_SCREEN_CLIPBOARD_BYTES: usize = 1024 * 1024;

/// What a frame's payload holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ScreenTag {
    /// A UTF-8 JSON control message.
    Json = 0x00,
    /// A decoder configuration record (ISO/IEC 14496-15): `avcC` for H.264, `hvcC` for HEVC,
    /// as identified by the preceding `config.codec` (absent means H.264).
    AvcConfig = 0x01,
    /// A keyframe access unit (H.264 IDR or HEVC IRAP), 4-byte length-prefixed (AVCC/HVCC).
    KeyFrame = 0x02,
    /// A non-keyframe access unit, 4-byte length-prefixed (AVCC/HVCC).
    DeltaFrame = 0x03,
}

impl ScreenTag {
    /// The tag a byte names, or `None` for an unknown one.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x00 => Some(Self::Json),
            0x01 => Some(Self::AvcConfig),
            0x02 => Some(Self::KeyFrame),
            0x03 => Some(Self::DeltaFrame),
            _ => None,
        }
    }

    /// The tag's wire byte.
    #[must_use]
    pub const fn byte(self) -> u8 {
        self as u8
    }

    /// Whether the payload is video (`avcC` or an access unit) rather than JSON.
    #[must_use]
    pub const fn is_video(self) -> bool {
        !matches!(self, Self::Json)
    }
}

/// Why a frame was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScreenFrameError {
    /// `len` was 0: a frame needs at least its tag.
    Empty,
    /// `len` or the payload is above [`MAX_SCREEN_FRAME_BYTES`].
    TooLarge { len: usize },
    /// The tag byte names no [`ScreenTag`].
    UnknownTag(u8),
}

impl std::fmt::Display for ScreenFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("screen frame has no tag"),
            Self::TooLarge { len } => write!(
                f,
                "screen frame of {len} bytes is above the {MAX_SCREEN_FRAME_BYTES}-byte limit"
            ),
            Self::UnknownTag(tag) => write!(f, "unknown screen frame tag 0x{tag:02x}"),
        }
    }
}

impl std::error::Error for ScreenFrameError {}

/// The frame length a UDS length prefix announces (tag plus payload), checked against the
/// limits before any of it is read.
///
/// # Errors
/// [`ScreenFrameError::Empty`] for 0, [`ScreenFrameError::TooLarge`] above the limit.
pub fn parse_uds_length(
    prefix: [u8; SCREEN_LENGTH_PREFIX_BYTES],
) -> Result<usize, ScreenFrameError> {
    let len = usize::try_from(u32::from_be_bytes(prefix)).unwrap_or(usize::MAX);
    match len {
        0 => Err(ScreenFrameError::Empty),
        len if len > MAX_SCREEN_FRAME_BYTES => Err(ScreenFrameError::TooLarge { len }),
        len => Ok(len),
    }
}

/// One UDS frame: the length prefix, the tag and the payload.
///
/// # Errors
/// [`ScreenFrameError::TooLarge`] when the tag and payload exceed [`MAX_SCREEN_FRAME_BYTES`].
pub fn encode_uds_frame(tag: ScreenTag, payload: &[u8]) -> Result<Vec<u8>, ScreenFrameError> {
    let len = payload.len().saturating_add(1);
    if len > MAX_SCREEN_FRAME_BYTES {
        return Err(ScreenFrameError::TooLarge { len });
    }
    // In range: MAX_SCREEN_FRAME_BYTES fits in a u32.
    let prefix = u32::try_from(len).map_err(|_| ScreenFrameError::TooLarge { len })?;
    let mut frame = Vec::with_capacity(SCREEN_LENGTH_PREFIX_BYTES + len);
    frame.extend_from_slice(&prefix.to_be_bytes());
    frame.push(tag.byte());
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// A frame decoded from the front of a buffer, borrowing its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedFrame<'a> {
    pub tag: ScreenTag,
    pub payload: &'a [u8],
    /// Bytes of the buffer this frame used, prefix included.
    pub consumed: usize,
}

/// The first UDS frame in `buffer`, or `None` until the whole frame has arrived. The length is
/// checked as soon as the prefix is there, so an oversized frame fails before it is buffered.
///
/// # Errors
/// A [`ScreenFrameError`] for a zero or oversized length or an unknown tag.
pub fn decode_uds_frame(buffer: &[u8]) -> Result<Option<DecodedFrame<'_>>, ScreenFrameError> {
    let Some(prefix) = buffer
        .get(..SCREEN_LENGTH_PREFIX_BYTES)
        .and_then(|p| <[u8; SCREEN_LENGTH_PREFIX_BYTES]>::try_from(p).ok())
    else {
        return Ok(None);
    };
    let len = parse_uds_length(prefix)?;
    let end = SCREEN_LENGTH_PREFIX_BYTES + len;
    let Some(body) = buffer.get(SCREEN_LENGTH_PREFIX_BYTES..end) else {
        return Ok(None);
    };
    let (tag, payload) = split_tagged(body)?;
    Ok(Some(DecodedFrame {
        tag,
        payload,
        consumed: end,
    }))
}

/// A WebSocket binary message: the tag, then the payload.
///
/// # Errors
/// [`ScreenFrameError::TooLarge`] when the message would exceed [`MAX_SCREEN_FRAME_BYTES`].
pub fn encode_ws_binary(tag: ScreenTag, payload: &[u8]) -> Result<Vec<u8>, ScreenFrameError> {
    let len = payload.len().saturating_add(1);
    if len > MAX_SCREEN_FRAME_BYTES {
        return Err(ScreenFrameError::TooLarge { len });
    }
    let mut message = Vec::with_capacity(len);
    message.push(tag.byte());
    message.extend_from_slice(payload);
    Ok(message)
}

/// The tag and payload of a WebSocket binary message (or of a UDS frame after its prefix).
///
/// # Errors
/// A [`ScreenFrameError`] for an empty or oversized message or an unknown tag.
pub fn split_tagged(message: &[u8]) -> Result<(ScreenTag, &[u8]), ScreenFrameError> {
    if message.len() > MAX_SCREEN_FRAME_BYTES {
        return Err(ScreenFrameError::TooLarge { len: message.len() });
    }
    let (&tag, payload) = message.split_first().ok_or(ScreenFrameError::Empty)?;
    let tag = ScreenTag::from_byte(tag).ok_or(ScreenFrameError::UnknownTag(tag))?;
    Ok((tag, payload))
}

/// Modifier bits of the stateless `mods` field. Every input event carries the full set held
/// at that moment; the helper sets the event's flags from it and keeps no modifier state of
/// its own beyond what it must release.
pub mod mods {
    pub const SHIFT: u32 = 1 << 0;
    pub const CONTROL: u32 = 1 << 1;
    /// Option (Alt).
    pub const OPTION: u32 = 1 << 2;
    /// Command (Meta).
    pub const COMMAND: u32 = 1 << 3;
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
    pub display_id: u32,
    /// Size in points (`CGDisplayBounds`).
    pub logical_width: u32,
    pub logical_height: u32,
    /// Size in pixels.
    pub pixel_width: u32,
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
    #[default]
    H264,
    Hevc,
}

/// Helper (and server) to client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScreenServerMessage {
    /// First message of a session, and again whenever its state changes. The server rewrites
    /// `control_granted` for each client: it holds the control lease.
    Hello {
        protocol_version: u32,
        tcc: ScreenTccStatus,
        screen_locked: bool,
        secure_input: bool,
        control_granted: bool,
        display: Option<ScreenDisplayInfo>,
        /// Whether the helper replays `raw_key`, complete scroll events and the back and
        /// forward buttons. Absent from helpers that predate it, which do not.
        #[serde(default)]
        raw_input: bool,
    },
    /// The stream's geometry and codec for `epoch`; a decoder configuration record (`avcC` or
    /// `hvcC`) and a keyframe follow.
    Config {
        epoch: u64,
        display_id: u32,
        logical_width: u32,
        logical_height: u32,
        encoded_width: u32,
        encoded_height: u32,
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
        text: String,
    },
    /// `set_clipboard` was written.
    ClipboardAck,
    Error {
        code: String,
        message: String,
    },
    /// The answer to `ping`, echoing its `ts`.
    Pong {
        ts: Option<u64>,
    },
}

/// What a pointer event does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerKind {
    /// Hover, or a drag while a button is held.
    Move,
    Down,
    Up,
    Scroll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Button 4 (macOS button number 3): back in browsers.
    Back,
    /// Button 5 (macOS button number 4): forward in browsers.
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyPhase {
    Down,
    Up,
}

/// What a `raw_key` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawKeyPhase {
    Down,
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
    Began = 1,
    Changed = 2,
    Ended = 4,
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
    Begin = 1,
    Continue = 2,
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
        max_width: Option<u32>,
        max_height: Option<u32>,
        fps: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<ScreenDisplayMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_width: Option<u32>,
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
        epoch: u64,
        kind: PointerKind,
        x: f32,
        y: f32,
        button: Option<MouseButton>,
        click_count: Option<u8>,
        dx: Option<f32>,
        dy: Option<f32>,
        precise: Option<bool>,
        mods: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fixed_dx: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fixed_dy: Option<f64>,
        /// A trackpad or Magic Mouse (`kCGScrollWheelEventIsContinuous`), not a wheel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_continuous: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll_phase: Option<ScrollPhase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        momentum_phase: Option<MomentumPhase>,
    },
    /// A named key (`a`, `enter`, `f5`, `left`, `shift`, ...) going down or up.
    Key {
        epoch: u64,
        phase: KeyPhase,
        key: String,
        mods: u32,
    },
    /// A physical key as a macOS virtual keycode (`kVK_*`), replayed like local hardware
    /// input (needs `hello.raw_input`). A modifier key posts a real `flagsChanged`. `mods` is
    /// the full set held at this key, as on every input event: the helper adds a modifier it
    /// names without a press it saw (held before focus or across `release_all`) and releases
    /// one it no longer names. It also gives the Caps Lock state and confirms a `flags` change.
    RawKey {
        epoch: u64,
        phase: RawKeyPhase,
        keycode: u16,
        mods: u32,
    },
    /// Text typed as Unicode, independent of the Mac's keyboard layout.
    Text {
        epoch: u64,
        text: String,
    },
    /// Releases every key and button this session holds.
    ReleaseAll,
    SetClipboard {
        text: String,
    },
    GetClipboard,
    /// Takes the control lease from whichever client holds it. The server handles it.
    ClaimControl,
    Ping {
        ts: Option<u64>,
    },
}

impl ScreenClientMessage {
    /// Whether the message acts on the Mac (input, clipboard, or a `configure` that changes
    /// its display), so needs the control lease. A `configure` that only bounds the encoded
    /// size, rate, or codecs leaves the desktop alone and does not.
    #[must_use]
    pub const fn needs_control(&self) -> bool {
        match self {
            Self::Configure {
                mode,
                logical_width,
                logical_height,
                ..
            } => mode.is_some() || logical_width.is_some() || logical_height.is_some(),
            Self::Pointer { .. }
            | Self::Key { .. }
            | Self::RawKey { .. }
            | Self::Text { .. }
            | Self::ReleaseAll
            | Self::SetClipboard { .. }
            | Self::GetClipboard
            | Self::ClaimControl => true,
            Self::RequestKeyframe | Self::Ping { .. } => false,
        }
    }
}

/// A JSON message as one UDS frame.
///
/// # Errors
/// [`ScreenFrameError::TooLarge`] when its JSON exceeds the frame limit.
pub fn encode_uds_json(message: &impl Serialize) -> Result<Vec<u8>, ScreenFrameError> {
    // Serializing these plain enums cannot fail; an empty object would still be refused by
    // the peer's typed decode rather than crash either side.
    let json = serde_json::to_vec(message).unwrap_or_default();
    encode_uds_frame(ScreenTag::Json, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        ] {
            round_trip_client(&message);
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
        };
        assert_eq!(
            serde_json::to_value(&hello).unwrap()["raw_input"],
            true,
            "hello names the raw input capability"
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
                    ..
                }
            ),
            "a helper without raw_input has no raw input: {old_hello:?}"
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

    #[test]
    fn video_frames_keep_tag_and_bytes_and_match_the_ws_message() {
        let nal = [0, 0, 0, 2, 0x65, 0x88];
        let frame = encode_uds_frame(ScreenTag::KeyFrame, &nal).unwrap();
        assert_eq!(&frame[..4], &[0, 0, 0, 7], "len counts the tag");
        let decoded = decode_uds_frame(&frame).unwrap().unwrap();
        assert_eq!(decoded.tag, ScreenTag::KeyFrame, "the tag survives");
        assert_eq!(decoded.payload, nal, "the payload survives");
        let ws = encode_ws_binary(ScreenTag::KeyFrame, &nal).unwrap();
        assert_eq!(
            ws,
            frame[4..],
            "a WS message is the frame without its prefix"
        );
        assert_eq!(
            split_tagged(&ws).unwrap(),
            (ScreenTag::KeyFrame, &nal[..]),
            "a WS message splits into tag and payload"
        );
    }

    #[test]
    fn partial_frames_wait_and_two_frames_decode_in_turn() {
        let mut buffer = encode_uds_frame(ScreenTag::DeltaFrame, b"one").unwrap();
        buffer.extend(encode_uds_frame(ScreenTag::AvcConfig, b"two").unwrap());
        assert_eq!(
            decode_uds_frame(&buffer[..3]).unwrap(),
            None,
            "no prefix yet"
        );
        assert_eq!(
            decode_uds_frame(&buffer[..6]).unwrap(),
            None,
            "no payload yet"
        );
        let first = decode_uds_frame(&buffer).unwrap().unwrap();
        assert_eq!(first.payload, b"one", "the first frame comes first");
        let second = decode_uds_frame(&buffer[first.consumed..])
            .unwrap()
            .unwrap();
        assert_eq!(second.tag, ScreenTag::AvcConfig, "the second frame follows");
        assert_eq!(second.payload, b"two", "the second frame's bytes");
    }

    #[test]
    fn oversized_empty_and_unknown_frames_are_refused() {
        let too_long = u32::try_from(MAX_SCREEN_FRAME_BYTES + 1).unwrap();
        assert_eq!(
            decode_uds_frame(&too_long.to_be_bytes()),
            Err(ScreenFrameError::TooLarge {
                len: MAX_SCREEN_FRAME_BYTES + 1
            }),
            "an oversized length fails before its bytes arrive"
        );
        assert_eq!(
            decode_uds_frame(&u32::MAX.to_be_bytes()),
            Err(ScreenFrameError::TooLarge {
                len: usize::try_from(u32::MAX).unwrap()
            }),
            "the largest prefix is refused"
        );
        assert_eq!(
            decode_uds_frame(&[0, 0, 0, 0]),
            Err(ScreenFrameError::Empty),
            "a frame needs its tag"
        );
        assert_eq!(
            decode_uds_frame(&[0, 0, 0, 1, 0x7f]),
            Err(ScreenFrameError::UnknownTag(0x7f)),
            "an unknown tag is refused"
        );
        let payload = vec![0u8; MAX_SCREEN_FRAME_BYTES];
        assert!(
            matches!(
                encode_uds_frame(ScreenTag::KeyFrame, &payload),
                Err(ScreenFrameError::TooLarge { .. })
            ),
            "the encoder refuses what the decoder would"
        );
        assert!(
            encode_uds_frame(ScreenTag::KeyFrame, &payload[1..]).is_ok(),
            "the largest frame encodes"
        );
        assert_eq!(
            split_tagged(&[]),
            Err(ScreenFrameError::Empty),
            "an empty WS message"
        );
    }

    #[test]
    fn only_input_clipboard_and_display_changes_need_control() {
        assert!(
            ScreenClientMessage::GetClipboard.needs_control(),
            "clipboard reads need control"
        );
        assert!(
            ScreenClientMessage::ClaimControl.needs_control(),
            "claiming needs operate"
        );
        assert!(
            !ScreenClientMessage::RequestKeyframe.needs_control(),
            "viewers may ask for keyframes"
        );
        assert!(
            !ScreenClientMessage::Ping { ts: None }.needs_control(),
            "viewers may ping"
        );
        assert!(
            ScreenClientMessage::RawKey {
                epoch: 1,
                phase: RawKeyPhase::Down,
                keycode: 0x31,
                mods: mods::COMMAND,
            }
            .needs_control(),
            "raw keys need control, like key"
        );
        let encoding_only = ScreenClientMessage::Configure {
            max_width: Some(1280),
            max_height: Some(800),
            fps: Some(30),
            mode: None,
            logical_width: None,
            logical_height: None,
            codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
        };
        assert!(
            !encoding_only.needs_control(),
            "bounding the encoded size and codecs leaves the desktop alone"
        );
        let display_changes = [
            (Some(ScreenDisplayMode::Dynamic), Some(920), Some(1100)),
            (Some(ScreenDisplayMode::Fixed), None, None),
            (None, Some(920), None),
            (None, None, Some(1100)),
        ];
        for (mode, logical_width, logical_height) in display_changes {
            let configure = ScreenClientMessage::Configure {
                max_width: None,
                max_height: None,
                fps: None,
                mode,
                logical_width,
                logical_height,
                codecs: None,
            };
            assert!(
                configure.needs_control(),
                "a configure that changes the display needs control: {configure:?}"
            );
        }
    }
}
