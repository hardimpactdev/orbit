//! Screenshots of a delivery's UI, from a node's out-bucket to the bytes the Hub may keep.
//!
//! [`take`] moves one through the verified transfer ([`take_verified_node_object`]): the size and SHA-256 the node
//! reported must hold, and the object leaves the bucket either way. [`clean`] then reads it as a PNG, unpacks every
//! pixel once and keeps only the chunks that draw it. Text, EXIF, profile and unknown chunks can carry a path, a URL or a
//! credential from the machine that made the image, so none of them is ever stored or served.
//!
//! A right size, digest and chunk checksum only prove that the bytes arrived as they were written. An image counts once
//! its pixel data unpacks to exactly the rows its header promises, within [`MAX_RAW`].

use std::io::Read;

use flate2::read::ZlibDecoder;
use orbit_proto::preview::{CapturedImage, MAX_IMAGE_BYTES};

use super::{Expected, TakeVerifiedError, take_verified_node_object};
use crate::AppState;

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The most pixels of a side, so a viewer never unpacks an absurd image.
const MAX_SIDE: u32 = 16_384;
/// The most unpacked bytes of an image: a 2880 by 20000 pixel page in RGBA fits. They are read row by row, never held.
const MAX_RAW: u64 = 256 * 1024 * 1024;
/// The chunks that draw a still image, beside its mandatory ones and its palette.
const DRAWING: [&[u8]; 5] = [b"tRNS", b"gAMA", b"cHRM", b"sRGB", b"sBIT"];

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
    // Unpacking a large screenshot takes a moment of processor time.
    tokio::task::spawn_blocking(move || clean(&raw))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| TakeVerifiedError::Refused("the object is not one whole PNG".into()))
}

/// What a PNG's header says about its pixels.
#[derive(Debug, Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    bits_per_pixel: u32,
    interlaced: bool,
    color: u8,
}

impl Header {
    fn read(data: &[u8]) -> Option<Self> {
        let &[
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            depth,
            color,
            0,
            0,
            interlace @ (0 | 1),
        ] = data
        else {
            return None;
        };
        let channels = match (color, depth) {
            (0, 1 | 2 | 4 | 8 | 16) | (3, 1 | 2 | 4 | 8) => 1,
            (2, 8 | 16) => 3,
            (4, 8 | 16) => 2,
            (6, 8 | 16) => 4,
            _ => return None,
        };
        let sides = [[a, b, c, d], [e, f, g, h]].map(u32::from_be_bytes);
        let [width, height] = sides;
        sides
            .iter()
            .all(|side| (1..=MAX_SIDE).contains(side))
            .then_some(Self {
                width,
                height,
                bits_per_pixel: channels * u32::from(depth),
                interlaced: interlace == 1,
                color,
            })
    }

    /// The rows of each pass and the bytes of one, its filter byte included.
    fn passes(self) -> Vec<(u32, usize)> {
        /// Where each Adam7 pass starts and how far it steps: x, y, then x and y again.
        const ADAM7: [[u32; 4]; 7] = [
            [0, 0, 8, 8],
            [4, 0, 8, 8],
            [0, 4, 4, 8],
            [2, 0, 4, 4],
            [0, 2, 2, 4],
            [1, 0, 2, 2],
            [0, 1, 1, 2],
        ];
        let sizes = if self.interlaced {
            ADAM7
                .iter()
                .map(|[x, y, right, down]| {
                    (
                        self.width.saturating_sub(*x).div_ceil(*right),
                        self.height.saturating_sub(*y).div_ceil(*down),
                    )
                })
                .collect()
        } else {
            vec![(self.width, self.height)]
        };
        sizes
            .into_iter()
            .filter(|(width, height)| *width > 0 && *height > 0)
            .filter_map(|(width, height)| {
                let bytes = (u64::from(width) * u64::from(self.bits_per_pixel)).div_ceil(8) + 1;
                Some((height, usize::try_from(bytes).ok()?))
            })
            .collect()
    }

    /// Whether the compressed `pixels` unpack to exactly this image, each row with a filter PNG knows.
    fn draws(self, pixels: &[u8]) -> bool {
        let passes = self.passes();
        let raw: u64 = passes
            .iter()
            .map(|(rows, bytes)| u64::from(*rows) * *bytes as u64)
            .sum();
        if raw > MAX_RAW {
            return false;
        }
        let mut unpacked = ZlibDecoder::new(pixels);
        let mut row = Vec::new();
        for (rows, bytes) in passes {
            row.resize(bytes, 0);
            for _ in 0..rows {
                if unpacked.read_exact(&mut row).is_err()
                    || row.first().is_none_or(|filter| *filter > 4)
                {
                    return false;
                }
            }
        }
        // The stream ends here, and its own checksum holds.
        matches!(unpacked.read(&mut [0]), Ok(0))
    }
}

/// `raw` as a PNG with its drawing chunks only, or `None` when a viewer could not draw it whole.
pub fn clean(raw: &[u8]) -> Option<Png> {
    let mut rest = raw.strip_prefix(SIGNATURE)?;
    let mut bytes = SIGNATURE.to_vec();
    let mut header: Option<Header> = None;
    let mut palette = false;
    let mut pixels: Vec<u8> = Vec::new();
    let mut previous: [u8; 4] = [0; 4];
    loop {
        let length = usize::try_from(u32::from_be_bytes(*rest.first_chunk::<4>()?)).ok()?;
        let end = length.checked_add(12)?;
        let chunk = rest.get(..end)?;
        let (kind, data) = chunk.get(4..end - 4)?.split_first_chunk::<4>()?;
        let checksum = u32::from_be_bytes(*chunk.last_chunk::<4>()?);
        if crc32(chunk.get(4..end - 4)?) != checksum {
            return None;
        }
        rest = rest.get(end..)?;
        let before = std::mem::replace(&mut previous, *kind);
        match (kind, header) {
            (b"IHDR", None) => header = Some(Header::read(data)?),
            // The header comes first, and once.
            (b"IHDR", _) | (_, None) => return None,
            (b"PLTE", Some(header)) => {
                let entries = data.len() / 3;
                if palette
                    || !pixels.is_empty()
                    || !data.len().is_multiple_of(3)
                    || !(1..=256).contains(&entries)
                    || matches!(header.color, 0 | 4)
                {
                    return None;
                }
                palette = true;
            }
            (b"IDAT", _) => {
                // The pixels are one stream, in chunks next to each other.
                if !pixels.is_empty() && before != *b"IDAT" {
                    return None;
                }
                pixels.extend_from_slice(data);
            }
            (b"IEND", Some(header)) => {
                // Bytes after the end are no part of the image.
                if !data.is_empty()
                    || !rest.is_empty()
                    || (header.color == 3 && !palette)
                    || !header.draws(&pixels)
                {
                    return None;
                }
                bytes.extend_from_slice(chunk);
                return Some(Png {
                    bytes,
                    width: header.width,
                    height: header.height,
                });
            }
            (kind, _) if DRAWING.contains(&kind.as_slice()) => {}
            // A critical chunk this reader does not know: the image cannot be drawn without it.
            (kind, _) if kind[0].is_ascii_uppercase() => return None,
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

/// The compressed pixels of [`pixel`]: one stored deflate block with a filter byte and a grey pixel.
#[cfg(any(test, feature = "test-fixtures"))]
pub const PIXELS: [u8; 13] = [
    0x78, 0x01, 0x01, 2, 0, 0xFD, 0xFF, 0, 0x7F, 0x00, 0x81, 0x00, 0x80,
];

/// A drawable 1 by 1 PNG with `extra` chunks before its pixels.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn pixel(extra: &[u8]) -> Vec<u8> {
    image([0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0], extra, &PIXELS)
}

/// A PNG of these parts, each chunk with a right checksum whatever it holds.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn image(header: [u8; 13], extra: &[u8], pixels: &[u8]) -> Vec<u8> {
    [
        SIGNATURE,
        &chunk(b"IHDR", &header),
        extra,
        &chunk(b"IDAT", pixels),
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
    fn packed(raw: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(raw).unwrap();
        encoder.finish().unwrap()
    }

    /// Every chunk below has a right checksum: only unpacking the pixels tells that nobody can see the image.
    #[test]
    fn pixels_that_do_not_unpack_to_the_whole_image_are_refused() {
        let one = [0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0];
        assert!(clean(&image(one, &[], &PIXELS)).is_some());
        for end in 0..PIXELS.len() {
            assert_eq!(
                clean(&image(one, &[], &PIXELS[..end])),
                None,
                "cut at {end}"
            );
        }
        let mut wrong_sum = PIXELS;
        wrong_sum[12] ^= 1;
        for pixels in [
            wrong_sum.to_vec(),
            b"no zlib stream".to_vec(),
            // A row too few, a byte too many, and a filter that does not exist.
            packed(&[0]),
            packed(&[0, 1, 2]),
            packed(&[5, 1]),
        ] {
            assert_eq!(clean(&image(one, &[], &pixels)), None);
        }
        // A small file that unpacks to more than any screenshot stops at its header.
        let side = MAX_SIDE.to_be_bytes();
        let mut bomb = [0; 13];
        bomb[..4].copy_from_slice(&side);
        bomb[4..8].copy_from_slice(&side);
        (bomb[8], bomb[9]) = (16, 6);
        assert_eq!(clean(&image(bomb, &[], &packed(&[0; 64]))), None);
        // A palette image without its palette, and pixels split by another chunk.
        let indexed = [0, 0, 0, 1, 0, 0, 0, 1, 8, 3, 0, 0, 0];
        let palette = chunk(b"PLTE", &[1, 2, 3]);
        assert!(clean(&image(indexed, &palette, &PIXELS)).is_some());
        assert_eq!(clean(&image(indexed, &[], &PIXELS)), None);
        let split = [chunk(b"IDAT", &PIXELS[..4]), chunk(b"tEXt", b"x")].concat();
        assert_eq!(clean(&image(one, &split, &PIXELS[4..])), None);
    }

    #[test]
    fn screenshots_of_every_usual_layout_stay_viewable() {
        // 3 by 5 pixels in RGBA: 5 rows of a filter byte and 12 bytes.
        let rgba = [0, 0, 0, 3, 0, 0, 0, 5, 8, 6, 0, 0, 0];
        let raw: Vec<u8> = (0..5)
            .flat_map(|row| [&[row], [200; 12].as_slice()].concat())
            .collect();
        let pixels = packed(&raw);
        let kept = clean(&image(rgba, &[], &pixels)).unwrap();
        assert_eq!((kept.width, kept.height), (3, 5));
        // The same pixels in two chunks.
        let split = chunk(b"IDAT", &pixels[..7]);
        assert!(clean(&image(rgba, &split, &pixels[7..])).is_some());
        // Interlaced: passes of 1x1, none, 1x1, 1x2, 2x1, 1x3 and 3x2 pixels.
        let mut interlaced = rgba;
        interlaced[12] = 1;
        let rows = [(1, 1), (1, 1), (2, 1), (1, 2), (3, 1), (2, 3)];
        let raw: Vec<u8> = rows
            .iter()
            .flat_map(|(rows, width)| vec![0; rows * (width * 4 + 1)])
            .collect();
        assert!(clean(&image(interlaced, &[], &packed(&raw))).is_some());
        assert_eq!(clean(&image(interlaced, &[], &pixels)), None);
    }
}
