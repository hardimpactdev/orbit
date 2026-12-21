//! JSON encoding of preamble and control messages.

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// The largest encoded message either peer accepts. Frames travel in shared memory, never here.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// A message that could not be encoded or decoded.
#[derive(Debug, Error)]
pub enum CodecError {
    /// The message is larger than [`MAX_MESSAGE_BYTES`].
    #[error("message of {0} bytes exceeds the {MAX_MESSAGE_BYTES}-byte limit")]
    TooLarge(usize),
    /// The bytes are not a valid message of the expected type.
    #[error("malformed message: {0}")]
    Json(#[from] serde_json::Error),
}

/// Encodes `message` as JSON, refusing one larger than [`MAX_MESSAGE_BYTES`].
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, CodecError> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(CodecError::TooLarge(bytes.len()));
    }
    Ok(bytes)
}

/// Decodes one JSON message, refusing one larger than [`MAX_MESSAGE_BYTES`].
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CodecError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(CodecError::TooLarge(bytes.len()));
    }
    Ok(serde_json::from_slice(bytes)?)
}
