//! Conn-owned daily append-only compressed cold pack store (`userdata/cold/YYYY-MM-DD.pack`).
//!
//! Stores large (`>= 8 KiB`) normalized tool outputs, diffs, and inputs outside SQLite so the hot
//! database stays small and resident in RAM while `orchestration.getTurnItem` can still hydrate
//! full outputs in `O(1)` via a single positioned `pread`.
//!
//! Frame layout (45-byte fixed header + payload):
//! ```text
//! [magic: "CPK1" (4B)]
//! [codec: 0=raw | 1=zlib (1B)]
//! [raw_len: u32 LE (4B)]
//! [comp_len: u32 LE (4B)]
//! [sha256: [u8; 32] (32B)  -- SHA-256 of uncompressed raw bytes]
//! [payload: comp_len bytes]
//! ```
//!
//! Retention is instant: `prune_older_than(cutoff_day)` and `enforce_max_bytes(cap)` simply
//! `unlink` whole daily `.pack` files — zero SQLite vacuum locks, zero 2× free-disk overhead,
//! and zero mutation of synced turn blobs. Torn tails fail magic/SHA-256 checks and degrade
//! cleanly to [`ColdReadOutcome::Expired`].

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use sha2::{Digest, Sha256};

use crate::tool_tiering::MAX_COLD_OUTPUT_BYTES;

/// Magic header tagging every frame in a `.pack` file.
const FRAME_MAGIC: &[u8; 4] = b"CPK1";
const CODEC_RAW: u8 = 0;
const CODEC_ZLIB: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 4 + 4 + 32;

/// Default total size cap across all daily pack files (1 GiB).
pub const DEFAULT_COLD_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// Environment variable overriding the cold pack size ceiling (`CONN_COLD_MAX_BYTES`).
pub const COLD_MAX_BYTES_ENV: &str = "CONN_COLD_MAX_BYTES";

/// Pointer to one compressed frame inside a daily pack file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdPackLoc {
    /// UTC date string (`"YYYY-MM-DD"`).
    pub pack_day: String,
    /// Byte offset of the 45-byte frame header within `cold/{pack_day}.pack`.
    pub offset: u64,
    /// Compressed payload length (excluding the 45-byte header).
    pub compressed_len: u32,
    /// Uncompressed payload length.
    pub raw_len: u32,
    /// Lowercase hex SHA-256 digest of the uncompressed raw bytes.
    pub sha256: String,
}

/// Outcome of reading a cold-stored tool field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColdReadOutcome {
    /// Full raw JSON bytes verified against SHA-256.
    Found(Vec<u8>),
    /// Daily pack file was unlinked (expired > retention window) or had a torn/corrupt tail.
    Expired,
}

/// Summary returned by [`ColdPackStore::prune_older_than`] and [`ColdPackStore::enforce_max_bytes`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColdPruneStats {
    pub files_removed: usize,
    pub bytes_freed: u64,
    pub removed_days: Vec<String>,
}

/// Daily append-only compressed pack store under `<base_dir>/cold/`.
#[derive(Debug)]
pub struct ColdPackStore {
    dir: PathBuf,
    append_lock: Mutex<()>,
}

impl ColdPackStore {
    /// Opens (creating if needed) a cold pack directory at `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)
            .map_err(|e| format!("cold_pack: create dir {}: {e}", dir.display()))?;
        Ok(Self {
            dir,
            append_lock: Mutex::new(()),
        })
    }

    /// Directory containing `YYYY-MM-DD.pack` files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Formats a UTC millisecond timestamp into `"YYYY-MM-DD"`.
    #[must_use]
    pub fn utc_day_from_ms(epoch_ms: i64) -> String {
        let secs = epoch_ms.div_euclid(1000);
        let Ok(ts) = jiff::Timestamp::from_second(secs) else {
            return "1970-01-01".to_owned();
        };
        let iso = ts.to_string();
        iso.get(..10).unwrap_or("1970-01-01").to_owned()
    }

    /// Reads the configured global byte cap from `CONN_COLD_MAX_BYTES` (default 1 GiB).
    #[must_use]
    pub fn configured_max_bytes() -> u64 {
        std::env::var(COLD_MAX_BYTES_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|&v| v >= 1024 * 1024)
            .unwrap_or(DEFAULT_COLD_MAX_BYTES)
    }

    fn pack_path(&self, day: &str) -> Result<PathBuf, String> {
        if !is_valid_day_slug(day) {
            return Err(format!("cold_pack: invalid pack day '{day}'"));
        }
        Ok(self.dir.join(format!("{day}.pack")))
    }

    /// Appends `raw_bytes` to `cold/{pack_day}.pack` and returns its immutable [`ColdPackLoc`].
    pub fn append(&self, pack_day: &str, raw_bytes: &[u8]) -> Result<ColdPackLoc, String> {
        if raw_bytes.len() > MAX_COLD_OUTPUT_BYTES {
            return Err(format!(
                "cold_pack: payload exceeds limit ({} > {MAX_COLD_OUTPUT_BYTES})",
                raw_bytes.len()
            ));
        }
        let path = self.pack_path(pack_day)?;
        let digest_bytes: [u8; 32] = Sha256::digest(raw_bytes).into();
        let sha256 = hex::encode(digest_bytes);

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(raw_bytes)
            .map_err(|e| format!("cold_pack: compress: {e}"))?;
        let compressed = encoder
            .finish()
            .map_err(|e| format!("cold_pack: finish compress: {e}"))?;

        let (codec, payload): (u8, &[u8]) = if compressed.len() < raw_bytes.len() {
            (CODEC_ZLIB, &compressed)
        } else {
            (CODEC_RAW, raw_bytes)
        };

        let raw_len =
            u32::try_from(raw_bytes.len()).map_err(|_| "cold_pack: raw_len overflow".to_owned())?;
        let comp_len =
            u32::try_from(payload.len()).map_err(|_| "cold_pack: comp_len overflow".to_owned())?;

        let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
        frame.extend_from_slice(FRAME_MAGIC);
        frame.push(codec);
        frame.extend_from_slice(&raw_len.to_le_bytes());
        frame.extend_from_slice(&comp_len.to_le_bytes());
        frame.extend_from_slice(&digest_bytes);
        frame.extend_from_slice(payload);

        let _guard = self
            .append_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("cold_pack: open {}: {e}", path.display()))?;
        let offset = file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("cold_pack: seek {}: {e}", path.display()))?;
        file.write_all(&frame)
            .map_err(|e| format!("cold_pack: write {}: {e}", path.display()))?;

        Ok(ColdPackLoc {
            pack_day: pack_day.to_owned(),
            offset,
            compressed_len: comp_len,
            raw_len,
            sha256,
        })
    }

    /// Performs an `O(1)` positioned read of `loc`, verifying magic, length bounds, and SHA-256.
    /// Returns [`ColdReadOutcome::Expired`] if the pack file has been unlinked or truncated.
    pub fn read(&self, loc: &ColdPackLoc) -> Result<ColdReadOutcome, String> {
        let Ok(path) = self.pack_path(&loc.pack_day) else {
            return Ok(ColdReadOutcome::Expired);
        };
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ColdReadOutcome::Expired);
            }
            Err(err) => return Err(format!("cold_pack: open {}: {err}", path.display())),
        };

        let mut header = [0u8; HEADER_LEN];
        if !read_exact_at(&file, loc.offset, &mut header)? {
            return Ok(ColdReadOutcome::Expired);
        }
        if &header[..4] != FRAME_MAGIC {
            return Ok(ColdReadOutcome::Expired);
        }
        let codec = header[4];
        let raw_len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
        let comp_len = u32::from_le_bytes([header[9], header[10], header[11], header[12]]) as usize;
        let stored_digest = &header[13..45];

        if raw_len > MAX_COLD_OUTPUT_BYTES
            || comp_len > MAX_COLD_OUTPUT_BYTES
            || raw_len != loc.raw_len as usize
            || comp_len != loc.compressed_len as usize
        {
            return Ok(ColdReadOutcome::Expired);
        }

        let mut payload = vec![0u8; comp_len];
        if !read_exact_at(
            &file,
            loc.offset.saturating_add(HEADER_LEN as u64),
            &mut payload,
        )? {
            return Ok(ColdReadOutcome::Expired);
        }

        let raw = match codec {
            CODEC_RAW => payload,
            CODEC_ZLIB => {
                let mut decoder = ZlibDecoder::new(payload.as_slice());
                let mut out = Vec::with_capacity(raw_len.min(MAX_COLD_OUTPUT_BYTES));
                let mut limited = decoder.by_ref().take((MAX_COLD_OUTPUT_BYTES as u64) + 1);
                if limited.read_to_end(&mut out).is_err() || out.len() != raw_len {
                    return Ok(ColdReadOutcome::Expired);
                }
                out
            }
            _ => return Ok(ColdReadOutcome::Expired),
        };

        let actual_digest: [u8; 32] = Sha256::digest(&raw).into();
        if actual_digest.as_slice() != stored_digest || hex::encode(actual_digest) != loc.sha256 {
            return Ok(ColdReadOutcome::Expired);
        }
        Ok(ColdReadOutcome::Found(raw))
    }

    /// Lists all `YYYY-MM-DD.pack` files sorted oldest-first as `(day, path, byte_size)`.
    pub fn list_packs(&self) -> Result<Vec<(String, PathBuf, u64)>, String> {
        let mut packs = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(packs),
            Err(err) => return Err(format!("cold_pack: read_dir {}: {err}", self.dir.display())),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(day) = file_name.strip_suffix(".pack") else {
                continue;
            };
            if !is_valid_day_slug(day) {
                continue;
            }
            let len = entry.metadata().map_or(0, |m| m.len());
            packs.push((day.to_owned(), path, len));
        }
        packs.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(packs)
    }

    /// Unlinks every daily pack strictly older than `cutoff_day` (`"YYYY-MM-DD"`).
    pub fn prune_older_than(&self, cutoff_day: &str) -> Result<ColdPruneStats, String> {
        if !is_valid_day_slug(cutoff_day) {
            return Err(format!("cold_pack: invalid cutoff_day '{cutoff_day}'"));
        }
        let mut stats = ColdPruneStats::default();
        for (day, path, len) in self.list_packs()? {
            if day.as_str() < cutoff_day && fs::remove_file(&path).is_ok() {
                stats.files_removed += 1;
                stats.bytes_freed = stats.bytes_freed.saturating_add(len);
                stats.removed_days.push(day);
            }
        }
        Ok(stats)
    }

    /// Unlinks the oldest daily pack files until total size across `cold/*.pack` is `<= max_bytes`.
    pub fn enforce_max_bytes(&self, max_bytes: u64) -> Result<ColdPruneStats, String> {
        let packs = self.list_packs()?;
        let mut total: u64 = packs.iter().map(|(_, _, len)| *len).sum();
        let mut stats = ColdPruneStats::default();
        if total <= max_bytes {
            return Ok(stats);
        }
        for (day, path, len) in packs {
            if total <= max_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
                stats.files_removed += 1;
                stats.bytes_freed = stats.bytes_freed.saturating_add(len);
                stats.removed_days.push(day);
            }
        }
        Ok(stats)
    }
}

fn is_valid_day_slug(day: &str) -> bool {
    let b = day.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<bool, String> {
    use std::os::unix::fs::FileExt;
    match file.read_exact_at(buf, offset) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(format!("cold_pack: pread: {err}")),
    }
}

#[cfg(not(unix))]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<bool, String> {
    let mut handle = file
        .try_clone()
        .map_err(|e| format!("cold_pack: clone handle: {e}"))?;
    handle
        .seek(SeekFrom::Start(offset))
        .map_err(|e| format!("cold_pack: seek: {e}"))?;
    match handle.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(format!("cold_pack: read: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_pread_roundtrip_and_day_unlink_expiry() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("conn-cold-pack-test-{}-{uniq}", std::process::id()));
        let store = ColdPackStore::open(&dir).expect("open cold pack");
        let payload = format!("{{\"output\":\"{}\"}}", "x".repeat(32_768)).into_bytes();

        let loc_old = store.append("2026-12-01", &payload).expect("append old");
        let loc_new = store.append("2026-12-17", &payload).expect("append new");
        assert!(
            (loc_old.compressed_len as usize) < payload.len() / 10,
            "repetitive payload must compress well"
        );
        assert_eq!(
            store.read(&loc_old).expect("read old"),
            ColdReadOutcome::Found(payload.clone())
        );

        let pruned = store.prune_older_than("2026-12-03").expect("prune");
        assert_eq!(pruned.files_removed, 1);
        assert_eq!(pruned.removed_days, vec!["2026-12-01"]);
        assert_eq!(
            store.read(&loc_old).expect("expired read"),
            ColdReadOutcome::Expired
        );
        assert_eq!(
            store.read(&loc_new).expect("new still readable"),
            ColdReadOutcome::Found(payload)
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
