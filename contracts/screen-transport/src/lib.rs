//! The Remote Control screen protocol: a Mac's desktop as H.264 or HEVC video plus input and
//! clipboard messages. This crate is the one Rust definition of it, shared by the
//! `remote-control` service and Commander's `conn-client`. The helper's Swift copy
//! (`apps/remote-control/macos/Sources/OrbitRemoteControlHelper/Protocol.swift`) is held to the shared subset by
//! `fixtures/protocol-vectors.json`, which the tests here and the helper's
//! `ProtocolParityTests.swift` both read.
//!
//! Three parties speak it. The helper (`Orbit Remote Control Helper.app`, executable
//! `orbit-remote-control-helper`) captures and encodes the desktop and injects input. The
//! `remote-control` service relays between that helper and one viewer on `GET /screen/ws`.
//! Commander decodes the video and sends input.
//!
//! Two framings carry the same messages ([`framing`]):
//!
//! - **Unix socket** (helper ↔ service), a byte stream: `[u32 big-endian len][u8 tag][len - 1
//!   payload bytes]`. `len` counts the tag, so it is at least 1 and at most
//!   [`MAX_SCREEN_FRAME_BYTES`].
//! - **WebSocket** (service ↔ viewer): video as a binary message `[u8 tag][payload]`, control
//!   messages as a text message holding the JSON payload. A UDS frame without its length prefix
//!   is exactly the WebSocket binary message, so the service relays video without copying it.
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
//!
//! Pause: a helper whose `hello` reports `pause` honours `pause`, which stops capture and
//! encoding but keeps the socket and the display in place, and `resume`, which applies any
//! `configure` queued meanwhile and answers with a new `config`, decoder record and keyframe.
//! Without it, a viewer sends neither.
//!
//! The optional UDP video carrier ([`udp`]) extends the viewer's `hello` with a one-time bind
//! offer and moves keyframes and deltas into datagrams. It is Rust-only: the helper never sees
//! it.

pub mod framing;
pub mod protocol;
pub mod udp;

pub use framing::*;
pub use protocol::*;
pub use udp::*;
