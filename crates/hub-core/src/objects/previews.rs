//! Screenshots of a delivery's UI, from a node's out-bucket to the bytes the Hub may keep.
//!
//! [`take`] moves one through the verified transfer ([`take_verified_node_object`]): the size and SHA-256 the node
//! reported must hold, and the object leaves the bucket either way. [`clean`] then reads it as a PNG and keeps only the
//! chunks that draw it. Text, EXIF, profile and unknown chunks can carry a path, a URL or a credential from the machine
//! that made the image, so none of them is ever stored or served.

use orbit_proto::preview::{CapturedImage, MAX_IMAGE_BYTES};

use super::{Expected, TakeVerifiedError, take_verified_node_object};
use crate::AppState;

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The most pixels of a side, so a viewer never unpacks an absurd image.
const MAX_SIDE: u32 = 16_384;
/// The chunks that draw a still image, beside its mandatory ones.
const DRAWING: [&[u8]; 6] = [b"PLTE", b"tRNS", b"gAMA", b"cHRM", b"sRGB", b"sBIT"];

/// A whole PNG without metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Png {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Takes the image `image` from node `node`'s out-bucket.
pub async fn take(
    state: &AppState,
    node: &str,
    image: &CapturedImage,
) -> Result<Png, TakeVerifiedError> {
    let expected = Expected {
        bytes: image.bytes,
        sha256: &image.sha256,
    };
    let name = image.object.to_string();
    let raw = take_verified_node_object(state, node, &name, expected, MAX_IMAGE_BYTES).await?;
    clean(&raw).ok_or_else(|| TakeVerifiedError::Refused("the object is not one whole PNG".into()))
}

/// `raw` as a PNG with its drawing chunks only, or `None` when it is not one whole PNG with sound checksums.
pub fn clean(raw: &[u8]) -> Option<Png> {
    let mut rest = raw.strip_prefix(SIGNATURE)?;
    let mut bytes = SIGNATURE.to_vec();
    let mut size = None;
    let mut drawn = false;
    loop {
        let length = usize::try_from(u32::from_be_bytes(*rest.first_chunk::<4>()?)).ok()?;
        let end = length.checked_add(12)?;
        let chunk = rest.get(..end)?;
        let (kind, data) = chunk.get(4..end - 4)?.split_at_checked(4)?;
        let checksum = u32::from_be_bytes(*chunk.last_chunk::<4>()?);
        if crc32(chunk.get(4..end - 4)?) != checksum {
            return None;
        }
        rest = rest.get(end..)?;
        match (kind, size) {
            (b"IHDR", None) if data.len() == 13 => {
                let side = |at: usize| {
                    let side = u32::from_be_bytes(*data.get(at..)?.first_chunk::<4>()?);
                    (1..=MAX_SIDE).contains(&side).then_some(side)
                };
                size = Some((side(0)?, side(4)?));
            }
            // The header comes first, and once.
            (b"IHDR", _) | (_, None) => return None,
            (b"IDAT", _) => drawn |= !data.is_empty(),
            (b"IEND", Some((width, height))) => {
                // Bytes after the end are no part of the image.
                if !drawn || !data.is_empty() || !rest.is_empty() {
                    return None;
                }
                bytes.extend_from_slice(chunk);
                return Some(Png {
                    bytes,
                    width,
                    height,
                });
            }
            (kind, _) if DRAWING.contains(&kind) => {}
            // A critical chunk this reader does not know: the image cannot be drawn without it.
            (kind, _) if kind.first().is_some_and(u8::is_ascii_uppercase) => return None,
            _ => continue,
        }
        bytes.extend_from_slice(chunk);
    }
}

/// The checksum of a PNG chunk (ISO 3309).
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

/// A PNG chunk with its checksum.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let body = [kind.as_slice(), data].concat();
    let length = u32::try_from(data.len()).unwrap_or(u32::MAX);
    [
        &length.to_be_bytes()[..],
        &body,
        &crc32(&body).to_be_bytes(),
    ]
    .concat()
}

/// A drawable 1 by 1 PNG with `extra` chunks before its pixels.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn pixel(extra: &[u8]) -> Vec<u8> {
    let header = [0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0];
    // One stored deflate block with a filter byte and a grey pixel.
    let pixels = [
        0x78, 0x01, 0x01, 2, 0, 0xFD, 0xFF, 0, 0x7F, 0x00, 0x81, 0x00, 0x80,
    ];
    [
        SIGNATURE,
        &chunk(b"IHDR", &header),
        extra,
        &chunk(b"IDAT", &pixels),
        &chunk(b"IEND", &[]),
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_png_draws_the_same_and_carries_no_metadata() {
        let secret = b"Comment\0token=synthetic-secret";
        let metadata = [
            chunk(b"tEXt", secret),
            chunk(b"eXIf", secret),
            chunk(b"iCCP", secret),
            chunk(b"prVt", secret),
            chunk(b"gAMA", &[0, 0, 0xB1, 0x8F]),
        ]
        .concat();
        let kept = clean(&pixel(&metadata)).unwrap();
        assert_eq!((kept.width, kept.height), (1, 1));
        assert_eq!(kept.bytes, pixel(&chunk(b"gAMA", &[0, 0, 0xB1, 0x8F])));
        assert!(!kept.bytes.windows(6).any(|part| part == b"secret"));
        assert_eq!(clean(&kept.bytes).unwrap(), kept);
    }

    #[test]
    fn anything_but_one_whole_png_is_refused() {
        let whole = pixel(&[]);
        for end in 0..whole.len() {
            assert_eq!(clean(&whole[..end]), None, "cut at {end}");
        }
        let mut flipped = whole.clone();
        flipped[45] ^= 1;
        let trailing = [whole.as_slice(), b"token=synthetic-secret"].concat();
        let unknown = pixel(&chunk(b"XTRA", b"x"));
        let huge = [SIGNATURE, &u32::MAX.to_be_bytes(), b"IHDR"].concat();
        for bad in [
            flipped,
            trailing,
            unknown,
            huge,
            b"\xFF\xD8\xFF\xE0".to_vec(),
            pixel(&whole[8..33]),
        ] {
            assert_eq!(clean(&bad), None);
        }
    }
}
