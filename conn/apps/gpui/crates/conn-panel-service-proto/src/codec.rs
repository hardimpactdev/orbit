//! Bounded chunked encoding of control messages over raw frames, and the preamble's JSON frames.
//!
//! A control message is a JSON metadata document and a raw byte body beside it, encoded as
//! `u32` little-endian metadata length, the metadata, then the body unchanged. The body is never
//! escaped, so a 20 MiB response of arbitrary bytes stays 20 MiB on the wire.
//!
//! The encoded message is split into chunks, each sent as one raw frame:
//!
//! ```text
//! u8  kind = 0xC5
//! u64 message sequence number (little-endian), 1 for a connection's first message
//! u32 chunk index
//! u32 chunk count
//! u64 encoded message length
//! ... chunk payload
//! ```
//!
//! Every chunk but the last carries exactly [`MAX_CHUNK_PAYLOAD_BYTES`]; the last carries the
//! rest, so a frame is never larger than [`CHUNK_HEADER_BYTES`] + 2 MiB, well under the 4 MiB
//! transport limit ([`MAX_FRAME_BYTES`]). A message is at most [`MAX_MESSAGE_BYTES`] (96 MiB).
//!
//! The [`Reassembler`] of one direction holds at most one message in flight. It fails closed:
//! a chunk of another message, out of order, of the wrong size, past a limit or malformed in any
//! way is an error, and every later chunk is refused too. Drop the connection then.

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// The largest raw frame the transport carries (`conn-web`'s 4 MiB frame limit).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// The largest chunk payload: every encoded frame stays under [`MAX_FRAME_BYTES`].
pub const MAX_CHUNK_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// The bytes of a chunk header.
pub const CHUNK_HEADER_BYTES: usize = 25;
/// The largest encoded message, metadata and body together.
pub const MAX_MESSAGE_BYTES: usize = 96 * 1024 * 1024;
/// The largest preamble frame.
const MAX_PREAMBLE_BYTES: usize = 64 * 1024;
/// The first byte of every chunk.
const CHUNK_KIND: u8 = 0xC5;
/// The metadata length prefix.
const META_LEN_BYTES: usize = 4;

/// A message that could not be encoded or decoded.
#[derive(Debug, Error)]
pub enum CodecError {
    /// A message, chunk or preamble over its limit.
    #[error("{what} of {len} bytes exceeds the {limit}-byte limit")]
    TooLarge {
        /// What was too large.
        what: &'static str,
        /// Its size.
        len: usize,
        /// The limit.
        limit: usize,
    },
    /// A chunk that is not the next one expected, or that is ill-formed.
    #[error("malformed chunk: {0}")]
    Malformed(&'static str),
    /// An earlier chunk failed; this direction accepts nothing more.
    #[error("an earlier chunk failed; the stream is closed")]
    Poisoned,
    /// The metadata is not valid JSON of the expected type.
    #[error("malformed message: {0}")]
    Json(#[from] serde_json::Error),
}

/// Encodes a preamble document as one JSON frame.
///
/// # Errors
///
/// [`CodecError::Json`], or [`CodecError::TooLarge`] past 64 KiB.
pub fn encode_preamble<T: Serialize>(message: &T) -> Result<Vec<u8>, CodecError> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > MAX_PREAMBLE_BYTES {
        return Err(CodecError::TooLarge {
            what: "preamble",
            len: bytes.len(),
            limit: MAX_PREAMBLE_BYTES,
        });
    }
    Ok(bytes)
}

/// Decodes one preamble frame.
///
/// # Errors
///
/// [`CodecError::TooLarge`] past 64 KiB, or [`CodecError::Json`].
pub fn decode_preamble<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CodecError> {
    if bytes.len() > MAX_PREAMBLE_BYTES {
        return Err(CodecError::TooLarge {
            what: "preamble",
            len: bytes.len(),
            limit: MAX_PREAMBLE_BYTES,
        });
    }
    Ok(serde_json::from_slice(bytes)?)
}

/// How many chunks an encoded message of `total` bytes takes.
fn chunk_count(total: usize) -> usize {
    total.div_ceil(MAX_CHUNK_PAYLOAD_BYTES).max(1)
}

/// The payload size of chunk `index` of a message of `total` bytes.
fn chunk_len(total: usize, index: usize) -> usize {
    let start = index * MAX_CHUNK_PAYLOAD_BYTES;
    total.saturating_sub(start).min(MAX_CHUNK_PAYLOAD_BYTES)
}

/// One direction's encoder: numbers messages and splits them into frames.
#[derive(Debug)]
pub struct Chunker {
    next_seq: u64,
}

impl Default for Chunker {
    fn default() -> Self {
        Self::new()
    }
}

impl Chunker {
    /// The encoder of a new connection: its first message is number 1.
    #[must_use]
    pub fn new() -> Self {
        Self { next_seq: 1 }
    }

    /// Encodes `metadata` as JSON with `body` beside it, unescaped, and returns its frames in
    /// order. Send all of them, in order, before the next message.
    ///
    /// # Errors
    ///
    /// [`CodecError::Json`], or [`CodecError::TooLarge`] past [`MAX_MESSAGE_BYTES`].
    pub fn encode<T: Serialize>(
        &mut self,
        metadata: &T,
        body: &[u8],
    ) -> Result<Frames, CodecError> {
        let meta = serde_json::to_vec(metadata)?;
        let total = META_LEN_BYTES + meta.len() + body.len();
        if total > MAX_MESSAGE_BYTES {
            return Err(CodecError::TooLarge {
                what: "message",
                len: total,
                limit: MAX_MESSAGE_BYTES,
            });
        }
        let meta_len = u32::try_from(meta.len()).map_err(|_| CodecError::TooLarge {
            what: "metadata",
            len: meta.len(),
            limit: MAX_MESSAGE_BYTES,
        })?;
        let mut encoded = Vec::with_capacity(total);
        encoded.extend_from_slice(&meta_len.to_le_bytes());
        encoded.extend_from_slice(&meta);
        encoded.extend_from_slice(body);
        let seq = self.next_seq;
        self.next_seq += 1;
        Ok(Frames {
            seq,
            encoded,
            next_index: 0,
        })
    }
}

/// The frames of one encoded message, produced one at a time.
#[derive(Debug)]
pub struct Frames {
    seq: u64,
    encoded: Vec<u8>,
    next_index: usize,
}

impl Frames {
    /// How many frames the message takes.
    #[must_use]
    pub fn frame_count(&self) -> usize {
        chunk_count(self.encoded.len())
    }

    /// The encoded size of the message, before chunk headers.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        self.encoded.len()
    }
}

impl Iterator for Frames {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        let total = self.encoded.len();
        let count = chunk_count(total);
        if self.next_index >= count {
            return None;
        }
        let index = self.next_index;
        self.next_index += 1;
        let start = index * MAX_CHUNK_PAYLOAD_BYTES;
        let len = chunk_len(total, index);
        let mut frame = Vec::with_capacity(CHUNK_HEADER_BYTES + len);
        frame.push(CHUNK_KIND);
        frame.extend_from_slice(&self.seq.to_le_bytes());
        // Both fit: `count` is at most 48 and `total` at most 96 MiB.
        frame.extend_from_slice(&u32::try_from(index).unwrap_or(u32::MAX).to_le_bytes());
        frame.extend_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_le_bytes());
        frame.extend_from_slice(&(total as u64).to_le_bytes());
        frame.extend_from_slice(&self.encoded[start..start + len]);
        Some(frame)
    }
}

/// A whole control message: its JSON metadata and its raw body.
#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    /// The metadata, a JSON document.
    pub metadata: Vec<u8>,
    /// The body, exactly as sent.
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Message {
    // A message may carry bearer tokens or response bodies: only the sizes are shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message")
            .field("metadata", &format_args!("<{} bytes>", self.metadata.len()))
            .field("body", &format_args!("<{} bytes>", self.body.len()))
            .finish()
    }
}

impl Message {
    /// Decodes the metadata as `T`.
    ///
    /// # Errors
    ///
    /// [`CodecError::Json`].
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, CodecError> {
        Ok(serde_json::from_slice(&self.metadata)?)
    }
}

/// The message being reassembled.
#[derive(Debug)]
struct Partial {
    seq: u64,
    count: usize,
    total: usize,
    next_index: usize,
    buf: Vec<u8>,
}

/// One direction's decoder: at most one message in flight, fail-closed.
#[derive(Debug)]
pub struct Reassembler {
    next_seq: u64,
    partial: Option<Partial>,
    poisoned: bool,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

/// A chunk's parsed header.
struct Header {
    seq: u64,
    index: usize,
    count: usize,
    total: usize,
}

fn parse_header(frame: &[u8]) -> Result<(Header, &[u8]), CodecError> {
    let (head, payload) = frame
        .split_at_checked(CHUNK_HEADER_BYTES)
        .ok_or(CodecError::Malformed("truncated header"))?;
    if head[0] != CHUNK_KIND {
        return Err(CodecError::Malformed("not a chunk"));
    }
    let u64_at = |at: usize| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&head[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    let u32_at = |at: usize| {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&head[at..at + 4]);
        u32::from_le_bytes(bytes)
    };
    let to_usize = |value: u64| usize::try_from(value).map_err(|_| CodecError::Malformed("size"));
    Ok((
        Header {
            seq: u64_at(1),
            index: to_usize(u64::from(u32_at(9)))?,
            count: to_usize(u64::from(u32_at(13)))?,
            total: to_usize(u64_at(17))?,
        },
        payload,
    ))
}

impl Reassembler {
    /// The decoder of a new connection: it expects message number 1 first.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            partial: None,
            poisoned: false,
        }
    }

    /// Whether a message is partly received.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.partial.is_some()
    }

    /// Takes the next frame: the whole message once its last chunk arrived, else `None`.
    ///
    /// # Errors
    ///
    /// [`CodecError::Malformed`] or [`CodecError::TooLarge`] for a chunk that does not fit, and
    /// [`CodecError::Poisoned`] for every chunk after one that failed.
    pub fn push(&mut self, frame: &[u8]) -> Result<Option<Message>, CodecError> {
        if self.poisoned {
            return Err(CodecError::Poisoned);
        }
        let result = self.accept(frame);
        if result.is_err() {
            self.poisoned = true;
            self.partial = None;
        }
        result
    }

    fn accept(&mut self, frame: &[u8]) -> Result<Option<Message>, CodecError> {
        if frame.len() > MAX_FRAME_BYTES {
            return Err(CodecError::TooLarge {
                what: "frame",
                len: frame.len(),
                limit: MAX_FRAME_BYTES,
            });
        }
        let (header, payload) = parse_header(frame)?;
        if payload.len() > MAX_CHUNK_PAYLOAD_BYTES {
            return Err(CodecError::TooLarge {
                what: "chunk",
                len: payload.len(),
                limit: MAX_CHUNK_PAYLOAD_BYTES,
            });
        }
        if header.total > MAX_MESSAGE_BYTES {
            return Err(CodecError::TooLarge {
                what: "message",
                len: header.total,
                limit: MAX_MESSAGE_BYTES,
            });
        }
        if header.total < META_LEN_BYTES {
            return Err(CodecError::Malformed("message shorter than its prefix"));
        }
        if header.count != chunk_count(header.total) {
            return Err(CodecError::Malformed(
                "chunk count does not match the length",
            ));
        }
        if header.index >= header.count {
            return Err(CodecError::Malformed("chunk index past the count"));
        }
        if payload.len() != chunk_len(header.total, header.index) {
            return Err(CodecError::Malformed("chunk of the wrong size"));
        }
        let partial = match self.partial.as_mut() {
            None => {
                if header.seq != self.next_seq {
                    return Err(CodecError::Malformed("message out of sequence"));
                }
                if header.index != 0 {
                    return Err(CodecError::Malformed("chunk out of order"));
                }
                self.partial.insert(Partial {
                    seq: header.seq,
                    count: header.count,
                    total: header.total,
                    next_index: 0,
                    buf: Vec::new(),
                })
            }
            Some(partial) => {
                if header.seq != partial.seq {
                    return Err(CodecError::Malformed(
                        "a second message while one is in flight",
                    ));
                }
                if header.count != partial.count || header.total != partial.total {
                    return Err(CodecError::Malformed("chunk header changed mid-message"));
                }
                if header.index != partial.next_index {
                    return Err(CodecError::Malformed("chunk out of order"));
                }
                partial
            }
        };
        partial.buf.extend_from_slice(payload);
        partial.next_index += 1;
        if partial.next_index < partial.count {
            return Ok(None);
        }
        let Some(done) = self.partial.take() else {
            return Err(CodecError::Malformed("no message in flight"));
        };
        self.next_seq += 1;
        split_message(done.buf).map(Some)
    }
}

/// Splits an encoded message into its metadata and body.
fn split_message(mut encoded: Vec<u8>) -> Result<Message, CodecError> {
    let mut prefix = [0u8; META_LEN_BYTES];
    prefix.copy_from_slice(
        encoded
            .get(..META_LEN_BYTES)
            .ok_or(CodecError::Malformed("message shorter than its prefix"))?,
    );
    let meta_len = usize::try_from(u32::from_le_bytes(prefix))
        .map_err(|_| CodecError::Malformed("metadata length"))?;
    let meta_end = META_LEN_BYTES
        .checked_add(meta_len)
        .filter(|end| *end <= encoded.len())
        .ok_or(CodecError::Malformed(
            "metadata past the end of the message",
        ))?;
    let body = encoded.split_off(meta_end);
    encoded.drain(..META_LEN_BYTES);
    Ok(Message {
        metadata: encoded,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(chunker: &mut Chunker, body: &[u8]) -> Vec<Vec<u8>> {
        chunker
            .encode(&serde_json::json!({"type": "t"}), body)
            .expect("encode")
            .collect()
    }

    #[test]
    fn a_large_binary_body_is_chunked_without_expansion() {
        // 20 MiB of bytes that are no valid UTF-8 and full of control characters: JSON would
        // escape most of them six-fold.
        let body: Vec<u8> = (0..20 * 1024 * 1024)
            .map(|i: usize| [0x00, 0xff, 0x1f, 0xc3, b'"', b'\\'][i % 6])
            .collect();
        let mut chunker = Chunker::new();
        let encoded = chunker
            .encode(&serde_json::json!({"type": "t"}), &body)
            .expect("encode");
        let overhead = encoded.encoded_len() - body.len();
        assert!(overhead < 64, "only the metadata is added: {overhead}");
        let frames: Vec<Vec<u8>> = encoded.collect();
        assert_eq!(frames.len(), 11, "ten 2 MiB chunks and a small tail");
        for frame in &frames {
            assert!(frame.len() < MAX_FRAME_BYTES, "frame of {}", frame.len());
            assert!(
                frame.len() <= CHUNK_HEADER_BYTES + MAX_CHUNK_PAYLOAD_BYTES,
                "within a chunk"
            );
        }
        let mut reassembler = Reassembler::new();
        let mut done = None;
        for frame in &frames {
            assert!(done.is_none(), "nothing after the last chunk");
            done = reassembler.push(frame).expect("push");
        }
        let message = done.expect("whole");
        assert_eq!(message.body, body, "the body comes back byte for byte");
        assert!(!reassembler.in_flight(), "nothing left in flight");
    }

    #[test]
    fn a_four_mib_body_splits_under_the_frame_limit_and_sequences_advance() {
        let body = vec![b'a'; MAX_FRAME_BYTES];
        let mut chunker = Chunker::new();
        let mut reassembler = Reassembler::new();
        for round in 0..3 {
            let frames = frames(&mut chunker, &body);
            assert_eq!(frames.len(), 3, "4 MiB plus metadata is three chunks");
            assert!(
                frames.iter().all(|frame| frame.len() < MAX_FRAME_BYTES),
                "fits"
            );
            let mut whole = None;
            for frame in &frames {
                whole = reassembler.push(frame).expect("push");
            }
            let message = whole.expect("message");
            assert_eq!(message.body.len(), body.len(), "round {round}");
            let meta: serde_json::Value = message.decode().expect("json");
            assert_eq!(meta["type"], "t", "metadata");
        }
        // An empty body is one chunk.
        let frames = frames(&mut chunker, b"");
        assert_eq!(frames.len(), 1, "one chunk");
        let message = reassembler.push(&frames[0]).expect("push").expect("whole");
        assert!(message.body.is_empty(), "no body");
    }

    fn poisoned_after(frames: &[&[u8]]) -> CodecError {
        let mut reassembler = Reassembler::new();
        for (index, frame) in frames.iter().enumerate() {
            match reassembler.push(frame) {
                Ok(_) => {}
                Err(err) => {
                    assert_eq!(index, frames.len() - 1, "only the last frame fails: {err}");
                    assert!(
                        matches!(reassembler.push(frames[0]), Err(CodecError::Poisoned)),
                        "nothing is accepted after a failure"
                    );
                    return err;
                }
            }
        }
        panic!("no frame failed");
    }

    #[test]
    fn malformed_out_of_order_and_oversized_chunks_fail_closed() {
        let body = vec![7u8; MAX_CHUNK_PAYLOAD_BYTES * 2];
        let mut chunker = Chunker::new();
        let first = frames(&mut chunker, &body);
        let second = frames(&mut chunker, &body);
        assert_eq!(first.len(), 3, "three chunks");

        // Out of order within a message.
        assert!(matches!(
            poisoned_after(&[&first[0], &first[2]]),
            CodecError::Malformed(_)
        ));
        // A second message interleaved with one in flight.
        assert!(matches!(
            poisoned_after(&[&first[0], &second[0]]),
            CodecError::Malformed(_)
        ));
        // A message out of sequence (number 2 first).
        assert!(matches!(
            poisoned_after(&[&second[0]]),
            CodecError::Malformed(_)
        ));
        // A repeated chunk.
        assert!(matches!(
            poisoned_after(&[&first[0], &first[0]]),
            CodecError::Malformed(_)
        ));
        // A truncated header and a frame of another kind.
        assert!(matches!(
            poisoned_after(&[&first[0][..10]]),
            CodecError::Malformed(_)
        ));
        let mut other = first[0].clone();
        other[0] = 0x7b;
        assert!(matches!(
            poisoned_after(&[&other]),
            CodecError::Malformed(_)
        ));
        // A chunk cut short or padded.
        let short = &first[0][..first[0].len() - 1];
        assert!(matches!(poisoned_after(&[short]), CodecError::Malformed(_)));
        // An oversized chunk payload.
        let mut big = first[0].clone();
        big.extend_from_slice(&[0; 16]);
        assert!(matches!(
            poisoned_after(&[&big]),
            CodecError::TooLarge { .. }
        ));
        // A declared length past the 96 MiB cap.
        let mut huge = first[0].clone();
        huge[17..25].copy_from_slice(&((MAX_MESSAGE_BYTES as u64) + 1).to_le_bytes());
        assert!(matches!(
            poisoned_after(&[&huge]),
            CodecError::TooLarge { .. }
        ));
        // A count that does not match the length.
        let mut count = first[0].clone();
        count[13..17].copy_from_slice(&9u32.to_le_bytes());
        assert!(matches!(
            poisoned_after(&[&count]),
            CodecError::Malformed(_)
        ));
        // A metadata length past the end of the message.
        let mut lying = Chunker::new()
            .encode(&serde_json::json!({}), b"")
            .expect("encode")
            .next()
            .expect("frame");
        lying[CHUNK_HEADER_BYTES..CHUNK_HEADER_BYTES + 4].copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            poisoned_after(&[&lying]),
            CodecError::Malformed(_)
        ));
    }

    #[test]
    fn the_encoder_refuses_a_message_past_the_cap() {
        let body = vec![0u8; MAX_MESSAGE_BYTES];
        assert!(matches!(
            Chunker::new().encode(&serde_json::json!({}), &body),
            Err(CodecError::TooLarge { .. })
        ));
    }

    #[test]
    fn preamble_frames_are_bounded() {
        let big = "x".repeat(MAX_PREAMBLE_BYTES + 1);
        assert!(matches!(
            encode_preamble(&big),
            Err(CodecError::TooLarge { .. })
        ));
        assert!(matches!(
            decode_preamble::<String>(big.as_bytes()),
            Err(CodecError::TooLarge { .. })
        ));
        let hello = crate::Preamble::Hello(crate::Hello::new("dev"));
        let bytes = encode_preamble(&hello).expect("encode");
        assert_eq!(
            decode_preamble::<crate::Preamble>(&bytes).expect("decode"),
            hello,
            "round trip"
        );
    }
}
