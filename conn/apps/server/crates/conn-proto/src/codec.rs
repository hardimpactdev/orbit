//! `postcard` + transparent `lz4_flex` framing (> 4 KiB threshold).

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

/// Payloads strictly larger than 4 KiB are transparently compressed with `lz4_flex`.
pub const COMPRESSION_THRESHOLD_BYTES: usize = 4 * 1024;

/// Storage blob format version byte prepended to durable SQLite `postcard` blobs so future
/// schema evolutions never silently fail to decode historical rows.
pub const STORAGE_BLOB_FORMAT_V1: u8 = 1;

/// Header byte for an uncompressed `postcard` payload.
pub const FLAG_RAW: u8 = 0;

/// Header byte for an `lz4_flex` size-prepended compressed `postcard` payload.
pub const FLAG_LZ4: u8 = 1;

/// Default upper bound on a decoded payload (64 MiB).
pub const DEFAULT_MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum permitted wire/decoded message size for large snapshots (512 MiB).
pub const MAX_WIRE_FRAME_BYTES: usize = 512 * 1024 * 1024;

/// Byte length of the big-endian `u32` frame prefix used on byte streams (QUIC).
pub const LENGTH_PREFIX_BYTES: usize = 4;

/// Errors produced while encoding or decoding `conn-proto` wire frames.
#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("wire frame is empty")]
    EmptyFrame,
    #[error("unknown compression flag byte: 0x{0:02x}")]
    UnknownFlag(u8),
    #[error("unsupported storage blob schema version: {0}")]
    UnsupportedBlobVersion(u8),
    #[error("truncated compressed frame header")]
    TruncatedHeader,
    #[error("frame exceeds maximum allowed size ({actual} > {limit} bytes)")]
    FrameTooLarge { actual: usize, limit: usize },
    #[error("postcard serialization error: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("lz4 decompression error: {0}")]
    Lz4(String),
}

/// Encodes `value` into a `conn-proto` wire frame, enforcing an encode-side upper bound on
/// the raw serialized payload so a writer can never persist a blob that the decoder will reject.
pub fn encode_frame_checked<T: Serialize>(
    value: &T,
    max_decoded_bytes: usize,
) -> Result<Vec<u8>, ProtoError> {
    let raw = postcard::to_allocvec(value)?;
    if raw.len() > max_decoded_bytes {
        return Err(ProtoError::FrameTooLarge {
            actual: raw.len(),
            limit: max_decoded_bytes,
        });
    }
    if raw.len() > COMPRESSION_THRESHOLD_BYTES {
        let compressed = lz4_flex::compress_prepend_size(&raw);
        if compressed.len() < raw.len() {
            let mut out = Vec::with_capacity(1 + compressed.len());
            out.push(FLAG_LZ4);
            out.extend_from_slice(&compressed);
            return Ok(out);
        }
    }
    let mut out = Vec::with_capacity(1 + raw.len());
    out.push(FLAG_RAW);
    out.extend_from_slice(&raw);
    Ok(out)
}

/// Encodes `value` into a versioned durable storage blob (`[STORAGE_BLOB_FORMAT_V1][flag][body]`)
/// enforcing `max_decoded_bytes` on the raw `postcard` payload before compression.
pub fn encode_versioned_blob<T: Serialize>(
    value: &T,
    max_decoded_bytes: usize,
) -> Result<Vec<u8>, ProtoError> {
    let frame = encode_frame_checked(value, max_decoded_bytes)?;
    let mut out = Vec::with_capacity(1 + frame.len());
    out.push(STORAGE_BLOB_FORMAT_V1);
    out.extend_from_slice(&frame);
    Ok(out)
}

/// Decodes a versioned durable storage blob produced by [`encode_versioned_blob`].
/// Returns `(format_version, value)`.
pub fn decode_versioned_blob<T: DeserializeOwned>(
    bytes: &[u8],
    max_decoded_bytes: usize,
) -> Result<(u8, T), ProtoError> {
    let (&version, rest) = bytes.split_first().ok_or(ProtoError::EmptyFrame)?;
    if version != STORAGE_BLOB_FORMAT_V1 {
        return Err(ProtoError::UnsupportedBlobVersion(version));
    }
    let value = decode_frame_with_limit(rest, max_decoded_bytes)?;
    Ok((version, value))
}

/// Encodes `value` into a `conn-proto` wire frame using [`COMPRESSION_THRESHOLD_BYTES`] (4 KiB).
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtoError> {
    encode_frame_with_threshold(value, COMPRESSION_THRESHOLD_BYTES)
}

/// Encodes `value` into a `conn-proto` wire frame, compressing with `lz4_flex` whenever the
/// serialized `postcard` bytes exceed `threshold_bytes` and compression shrinks the payload.
pub fn encode_frame_with_threshold<T: Serialize>(
    value: &T,
    threshold_bytes: usize,
) -> Result<Vec<u8>, ProtoError> {
    let raw = postcard::to_allocvec(value)?;
    if raw.len() > threshold_bytes {
        let compressed = lz4_flex::compress_prepend_size(&raw);
        if compressed.len() < raw.len() {
            let mut out = Vec::with_capacity(1 + compressed.len());
            out.push(FLAG_LZ4);
            out.extend_from_slice(&compressed);
            return Ok(out);
        }
    }
    let mut out = Vec::with_capacity(1 + raw.len());
    out.push(FLAG_RAW);
    out.extend_from_slice(&raw);
    Ok(out)
}

/// Decodes a `conn-proto` wire frame with [`DEFAULT_MAX_DECODED_BYTES`] safety limit.
pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtoError> {
    decode_frame_with_limit(bytes, DEFAULT_MAX_DECODED_BYTES)
}

/// Decodes a `conn-proto` wire frame, rejecting any raw or decompressed payload above
/// `max_decoded_bytes` before allocating the decompression buffer.
pub fn decode_frame_with_limit<T: DeserializeOwned>(
    bytes: &[u8],
    max_decoded_bytes: usize,
) -> Result<T, ProtoError> {
    let (&flag, body) = bytes.split_first().ok_or(ProtoError::EmptyFrame)?;
    match flag {
        FLAG_RAW => {
            if body.len() > max_decoded_bytes {
                return Err(ProtoError::FrameTooLarge {
                    actual: body.len(),
                    limit: max_decoded_bytes,
                });
            }
            Ok(postcard::from_bytes(body)?)
        }
        FLAG_LZ4 => {
            let size_bytes: [u8; 4] = body
                .get(..4)
                .ok_or(ProtoError::TruncatedHeader)?
                .try_into()
                .map_err(|_| ProtoError::TruncatedHeader)?;
            let declared_len = u32::from_le_bytes(size_bytes) as usize;
            if declared_len > max_decoded_bytes {
                return Err(ProtoError::FrameTooLarge {
                    actual: declared_len,
                    limit: max_decoded_bytes,
                });
            }
            let decompressed = lz4_flex::decompress_size_prepended(body)
                .map_err(|err| ProtoError::Lz4(err.to_string()))?;
            if decompressed.len() > max_decoded_bytes {
                return Err(ProtoError::FrameTooLarge {
                    actual: decompressed.len(),
                    limit: max_decoded_bytes,
                });
            }
            Ok(postcard::from_bytes(&decompressed)?)
        }
        other => Err(ProtoError::UnknownFlag(other)),
    }
}

/// Encodes `value` with a 4-byte big-endian length prefix for byte-oriented streams (QUIC).
pub fn encode_length_prefixed<T: Serialize>(
    value: &T,
    max_wire_bytes: usize,
) -> Result<Vec<u8>, ProtoError> {
    let payload = encode_frame(value)?;
    if payload.len() > max_wire_bytes {
        return Err(ProtoError::FrameTooLarge {
            actual: payload.len(),
            limit: max_wire_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
        actual: payload.len(),
        limit: u32::MAX as usize,
    })?;
    let mut out = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Validates and parses a 4-byte big-endian stream length prefix against `max_wire_bytes`.
pub fn parse_length_prefix(
    header: [u8; LENGTH_PREFIX_BYTES],
    max_wire_bytes: usize,
) -> Result<usize, ProtoError> {
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(ProtoError::EmptyFrame);
    }
    if len > max_wire_bytes {
        return Err(ProtoError::FrameTooLarge {
            actual: len,
            limit: max_wire_bytes,
        });
    }
    Ok(len)
}
