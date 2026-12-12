//! The host folder one bundle transfer works in.
//!
//! `vmpal cp` runs as the `primary_user`, while the agent runs as root, so the folder and the bundle in it belong to that
//! user. The folder is removed with everything in it when the value drops, on success and on every failure.

use std::os::unix::fs::chown;
use std::path::{Path, PathBuf};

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
        let dir = tempfile::Builder::new()
            .prefix("orbit-bundle-")
            .tempdir()
            .map_err(|e| format!("cannot make a scratch folder: {e}"))?;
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
}
