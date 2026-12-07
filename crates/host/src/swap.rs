//! One whole file written so that it can be put back: the caller checks the new file in place and undoes the write when a
//! check fails. The order of `config.apply` in the old agent (write, validate, load, restore), for a caller that owns its
//! checks.

use std::io;
use std::path::{Path, PathBuf};

use crate::{fs, Ids};

/// A file this run replaced, with what it held before.
#[derive(Debug)]
pub struct Swap {
    dest: PathBuf,
    previous: Option<(Vec<u8>, Ids)>,
}

/// Writes `content` to `dest` as a plain file with the owner and mode, through a file beside it moved in place. Answers
/// `None` when `dest` already holds exactly that content, owner and mode, and the [`Swap`] to undo otherwise.
///
/// # Errors
///
/// An I/O error when `dest` is not a plain file (a link or a folder included) or the write fails; nothing changed then.
pub fn swap_file(
    dest: &Path,
    content: &[u8],
    uid: u32,
    gid: u32,
    mode: u32,
) -> io::Result<Option<Swap>> {
    let ids = Ids { uid, gid, mode };
    let previous = fs::read(dest)?;
    if previous
        .as_ref()
        .is_some_and(|(bytes, held)| bytes == content && *held == ids)
    {
        return Ok(None);
    }
    fs::replace(dest, content, ids)?;
    Ok(Some(Swap {
        dest: dest.to_path_buf(),
        previous,
    }))
}

impl Swap {
    /// Puts back the bytes, owner and mode the file held before, or removes it when there was none.
    ///
    /// # Errors
    ///
    /// An I/O error when the old file cannot be written back or the new one removed.
    pub fn undo(self) -> io::Result<()> {
        match &self.previous {
            Some((bytes, ids)) => fs::replace(&self.dest, bytes, *ids),
            None => match std::fs::remove_file(&self.dest) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt as _;

    use super::*;

    fn me() -> (u32, u32) {
        (
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        )
    }

    #[test]
    fn swap_and_undo_put_back_bytes_owner_and_mode() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dest = dir.path().join("01-orbit.conf");
        let (uid, gid) = me();
        std::fs::write(&dest, b"old\n").expect("old file");
        std::fs::set_permissions(&dest, std::os::unix::fs::PermissionsExt::from_mode(0o604))
            .expect("mode");

        let swap = swap_file(&dest, b"new\n", uid, gid, 0o640)
            .expect("swap")
            .expect("a change");
        assert_eq!(std::fs::read(&dest).expect("read"), b"new\n");
        assert_eq!(
            std::fs::metadata(&dest).expect("meta").mode() & 0o7777,
            0o640
        );
        assert!(
            swap_file(&dest, b"new\n", uid, gid, 0o640)
                .expect("repeat")
                .is_none(),
            "a repeat changes nothing"
        );

        swap.undo().expect("undo");
        assert_eq!(std::fs::read(&dest).expect("read"), b"old\n");
        assert_eq!(
            std::fs::metadata(&dest).expect("meta").mode() & 0o7777,
            0o604
        );
    }

    #[test]
    fn undo_removes_a_file_that_was_not_there() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dest = dir.path().join("conf");
        let (uid, gid) = me();
        swap_file(&dest, b"x", uid, gid, 0o644)
            .expect("swap")
            .expect("a change")
            .undo()
            .expect("undo");
        assert!(!dest.exists(), "the new file is gone");
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("list").count(),
            0,
            "no scratch file stays"
        );
    }

    #[test]
    fn a_link_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("target");
        std::fs::write(&target, b"t").expect("target");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("link");
        let (uid, gid) = me();
        assert!(
            swap_file(&link, b"x", uid, gid, 0o644).is_err(),
            "a link is not a plain file"
        );
        assert_eq!(std::fs::read(&target).expect("read"), b"t");
    }
}
