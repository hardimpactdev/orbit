//! The PNG a Mac answers `device_screenshot` with.

/// The first complete PNG in `bytes`.
pub(crate) fn extract_png(bytes: &[u8]) -> Option<&[u8]> {
    const SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    let start = bytes.windows(8).position(|w| w == SIGNATURE)?;
    let mut chunk = start + 8;
    while chunk + 12 <= bytes.len() {
        let length = u32::from_be_bytes(bytes.get(chunk..chunk + 4)?.try_into().ok()?) as usize;
        let end = chunk.checked_add(12)?.checked_add(length)?;
        if end > bytes.len() {
            return None;
        }
        if bytes.get(chunk + 4..chunk + 8)? == b"IEND" {
            return bytes.get(start..end);
        }
        chunk = end;
    }
    None
}

/// Its width and height in pixels.
pub(crate) fn png_dimensions(png: &[u8]) -> (u32, u32) {
    let word = |at: usize| {
        png.get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_be_bytes)
    };
    if png.len() >= 24
        && word(0) == Some(0x8950_4e47)
        && word(4) == Some(0x0d0a_1a0a)
        && word(12) == Some(0x4948_4452)
    {
        (word(16).unwrap_or(0), word(20).unwrap_or(0))
    } else {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_png_between_warnings() {
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        png.extend([0, 0, 0, 0]);
        png.extend(b"IEND");
        png.extend([0, 0, 0, 0]);
        let mut bytes = b"warning\n".to_vec();
        bytes.extend(&png);
        bytes.extend(b"tail");
        assert_eq!(extract_png(&bytes), Some(png.as_slice()), "png");
    }
}
