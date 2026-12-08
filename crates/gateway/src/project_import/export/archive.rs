//! Remove Incus host-side credentials while preserving the original guest archive entries.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    iter,
    ops::Range,
};

use anyhow::{Context, Result, ensure};

const TAR_BLOCK: u64 = 512;
const HOST_CREDENTIALS: &str = "backup/container/credentials";

pub(super) fn write(raw: &mut File, output: &mut File) -> Result<()> {
    let length = raw.metadata()?.len();
    ensure!(length > 0, "Incus exported an empty archive");
    raw.rewind()?;
    let skipped = credential_ranges(raw, length)?;

    // Keep every other entry byte for byte, including its extended headers, IDs, xattrs and links.
    let mut encoder = zstd::stream::Encoder::new(output, 0)?;
    let mut start = 0;
    for range in skipped.into_iter().chain(iter::once(length..length)) {
        raw.seek(SeekFrom::Start(start))?;
        let bytes = range.start - start;
        let written = io::copy(&mut (&mut *raw).take(bytes), &mut encoder)?;
        ensure!(written == bytes, "staging archive ended early");
        start = range.end;
    }
    encoder.finish()?;
    Ok(())
}

fn credential_ranges(raw: &mut File, length: u64) -> Result<Vec<Range<u64>>> {
    let mut archive = tar::Archive::new(BufReader::new(raw));
    let mut ranges: Vec<Range<u64>> = Vec::new();
    let mut start = 0;
    for entry in archive.entries_with_seek()? {
        let entry = entry?;
        let end = entry
            .size()
            .checked_next_multiple_of(TAR_BLOCK)
            .and_then(|size| entry.raw_file_position().checked_add(size))
            .context("invalid staging archive entry size")?;
        ensure!(
            start < end && end <= length,
            "invalid staging archive entry bounds"
        );
        if entry.path()?.starts_with(HOST_CREDENTIALS) {
            if let Some(last) = ranges.last_mut().filter(|last| last.end == start) {
                last.end = end;
            } else {
                ranges.push(start..end);
            }
        }
        // A preceding PAX header belongs to the same entry and is removed with it.
        start = end;
    }
    Ok(ranges)
}
