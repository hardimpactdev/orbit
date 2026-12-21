//! Which Chromium profile a view's page runs in.
//!
//! Browser tabs and the app's own embedded pages (chat documents, video, Files previews) share
//! CEF's global profile, which Chromium keeps in the root's `browser/` folder as it always has, so
//! their logins carry across tabs and restarts. Each web panel gets a profile of its own, keyed by
//! its panel id: its cookies, storage and cache are invisible to other panels and to Browser
//! tabs, and Chromium never puts its page in their processes. Every host of one panel id shares
//! that panel's profile, and it persists across restarts. An ephemeral profile belongs to one
//! page alone: Chromium keeps it in memory, nothing of it reaches disk, and it ends when its
//! owner closes it ([`crate::WebRuntime::close_profile`]).

use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};

/// How every web panel's profile folder name starts. Chromium makes a disk profile only in a
/// direct child of its profile root; anywhere deeper it silently keeps the profile in memory.
pub const PANEL_PROFILE_PREFIX: &str = "panel-";

/// Hex digits of the panel id's hash in its profile folder's name (128 bits).
const PANEL_DIR_HEX_LEN: usize = 32;

/// The profile a [`crate::BrowserView`] runs its page in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BrowserProfile {
    /// The one profile all Browser tabs share. The app's own embedded pages use it too. No web
    /// panel ever does.
    Shared,
    /// A web panel's own profile, by panel id. Every host of that id shares it.
    Panel(String),
    /// A memory-only profile of one page's own, by an id its owner keeps unique while the
    /// profile lives. No other page sees its cookies, storage or cache, it never touches disk, and
    /// [`crate::WebRuntime::close_profile`] ends it.
    Ephemeral(u64),
}

impl BrowserProfile {
    /// The profile of the web panel with id `panel_id`.
    #[must_use]
    pub fn panel(panel_id: impl Into<String>) -> Self {
        Self::Panel(panel_id.into())
    }
}

/// Whether views can be made in a profile yet ([`crate::WebRuntime::open_profile`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileStatus {
    /// Views can be made in it now.
    Ready,
    /// Chromium is still loading it from disk; ask again shortly.
    Opening,
}

/// The folder of `panel_id`'s profile: a direct child of the Chromium profile `root` named
/// [`PANEL_PROFILE_PREFIX`] and a hash of the id, so any id makes a safe, fixed name.
#[must_use]
pub fn panel_profile_dir(root: &Path, panel_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(b"conn-web panel profile v1\0");
    hasher.update(panel_id.as_bytes());
    let digest = hasher.finalize();
    let mut name = String::with_capacity(PANEL_PROFILE_PREFIX.len() + PANEL_DIR_HEX_LEN);
    name.push_str(PANEL_PROFILE_PREFIX);
    for byte in digest.iter().take(PANEL_DIR_HEX_LEN / 2) {
        name.push_str(&format!("{byte:02x}"));
    }
    root.join(name)
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// Creates `dir` for a panel profile, or says why it cannot be used.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn prepare_panel_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    let metadata = std::fs::metadata(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(format!("{} is not a folder", dir.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_profile_dirs_are_fixed_distinct_children_of_the_root() {
        let root = Path::new("/profiles/root");
        let tasks = panel_profile_dir(root, "orbit-tasks");
        assert_eq!(
            tasks,
            panel_profile_dir(root, "orbit-tasks"),
            "deterministic"
        );
        assert_ne!(
            tasks,
            panel_profile_dir(root, "api"),
            "one folder per panel id"
        );
        assert_eq!(tasks.parent(), Some(root), "Chromium needs a direct child");
        let name = tasks
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let hash = name.strip_prefix(PANEL_PROFILE_PREFIX).unwrap_or_default();
        assert_eq!(hash.len(), PANEL_DIR_HEX_LEN, "{name}");
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
        // An id with path syntax still names one folder, never the Browser profile's.
        for odd in ["../Default", "Default", ""] {
            let dir = panel_profile_dir(root, odd);
            assert_eq!(dir.parent(), Some(root));
            assert_ne!(dir, root.join("Default"));
        }
    }

    #[test]
    fn a_file_in_a_panel_profiles_place_is_refused() {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = panel_profile_dir(temp.path(), "blocked");
        assert!(prepare_panel_dir(&dir).is_ok(), "creates the folder");
        std::fs::remove_dir(&dir).expect("remove");
        std::fs::write(&dir, b"not a folder").expect("block");
        assert!(prepare_panel_dir(&dir).is_err());
    }
}
