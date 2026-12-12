//! The host folder one bundle transfer works in.
//!
//! `vmpal cp` runs as the `primary_user`, while the agent runs as root, so the folder and the bundle in it belong to that
//! user. The folder is removed with everything in it when the value drops, on success and on every failure.

use std::os::unix::fs::{PermissionsExt, chown};
use std::path::{Path, PathBuf};

/// Where scratch folders go. The default temporary folder of a root LaunchDaemon on macOS is `/var/folders/.../T`, mode
/// `0700 root:wheel`, which the `primary_user` cannot enter. `/private/tmp` is mode `1777`, so the user can reach its
/// own folder there. The folder itself stays `0700`, so only that user and root can read it.
#[cfg(target_os = "macos")]
const SCRATCH_PARENT: &str = "/private/tmp";
#[cfg(not(target_os = "macos"))]
const SCRATCH_PARENT: &str = "/tmp";

/// A private temporary folder, owned by `owner` when there is one.
#[derive(Debug)]
pub(crate) struct Scratch {
    dir: tempfile::TempDir,
    owner: Option<u32>,
}

impl Scratch {
    /// # Errors
    /// The folder could not be made or handed over.
    pub(crate) fn new(owner: Option<u32>) -> Result<Self, String> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("orbit-bundle-");
        let dir = builder
            .tempdir_in(SCRATCH_PARENT)
            .map_err(|e| format!("cannot make a scratch folder: {e}"))?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot make the scratch folder private: {e}"))?;
        let scratch = Self { dir, owner };
        scratch.share(scratch.dir.path())?;
        Ok(scratch)
    }

    /// The path of a file named `name` in the folder.
    pub(crate) fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Hands `path` to the owner, so the user that runs `vmpal cp` can read or write it. Nothing to do without one.
    ///
    /// # Errors
    /// The owner could not be set.
    pub(crate) fn share(&self, path: &Path) -> Result<(), String> {
        match self.owner {
            Some(uid) => chown(path, Some(uid), None)
                .map_err(|e| format!("cannot hand a scratch file to its user: {e}")),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn root(&self) -> &Path {
        self.dir.path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_and_its_files_go_when_the_scratch_drops() {
        let scratch = Scratch::new(None).expect("scratch");
        let root = scratch.root().to_path_buf();
        let file = scratch.file("a.bundle");
        std::fs::write(&file, b"x").expect("write");
        assert!(file.exists());
        drop(scratch);
        assert!(!root.exists());
    }

    #[test]
    fn the_folder_sits_in_a_world_traversable_parent() {
        let scratch = Scratch::new(None).expect("scratch");
        let parent = scratch.root().parent().expect("parent").to_path_buf();
        if cfg!(target_os = "macos") {
            assert_eq!(parent, Path::new("/private/tmp"));
        }
        assert!(!parent.starts_with("/var/folders"));
        let mode = std::fs::metadata(&parent)
            .expect("parent metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o001, 0o001, "parent must be world-traversable");
        let own = std::fs::metadata(scratch.root())
            .expect("folder metadata")
            .permissions()
            .mode();
        assert_eq!(own & 0o077, 0, "the folder itself stays private");
    }
}
