//! Tags, limits, the Unix-socket and WebSocket framings, and the service's close codes.

use serde::Serialize;

/// The protocol version `hello` reports.
pub const SCREEN_PROTOCOL_VERSION: u32 = 1;
/// The largest UDS frame `len` (tag plus payload), WebSocket binary message or reassembled UDP
/// frame either side accepts.
pub const MAX_SCREEN_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// The size of a UDS frame's length prefix.
pub const SCREEN_LENGTH_PREFIX_BYTES: usize = 4;
/// The largest clipboard text `set_clipboard` and `clipboard` carry, in UTF-8 bytes.
pub const MAX_SCREEN_CLIPBOARD_BYTES: usize = 1024 * 1024;

/// The viewer did not read its control messages.
pub const CLOSE_TOO_SLOW: u16 = 1008;
/// The helper went away; the viewer may reconnect.
pub const CLOSE_HELPER_GONE: u16 = 1011;
/// The viewer's session was admitted by a key, Instance or host link that is no longer current.
pub const CLOSE_REVOKED: u16 = 4401;
/// The close reason sent with [`CLOSE_REVOKED`].
pub const CLOSE_REVOKED_REASON: &str = "access revoked";
/// `screen.json` turned the screen view off while the viewer watched.
pub const CLOSE_SCREEN_DISABLED: u16 = 4403;
/// The close reason sent with [`CLOSE_SCREEN_DISABLED`].
pub const CLOSE_SCREEN_DISABLED_REASON: &str = "screen sharing turned off";
/// A newer viewer took over.
pub const CLOSE_REPLACED: u16 = 4409;
/// The close reason sent with [`CLOSE_REPLACED`].
pub const CLOSE_REPLACED_REASON: &str = "replaced by a newer viewer";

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
    TooLarge {
        /// The refused length.
        len: usize,
    },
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
    /// What the payload holds.
    pub tag: ScreenTag,
    /// The bytes after the tag.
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
}
