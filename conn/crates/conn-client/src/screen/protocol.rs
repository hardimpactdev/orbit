//! The screen protocol as a client speaks it on `GET /screen/ws`: video arrives as binary
//! messages (`[u8 tag][payload]`, see [`split_tagged`]) and control messages as JSON text
//! ([`ScreenServerMessage`]); the client sends [`ScreenClientMessage`] as JSON text.

pub use screen_transport::{
    CLOSE_HELPER_GONE, CLOSE_REPLACED, CLOSE_REVOKED, CLOSE_SCREEN_DISABLED, CLOSE_TOO_SLOW,
    DecodedFrame, KeyPhase, MAX_SCREEN_CLIPBOARD_BYTES, MAX_SCREEN_FRAME_BYTES, MomentumPhase,
    MouseButton, PointerKind, RawKeyPhase, SCREEN_LENGTH_PREFIX_BYTES, SCREEN_PROTOCOL_VERSION,
    ScreenClientMessage, ScreenCodec, ScreenDisplayInfo, ScreenDisplayMode, ScreenFrameError,
    ScreenServerMessage, ScreenTag, ScreenTccStatus, ScrollPhase, UnknownScrollPhase,
    decode_uds_frame, encode_uds_frame, encode_uds_json, encode_ws_binary, mods, parse_uds_length,
    split_tagged,
};

/// One message from `/screen/ws`, decoded.
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenEvent<'a> {
    Control(ScreenServerMessage),
    /// An `avcC` record or an access unit, borrowing the message's bytes.
    Video {
        tag: ScreenTag,
        payload: &'a [u8],
    },
}

/// Why a WebSocket message could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum ScreenDecodeError {
    #[error(transparent)]
    Frame(#[from] ScreenFrameError),
    #[error("invalid screen control message: {0}")]
    Json(#[from] serde_json::Error),
    /// A binary message tagged as JSON: control messages travel as text.
    #[error("a binary screen message carried JSON")]
    BinaryJson,
}

/// Decodes a text message from `/screen/ws`.
///
/// # Errors
/// [`ScreenDecodeError::Json`] when it is not a [`ScreenServerMessage`].
pub fn decode_text(text: &str) -> Result<ScreenEvent<'static>, ScreenDecodeError> {
    Ok(ScreenEvent::Control(serde_json::from_str(text)?))
}

/// Decodes a binary message from `/screen/ws`.
///
/// # Errors
/// A [`ScreenDecodeError`] for an empty, oversized, unknown or JSON-tagged message.
pub fn decode_binary(message: &[u8]) -> Result<ScreenEvent<'_>, ScreenDecodeError> {
    match split_tagged(message)? {
        (ScreenTag::Json, _) => Err(ScreenDecodeError::BinaryJson),
        (tag, payload) => Ok(ScreenEvent::Video { tag, payload }),
    }
}

/// A client message as the text of a WebSocket message.
#[must_use]
pub fn encode_text(message: &ScreenClientMessage) -> String {
    // These plain enums always serialize.
    serde_json::to_string(message).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_video_and_control_messages() {
        assert_eq!(
            decode_binary(&[0x03, 0, 0, 0, 1, 0x41]).unwrap(),
            ScreenEvent::Video {
                tag: ScreenTag::DeltaFrame,
                payload: &[0, 0, 0, 1, 0x41],
            }
        );
        assert!(matches!(
            decode_binary(&[0x00, b'{', b'}']),
            Err(ScreenDecodeError::BinaryJson)
        ));
        assert!(matches!(
            decode_binary(&[]),
            Err(ScreenDecodeError::Frame(_))
        ));
        assert_eq!(
            decode_text(r#"{"type":"pong","ts":5}"#).unwrap(),
            ScreenEvent::Control(ScreenServerMessage::Pong { ts: Some(5) })
        );
        assert!(decode_text(r#"{"type":"nope"}"#).is_err());
    }

    #[test]
    fn encodes_client_messages_as_tagged_json() {
        assert_eq!(
            encode_text(&ScreenClientMessage::ClaimControl),
            r#"{"type":"claim_control"}"#
        );
    }
}
