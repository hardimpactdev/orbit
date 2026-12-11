//! Single-file publication through [`orbit_atomic_file`]: a candidate beside the live name that only this run creates,
//! written, synced, renamed over the live name, and the folder synced. Every run takes its own candidate name, so two
//! writers never share one even without a lock; callers that must order their writes (a check of the live file, then
//! the write) still hold their own lock.

use std::io;
use std::path::Path;

/// Owner and mode of a published file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMode {
    /// User and group ids; `None` keeps the writer's own.
    pub owner: Option<(u32, u32)>,
    /// Permission bits, such as `0o640`.
    pub mode: u32,
}

/// Replaces `live` whole with `content`, with the given owner and mode. A reader sees the old file or the new one, never
/// a part, and the new name survives a crash once this answers.
///
/// # Errors
///
/// The I/O error of the candidate's creation, write, sync or rename, or of the folder's sync. On an error before the
/// rename the live file is as it was and the candidate is gone.
pub fn file_publish(live: &Path, content: &[u8], mode: FileMode) -> io::Result<()> {
    let publish = orbit_atomic_file::Publish::new(mode.mode);
    match mode.owner {
        Some((uid, gid)) => publish.owner(uid, gid),
        None => publish,
    }
    .write(live, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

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
