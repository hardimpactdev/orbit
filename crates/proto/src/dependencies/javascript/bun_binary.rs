//! Bun's little-endian binary lockfile, versions 2 and 3. See Bun v1.1.45's
//! install/lockfile.zig (Package.Serializer and Buffers) and Bun v1.4.0's
//! install/resolution.rs and semver/Version.rs.
//! Read only the package name and resolution columns and the backing string buffer.

use crate::dependencies::Entry;

const HEADER: &[u8] = b"#!/usr/bin/env bun\nbun-lockfile-format-v0\n";
const STRING_BYTES: usize = 8;
const NPM_RESOLUTION: u8 = 2;

pub(in crate::dependencies) fn parse(bytes: &[u8]) -> Option<Vec<Entry>> {
    let metadata = bytes.strip_prefix(HEADER)?;
    let (resolution_bytes, number_bytes, tag_at) = match word(metadata, 0)? {
        2 => (64, 4, 32),
        3 => (72, 8, 40),
        _ => return None,
    };

    // The version and 32-byte hash precede six u64 values. The last two
    // are absolute offsets for the package column data.
    let bytes = bytes.get(..offset(metadata, 36)?)?;
    let count = offset(metadata, 44)?;
    let fields = offset(metadata, 60)?;
    let start = offset(metadata, 68)?;
    let end = offset(metadata, 76)?;
    if offset(metadata, 52)? != 8
        || !matches!(fields, 7 | 8)
        || start < HEADER.len() + 84
        || count > bytes.len() / resolution_bytes
    {
        return None;
    }
    let columns = bytes.get(start..end)?;
    let names = columns.get(..count * STRING_BYTES)?;
    // An eight-byte name hash column lies between names and resolutions.
    let resolutions = columns.get(count * 16..count * (16 + resolution_bytes))?;

    // Each backing buffer starts with absolute begin/end offsets.
    let mut next = end;
    let mut strings = &[][..];
    for _ in 0..6 {
        let start = offset(bytes, next)?;
        let end = offset(bytes, next.checked_add(8)?)?;
        if start < next.checked_add(16)? {
            return None;
        }
        strings = bytes.get(start..end)?;
        next = end;
    }
    if offset(bytes, next)? != 0 {
        return None;
    }

    let mut packages = Vec::new();
    for (name, resolution) in names
        .as_chunks::<STRING_BYTES>()
        .0
        .iter()
        .zip(resolutions.chunks_exact(resolution_bytes))
    {
        if resolution[0] != NPM_RESOLUTION {
            continue;
        }
        let name = string(name, strings)?;
        // The VersionedURL contains an eight-byte tarball URL pointer, followed by
        // major/minor/patch, padding and the prerelease and build external strings.
        let component = |index: usize| {
            let at = 16 + index * number_bytes;
            if number_bytes == 4 {
                word(resolution, at).map(u64::from)
            } else {
                long(resolution, at)
            }
        };
        let mut version = format!("{}.{}.{}", component(0)?, component(1)?, component(2)?);
        let prerelease = string(&resolution[tag_at..tag_at + STRING_BYTES], strings)?;
        let build = string(
            &resolution[tag_at + 16..tag_at + 16 + STRING_BYTES],
            strings,
        )?;
        if prerelease.len() + build.len() > 256 {
            return None;
        }
        if !prerelease.is_empty() {
            version.push('-');
            version.push_str(prerelease);
        }
        if !build.is_empty() {
            version.push('+');
            version.push_str(build);
        }
        // An address that is too long to read is as good as none.
        let url = string(&resolution[8..8 + STRING_BYTES], strings);
        packages.push(Entry {
            package: super::package(name, &version)?,
            public: super::public(url),
        });
    }
    Some(packages)
}

fn string<'a>(field: &'a [u8], strings: &'a [u8]) -> Option<&'a str> {
    let bytes = if field[7] & 0x80 == 0 {
        field.split(|byte| *byte == 0).next()?
    } else {
        let start = usize::try_from(word(field, 0)?).ok()?;
        let length = usize::try_from(word(field, 4)? & 0x7fff_ffff).ok()?;
        strings.get(start..start.checked_add(length)?)?
    };
    if bytes.len() > 256 {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..)?.get(..4)?.try_into().ok()?,
    ))
}

fn long(bytes: &[u8], at: usize) -> Option<u64> {
    let bytes = bytes.get(at..)?.get(..8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn offset(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(long(bytes, at)?).ok()
}
