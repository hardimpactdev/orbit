//! PNG `IHDR`, JPEG `SOFn` and WebP `VP8 `/`VP8L`/`VP8X` readers: what format a screenshot's first bytes are and how
//! large the image is, read by hand so no image crate parses uploaded bytes. Each reader also names what the file's
//! last bytes must be, so the store can tell a truncated upload from a whole one.

use std::fmt;

/// A screenshot format the store accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Mime {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/webp")]
    Webp,
}

impl Mime {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// The file extension the store gives the format.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }

    /// A declared content type, without parameters or case. `image/jpg` is not a registered type and is refused.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let essence = value.split(';').next().unwrap_or("").trim();
        [Self::Png, Self::Jpeg, Self::Webp]
            .into_iter()
            .find(|mime| essence.eq_ignore_ascii_case(mime.as_str()))
    }
}

impl fmt::Display for Mime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a screenshot's last bytes must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trailer {
    /// A PNG ends with its empty `IEND` chunk.
    Iend,
    /// A JPEG ends with its `EOI` marker.
    Eoi,
    /// A WebP file is exactly as long as its `RIFF` header says.
    Length(u64),
}

/// The last 12 bytes of a PNG: the `IEND` chunk with its fixed CRC.
pub const IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];

impl Trailer {
    /// Whether a file of `len` bytes ending in `tail` (up to its last 12 bytes) is whole.
    #[must_use]
    pub fn holds(self, len: u64, tail: &[u8]) -> bool {
        match self {
            Self::Iend => tail.ends_with(&IEND),
            Self::Eoi => tail.ends_with(&[0xFF, 0xD9]),
            Self::Length(expected) => len == expected,
        }
    }
}

/// A recognized screenshot header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub mime: Mime,
    pub width: u32,
    pub height: u32,
    pub trailer: Trailer,
}

/// Why a prefix is not (yet) a screenshot header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniff {
    /// The prefix ends before the header does. Reading again can only get further once the prefix holds `need`
    /// bytes, and a JPEG scan picks up at `resume` (a marker's `0xFF`) instead of the start.
    NeedMore { need: usize, resume: usize },
    /// No PNG, JPEG or WebP signature.
    Unrecognized,
    /// The signature is `mime`'s, but the header is broken.
    Malformed(Mime, &'static str),
}

/// The format of `prefix` from its signature alone, once enough bytes are there to tell.
pub fn magic(prefix: &[u8]) -> Result<Mime, Sniff> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    let signatures: [(&[u8], Mime); 2] = [(PNG, Mime::Png), (&[0xFF, 0xD8, 0xFF], Mime::Jpeg)];
    for (signature, mime) in signatures {
        let n = prefix.len().min(signature.len());
        if prefix[..n] == signature[..n] {
            return if n == signature.len() {
                Ok(mime)
            } else {
                Err(more(signature.len(), 0))
            };
        }
    }
    let riff = prefix.len().min(4);
    if prefix[..riff] == b"RIFF"[..riff] {
        if prefix.len() < 12 {
            return Err(more(12, 0));
        }
        if &prefix[8..12] == b"WEBP" {
            return Ok(Mime::Webp);
        }
    }
    Err(Sniff::Unrecognized)
}

const fn more(need: usize, resume: usize) -> Sniff {
    Sniff::NeedMore { need, resume }
}

/// Reads the header at the start of `prefix`, from scratch.
pub fn sniff(prefix: &[u8]) -> Result<Header, Sniff> {
    sniff_from(prefix, 0)
}

fn sniff_from(prefix: &[u8], resume: usize) -> Result<Header, Sniff> {
    match magic(prefix)? {
        Mime::Png => png(prefix),
        Mime::Jpeg => jpeg(prefix, resume.max(2)),
        Mime::Webp => webp(prefix),
    }
}

/// Reads a header from a prefix that only grows, such as an upload's first bytes as they stream in. It reads again
/// only once the prefix holds the bytes the last read said it needs, and a JPEG scan continues where the last one
/// stopped, so the work stays linear in the prefix whatever the chunk sizes.
#[derive(Debug, Clone, Copy, Default)]
pub struct Reader {
    need: usize,
    resume: usize,
}

impl Reader {
    /// The header, once `prefix` (the last prefix with more bytes after it) holds it.
    pub fn read(&mut self, prefix: &[u8]) -> Result<Option<Header>, Sniff> {
        if prefix.len() < self.need {
            return Ok(None);
        }
        match sniff_from(prefix, self.resume) {
            Ok(header) => Ok(Some(header)),
            Err(Sniff::NeedMore { need, resume }) => {
                self.need = need;
                self.resume = resume;
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    /// How long the prefix must be before reading can get further.
    #[must_use]
    pub const fn need(&self) -> usize {
        self.need
    }
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le24(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], 0])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// CRC-32 (ISO 3309), as PNG chunks carry it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The signature, then `IHDR` as the first chunk: length 13, width, height, bit depth, color type, compression,
/// filter and interlace method, and its CRC.
fn png(b: &[u8]) -> Result<Header, Sniff> {
    let broken = |why| Err(Sniff::Malformed(Mime::Png, why));
    if b.len() < 33 {
        return Err(more(33, 0));
    }
    if be32(b, 8) != 13 || &b[12..16] != b"IHDR" {
        return broken("the first chunk is not a 13-byte IHDR");
    }
    if crc32(&b[12..29]) != be32(b, 29) {
        return broken("the IHDR CRC does not match");
    }
    let (width, height) = (be32(b, 16), be32(b, 20));
    // PNG limits each side to 2^31 - 1.
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return broken("the image has no valid width and height");
    }
    let (depth, color) = (b[24], b[25]);
    let valid_depth = match color {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    };
    if !valid_depth || b[26] != 0 || b[27] != 0 || b[28] > 1 {
        return broken("the IHDR fields are not a valid combination");
    }
    Ok(Header {
        mime: Mime::Png,
        width,
        height,
        trailer: Trailer::Iend,
    })
}

/// `SOI`, then marker segments up to the first start-of-frame (`SOF0`–`SOF15` but `DHT`, `JPG` and `DAC`), whose
/// precision, height, width and component count follow its length.
///
/// The scan starts at `start`, the `0xFF` of a marker an earlier scan of a shorter prefix stopped at. Every
/// [`Sniff::NeedMore`] names such a byte: the one before the marker code, or the last fill byte read.
fn jpeg(b: &[u8], start: usize) -> Result<Header, Sniff> {
    let broken = |why| Err(Sniff::Malformed(Mime::Jpeg, why));
    let mut at = start;
    loop {
        // A marker is one or more 0xFF fill bytes and a code.
        if at >= b.len() {
            return Err(more(at + 1, at));
        }
        if b[at] != 0xFF {
            return broken("a segment does not start with a marker");
        }
        while at < b.len() && b[at] == 0xFF {
            at += 1;
        }
        let Some(&code) = b.get(at) else {
            return Err(more(at + 1, at - 1));
        };
        at += 1;
        match code {
            // Standalone markers without a length.
            0x01 | 0xD0..=0xD7 => continue,
            0x00 | 0xD8 | 0xD9 | 0xDA => {
                return broken("the image data starts before a frame header");
            }
            _ => {}
        }
        // `at - 2` is the 0xFF just before the code.
        if at + 2 > b.len() {
            return Err(more(at + 2, at - 2));
        }
        let length = usize::from(be16(b, at));
        if length < 2 {
            return broken("a segment length is shorter than itself");
        }
        let is_frame = matches!(code, 0xC0..=0xCF) && !matches!(code, 0xC4 | 0xC8 | 0xCC);
        if is_frame {
            if length < 8 {
                return broken("the frame header is too short");
            }
            if at + 8 > b.len() {
                return Err(more(at + 8, at - 2));
            }
            let height = u32::from(be16(b, at + 3));
            let width = u32::from(be16(b, at + 5));
            let components = usize::from(b[at + 7]);
            // A height of 0 defers to a DNL marker after the scan, which the store cannot check up front.
            if width == 0 || height == 0 {
                return broken("the frame has no width and height");
            }
            if components == 0 || length != 8 + 3 * components {
                return broken("the frame header length does not match its components");
            }
            return Ok(Header {
                mime: Mime::Jpeg,
                width,
                height,
                trailer: Trailer::Eoi,
            });
        }
        at += length;
    }
}

/// `RIFF`, the file size, `WEBP`, then the first chunk: lossy `VP8 ` (key frame start code and 14-bit sizes),
/// lossless `VP8L` (signature byte, then 14-bit sizes minus one) or extended `VP8X` (24-bit canvas sizes minus one).
fn webp(b: &[u8]) -> Result<Header, Sniff> {
    let broken = |why| Err(Sniff::Malformed(Mime::Webp, why));
    if b.len() < 20 {
        return Err(more(20, 0));
    }
    let riff = le32(b, 4);
    let chunk = le32(b, 16);
    // The RIFF payload holds `WEBP` and at least the first chunk's header and data.
    if u64::from(riff) < 12 + u64::from(chunk) || riff % 2 == 1 {
        return broken("the RIFF size does not hold the first chunk");
    }
    let (width, height) = match &b[12..16] {
        b"VP8 " => {
            if b.len() < 30 {
                return Err(more(30, 0));
            }
            if chunk < 10 {
                return broken("the VP8 chunk is too short");
            }
            if b[20] & 1 != 0 || b[23..26] != [0x9D, 0x01, 0x2A] {
                return broken("the VP8 chunk does not start with a key frame");
            }
            (
                u32::from(u16::from_le_bytes([b[26], b[27]]) & 0x3FFF),
                u32::from(u16::from_le_bytes([b[28], b[29]]) & 0x3FFF),
            )
        }
        b"VP8L" => {
            if b.len() < 25 {
                return Err(more(25, 0));
            }
            if chunk < 5 || b[20] != 0x2F {
                return broken("the VP8L chunk has no lossless signature");
            }
            let bits = le32(b, 21);
            if bits >> 29 != 0 {
                return broken("the VP8L version is not 0");
            }
            ((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)
        }
        b"VP8X" => {
            if b.len() < 30 {
                return Err(more(30, 0));
            }
            if chunk != 10 {
                return broken("the VP8X chunk is not 10 bytes");
            }
            let (width, height) = (le24(b, 24) + 1, le24(b, 27) + 1);
            if u64::from(width) * u64::from(height) > u64::from(u32::MAX) {
                return broken("the VP8X canvas is larger than WebP allows");
            }
            (width, height)
        }
        _ => return broken("the first chunk is not VP8, VP8L or VP8X"),
    };
    if width == 0 || height == 0 {
        return broken("the image has no width and height");
    }
    Ok(Header {
        mime: Mime::Webp,
        width,
        height,
        trailer: Trailer::Length(u64::from(riff) + 8),
    })
}

/// Whole minimal files of each format, for tests here, in the store and of the API.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures {
    use super::{IEND, crc32};

    /// A PNG of `width` by `height` (8-bit RGBA). The image data is a placeholder: only the header and the trailer
    /// are read.
    pub fn png(width: u32, height: u32) -> Vec<u8> {
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        let idat = b"IDATxx";
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(idat);
        out.extend_from_slice(&crc32(idat).to_be_bytes());
        out.extend_from_slice(&IEND);
        out
    }

    /// A baseline JPEG of `width` by `height` behind an `APP0` segment, with three components.
    pub fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        out.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x12, 0x34]);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn riff(chunk: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        body.extend_from_slice(chunk);
        body.extend_from_slice(
            &u32::try_from(data.len())
                .expect("a fixture chunk fits in u32")
                .to_le_bytes(),
        );
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(
            &u32::try_from(body.len())
                .expect("a fixture file fits in u32")
                .to_le_bytes(),
        );
        out.extend_from_slice(&body);
        out
    }

    /// A lossy WebP of `width` by `height`.
    pub fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
        let mut data = vec![0x50, 0x01, 0x00, 0x9D, 0x01, 0x2A];
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&height.to_le_bytes());
        data.extend_from_slice(&[0; 4]);
        riff(b"VP8 ", &data)
    }

    /// A lossless WebP of `width` by `height`.
    pub fn webp_lossless(width: u32, height: u32) -> Vec<u8> {
        let bits = (width - 1) | ((height - 1) << 14);
        let mut data = vec![0x2F];
        data.extend_from_slice(&bits.to_le_bytes());
        data.extend_from_slice(&[0; 3]);
        riff(b"VP8L", &data)
    }

    /// An extended WebP with a `width` by `height` canvas.
    pub fn webp_extended(width: u32, height: u32) -> Vec<u8> {
        let mut data = vec![0; 4];
        data.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        data.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        riff(b"VP8X", &data)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{self, webp_extended, webp_lossless, webp_lossy};
    use super::*;

    fn read(bytes: &[u8]) -> (Mime, u32, u32) {
        let header = sniff(bytes).expect("a valid header");
        assert!(
            header
                .trailer
                .holds(bytes.len() as u64, &bytes[bytes.len().saturating_sub(12)..]),
            "the fixture is whole"
        );
        (header.mime, header.width, header.height)
    }

    #[test]
    fn each_format_reads_its_dimensions() {
        assert_eq!(read(&fixtures::png(1440, 900)), (Mime::Png, 1440, 900));
        assert_eq!(read(&fixtures::jpeg(1920, 1080)), (Mime::Jpeg, 1920, 1080));
        assert_eq!(read(&webp_lossy(800, 600)), (Mime::Webp, 800, 600));
        assert_eq!(read(&webp_lossless(16_384, 1)), (Mime::Webp, 16_384, 1));
        assert_eq!(read(&webp_extended(20_000, 3)), (Mime::Webp, 20_000, 3));
    }

    #[test]
    fn every_short_prefix_of_a_valid_header_needs_more() {
        for file in [
            fixtures::png(3, 4),
            fixtures::jpeg(3, 4),
            webp_lossy(3, 4),
            webp_lossless(3, 4),
            webp_extended(3, 4),
        ] {
            let full = sniff(&file).unwrap();
            let mut complete_at = None;
            for n in 0..file.len() {
                match sniff(&file[..n]) {
                    Err(Sniff::NeedMore { .. }) => {
                        assert!(complete_at.is_none(), "{n} after a header")
                    }
                    Ok(header) => {
                        assert_eq!(header, full);
                        complete_at.get_or_insert(n);
                    }
                    Err(other) => panic!("prefix {n} of {:?}: {other:?}", full.mime),
                }
            }
        }
    }

    /// Feeds `bytes` to a [`Reader`] one byte longer each time and answers the header and how many bytes the reads
    /// scanned: what each read that ran had between its resume point and the end of its prefix.
    fn read_bytewise(bytes: &[u8]) -> (Option<Header>, usize) {
        let mut reader = Reader::default();
        let mut scanned = 0;
        for n in 1..=bytes.len() {
            if n >= reader.need {
                scanned += n - reader.resume;
            }
            if let Some(header) = reader.read(&bytes[..n]).unwrap() {
                return (Some(header), scanned);
            }
        }
        (None, scanned)
    }

    #[test]
    fn a_reader_finds_what_a_whole_read_finds() {
        for file in [
            fixtures::png(3, 4),
            fixtures::jpeg(3, 4),
            webp_lossy(3, 4),
            webp_lossless(3, 4),
            webp_extended(3, 4),
        ] {
            assert_eq!(read_bytewise(&file).0, Some(sniff(&file).unwrap()));
        }
    }

    #[test]
    fn a_reader_scans_a_growing_jpeg_prefix_in_linear_work() {
        const LEN: usize = 1 << 20;
        let mut fill = vec![0xFF, 0xD8];
        fill.resize(LEN, 0xFF);
        let mut short_segments = vec![0xFF, 0xD8];
        while short_segments.len() < LEN {
            short_segments.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x02]);
        }
        let mut long_segments = vec![0xFF, 0xD8];
        while long_segments.len() < LEN {
            long_segments.extend_from_slice(&[0xFF, 0xE1, 0xFF, 0xFF]);
            long_segments.resize(long_segments.len() + 0xFFFD, 0);
        }
        let mut late_frame = long_segments[..LEN / 2].to_vec();
        late_frame.truncate(2 + (LEN / 2 - 2) / 0x10001 * 0x10001);
        late_frame.extend_from_slice(&fixtures::jpeg(7, 9)[20..]);

        for bytes in [&fill, &short_segments, &long_segments] {
            let (header, scanned) = read_bytewise(bytes);
            assert_eq!(header, None);
            // Re-reading every prefix from the start would scan about LEN^2 / 2 bytes.
            assert!(scanned <= 4 * bytes.len(), "{scanned} for {}", bytes.len());
        }
        let (header, scanned) = read_bytewise(&late_frame);
        assert_eq!(header.map(|h| (h.width, h.height)), Some((7, 9)));
        assert!(scanned <= 4 * late_frame.len());
    }

    #[test]
    fn broken_headers_are_malformed() {
        let mut bad_crc = fixtures::png(3, 4);
        bad_crc[20] ^= 1;
        let mut zero_png = fixtures::png(3, 4);
        zero_png[16..20].copy_from_slice(&0u32.to_be_bytes());
        let mut bad_depth = fixtures::png(3, 4);
        bad_depth[24] = 3;
        let mut zero_jpeg = fixtures::jpeg(3, 4);
        zero_jpeg[25..27].copy_from_slice(&[0, 0]);
        let mut scan_first = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02];
        scan_first.extend_from_slice(&[0xFF, 0xD9]);
        let mut short_segment = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x01];
        short_segment.extend_from_slice(&[0; 30]);
        let mut key_frame = webp_lossy(3, 4);
        key_frame[20] |= 1;
        let mut lossless = webp_lossless(3, 4);
        lossless[20] = 0x2E;
        let mut riff_small = webp_extended(3, 4);
        riff_small[4..8].copy_from_slice(&4u32.to_le_bytes());
        let mut unknown_chunk = webp_lossy(3, 4);
        unknown_chunk[12..16].copy_from_slice(b"ALPH");
        for (bytes, mime) in [
            (bad_crc, Mime::Png),
            (zero_png, Mime::Png),
            (bad_depth, Mime::Png),
            (zero_jpeg, Mime::Jpeg),
            (scan_first, Mime::Jpeg),
            (short_segment, Mime::Jpeg),
            (key_frame, Mime::Webp),
            (lossless, Mime::Webp),
            (riff_small, Mime::Webp),
            (unknown_chunk, Mime::Webp),
        ] {
            assert!(
                matches!(sniff(&bytes), Err(Sniff::Malformed(m, _)) if m == mime),
                "{mime}: {:?}",
                sniff(&bytes)
            );
        }
    }

    #[test]
    fn other_signatures_are_unrecognized() {
        for bytes in [
            b"GIF89a\x01\x00\x01\x00".as_slice(),
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            b"RIFF\x24\x00\x00\x00WAVEfmt ",
            b"\x89PNX\r\n\x1a\n",
        ] {
            assert_eq!(sniff(bytes), Err(Sniff::Unrecognized));
        }
    }

    #[test]
    fn truncated_files_fail_their_trailer() {
        for file in [fixtures::png(3, 4), fixtures::jpeg(3, 4), webp_lossy(3, 4)] {
            let header = sniff(&file).unwrap();
            let cut = &file[..file.len() - 1];
            assert!(
                !header
                    .trailer
                    .holds(cut.len() as u64, &cut[cut.len() - 12..]),
                "{:?}",
                header.mime
            );
        }
    }

    #[test]
    fn declared_types_parse_without_parameters_or_case() {
        assert_eq!(Mime::parse("image/PNG"), Some(Mime::Png));
        assert_eq!(Mime::parse("image/jpeg; q=1"), Some(Mime::Jpeg));
        assert_eq!(Mime::parse(" image/webp "), Some(Mime::Webp));
        assert_eq!(Mime::parse("image/jpg"), None);
        assert_eq!(Mime::parse("image/gif"), None);
    }
}
