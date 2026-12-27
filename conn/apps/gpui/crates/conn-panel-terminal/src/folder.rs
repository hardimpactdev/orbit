//! The check a local shell runs before it starts in a thread's bound folder.
//!
//! It mirrors the Conn Server's `directory::verify_folder` (`conn-engine/src/directory.rs`): the
//! stored path must be absolute and canonical, must still resolve to exactly that path (so a
//! moved folder, or a symlink swapped in for the folder or any folder above it, stops the
//! launch), must be a directory, and must be readable and enterable. Nothing here creates,
//! restores or replaces a folder, and nothing picks another directory instead.
//!
//! It is blocking filesystem I/O: the panel runs it on the background executor, immediately
//! before each new local PTY launch, and never for a shell on another machine.

use std::path::{Component, Path, PathBuf};

/// The refusal for a binding the thread record itself marks as unusable (an empty, relative or
/// non-canonical path, or a managed worktree beside the folder).
pub const INVALID_BINDING: &str = "This thread's folder binding is not valid. Conn will not start \
     its terminal anywhere else.";

/// Checks the bound folder `path` on this Mac and returns it as the shell's working directory.
pub fn verify_bound_folder(path: &str) -> Result<PathBuf, String> {
    if !is_canonical_absolute(path) {
        return Err(INVALID_BINDING.to_owned());
    }
    let gone = |why: &str| {
        Err(format!(
            "This thread's folder {path} {why}. Restore the folder at this path, then restart \
             the terminal; Conn will not recreate it or start the terminal anywhere else."
        ))
    };
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return gone("no longer exists"),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return gone("is not accessible");
        }
        Err(_) => return gone("cannot be resolved"),
    };
    let Some(canonical) = canonical.to_str() else {
        return gone("resolves to a path that is not valid UTF-8");
    };
    if canonical != path {
        return gone("now resolves to another path (moved, or replaced by a link)");
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return gone("is not a directory"),
        Err(_) => return gone("is not accessible"),
    }
    if std::fs::read_dir(path).is_err() {
        return gone("is not accessible");
    }
    // Listing needs read permission, entering needs search permission: a path through the
    // folder resolves only when the shell may enter it.
    if std::fs::metadata(Path::new(path).join(".")).is_err() {
        return gone("is not accessible");
    }
    Ok(PathBuf::from(path))
}

/// `path` is absolute and already normalized: no empty part, no `.` or `..`, no NUL.
fn is_canonical_absolute(path: &str) -> bool {
    if path.is_empty() || path.contains('\0') {
        return false;
    }
    let parsed = Path::new(path);
    if !parsed.is_absolute() {
        return false;
    }
    let mut rebuilt = PathBuf::new();
    for component in parsed.components() {
        match component {
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                rebuilt.push(component);
            }
            Component::CurDir | Component::ParentDir => return false,
        }
    }
    rebuilt.as_os_str() == parsed.as_os_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, canonical scratch directory under the system temp folder, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let base = std::fs::canonicalize(std::env::temp_dir()).expect("temp dir resolves");
            let dir = base.join(format!(
                "conn-terminal-folder-{}-{name}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }

        fn path(&self, rel: &str) -> String {
            self.0.join(rel).to_string_lossy().into_owned()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_bound_folder_that_is_there_is_the_shells_directory() {
        let scratch = Scratch::new("valid");
        let folder = scratch.path("notes");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(verify_bound_folder(&folder), Ok(PathBuf::from(&folder)));
    }

    #[test]
    fn a_missing_folder_is_refused_and_never_recreated() {
        let scratch = Scratch::new("missing");
        let folder = scratch.path("notes");
        let err = verify_bound_folder(&folder).unwrap_err();
        assert!(err.contains("no longer exists"), "{err}");
        assert!(!Path::new(&folder).exists(), "the check creates nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_or_ancestor_replaced_by_a_link_is_refused() {
        let scratch = Scratch::new("symlink");
        let real = scratch.path("real/notes");
        std::fs::create_dir_all(&real).unwrap();
        let parent = scratch.path("parent");
        let folder = scratch.path("parent/notes");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(verify_bound_folder(&folder).is_ok());

        // The ancestor is swapped for a link to another tree holding a folder of the same name.
        std::fs::remove_dir_all(&parent).unwrap();
        std::os::unix::fs::symlink(scratch.path("real"), &parent).unwrap();
        let err = verify_bound_folder(&folder).unwrap_err();
        assert!(err.contains("resolves to another path"), "{err}");

        // The folder itself swapped for a link.
        let own = scratch.path("own");
        std::os::unix::fs::symlink(&real, &own).unwrap();
        assert!(verify_bound_folder(&own).is_err());
    }

    #[test]
    fn a_file_or_malformed_path_is_refused() {
        let scratch = Scratch::new("file");
        let file = scratch.path("file.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(
            verify_bound_folder(&file)
                .unwrap_err()
                .contains("not a directory")
        );
        for malformed in ["", "notes", "/a/../b", "/a/./b", "/a\0b"] {
            assert_eq!(
                verify_bound_folder(malformed),
                Err(INVALID_BINDING.to_owned())
            );
        }
    }

    #[test]
    fn a_restored_folder_passes_again() {
        let scratch = Scratch::new("restore");
        let folder = scratch.path("notes");
        assert!(verify_bound_folder(&folder).is_err());
        std::fs::create_dir(&folder).unwrap();
        assert!(verify_bound_folder(&folder).is_ok());
    }
}
