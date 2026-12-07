//! Single-file publication: a candidate beside the live name that only this run creates, written, synced, renamed over
//! the live name, and the folder synced.
//!
//! Ported from the `Candidate` of `apps/agent/crates/host/src/caddy_publish.rs` (Orbit, `feat/gateway-rust-migration`).
//! The branch reserves one candidate name per live path and relies on its publication lock to clear a stale one. Here
//! every run takes its own name ([`crate::fs::scratch`]), so two writers never share a candidate even without a lock;
//! callers that must order their writes (a check of the live file, then the write) still hold their own lock.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use crate::fs::{scratch, Identity, NOFOLLOW};

/// Owner and mode of a published file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMode {
    /// User and group ids; `None` keeps the writer's own.
    pub owner: Option<(u32, u32)>,
    /// Permission bits, such as `0o640`.
    pub mode: u32,
}

/// A candidate this run created. Dropped before the rename, it removes itself, but only while its name still holds it.
struct Candidate {
    path: PathBuf,
    file: File,
}

impl Candidate {
    fn create(live: &Path, content: &[u8], mode: FileMode) -> io::Result<Self> {
        let (path, file) = scratch(live, "candidate", |path| {
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(NOFOLLOW)
                .open(path)
        })?;
        let mut candidate = Self { path, file };
        if let Some((uid, gid)) = mode.owner {
            fchown(&candidate.file, Some(uid), Some(gid))?;
        }
        candidate
            .file
            .set_permissions(fs::Permissions::from_mode(mode.mode))?;
        candidate.file.write_all(content)?;
        candidate.file.sync_all()?;
        Ok(candidate)
    }

    fn identity(&self) -> io::Result<Identity> {
        let meta = self.file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
}

impl Drop for Candidate {
    fn drop(&mut self) {
        if let (Ok(held), Ok(meta)) = (self.identity(), fs::symlink_metadata(&self.path)) {
            if (meta.dev(), meta.ino()) == held {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Replaces `live` whole with `content`, with the given owner and mode. A reader sees the old file or the new one, never
/// a part, and the new name survives a crash once this answers.
///
/// # Errors
///
/// The I/O error of the candidate's creation, write, sync or rename, or of the folder's sync. On an error before the
/// rename the live file is as it was and the candidate is gone.
pub fn file_publish(live: &Path, content: &[u8], mode: FileMode) -> io::Result<()> {
    let folder = live
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("the live path has no folder"))?;
    let candidate = Candidate::create(live, content, mode)?;
    fs::rename(&candidate.path, live)?;
    drop(candidate);
    File::open(folder)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own() -> FileMode {
        FileMode {
            owner: None,
            mode: 0o640,
        }
    }

    #[test]
    fn replaces_the_file_and_leaves_no_candidate() {
        let dir = tempfile::tempdir().expect("scratch");
        let live = dir.path().join("snapshot.json");
        fs::write(&live, b"old").expect("seed");
        file_publish(&live, b"new", own()).expect("publish");
        assert_eq!(fs::read(&live).expect("read"), b"new");
        assert_eq!(
            fs::metadata(&live).expect("meta").permissions().mode() & 0o7777,
            0o640
        );
        assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 1);
    }

    #[test]
    fn parallel_writers_never_publish_a_part() {
        let dir = tempfile::tempdir().expect("scratch");
        let live = dir.path().join("snapshot.json");
        let bodies: Vec<Vec<u8>> = (0..8u8).map(|n| vec![b'a' + n; 64 * 1024]).collect();
        std::thread::scope(|scope| {
            for body in &bodies {
                let live = &live;
                scope.spawn(move || {
                    for _ in 0..20 {
                        file_publish(live, body, own()).expect("publish");
                    }
                });
            }
        });
        let held = fs::read(&live).expect("read");
        assert!(bodies.contains(&held), "a whole body won");
        assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 1);
    }
}
