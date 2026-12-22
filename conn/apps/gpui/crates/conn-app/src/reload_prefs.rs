//! This device's choice to reload into an installed update by itself while idle
//! (`reload_prefs.json` beside `session_state.json` and `theme.json`).
//!
//! The choice is per device, never synced, and off unless the person turned it on: a missing,
//! unreadable or corrupt file reads as off. Writes go to a temporary file renamed over the old
//! one, so a crash leaves the previous choice or the new one, never half a file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name of the record under the `conn-gpui` config dir.
const FILE_NAME: &str = "reload_prefs.json";

/// The saved reload preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReloadPrefs {
    /// Swap in an installed update by itself once the app is idle. Off by default.
    #[serde(default)]
    pub(crate) auto_reload_when_idle: bool,
}

impl ReloadPrefs {
    /// `reload_prefs.json` under `CONN_GPUI_CONFIG_DIR` or Application Support (none in tests).
    #[must_use]
    pub(crate) fn default_path() -> Option<PathBuf> {
        conn_ui::prefs::settings_path(FILE_NAME)
    }

    /// The saved choice, or off when there is none.
    #[must_use]
    pub(crate) fn load() -> Self {
        Self::default_path()
            .map(|path| Self::load_from(&path))
            .unwrap_or_default()
    }

    /// The record at `path`; off when it is missing, unreadable or corrupt.
    #[must_use]
    pub(crate) fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    /// Writes the record to `path` atomically (temporary file, then rename).
    pub(crate) fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        conn_ui::prefs::write_private_file(path, &json)
    }

    /// Writes the record to its default path, if there is one.
    pub(crate) fn save(&self) {
        if let Some(path) = Self::default_path()
            && let Err(err) = self.save_to(&path)
        {
            log::warn!("reload prefs: could not save {}: {err}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(FILE_NAME)
    }

    #[test]
    fn auto_reload_defaults_to_off() {
        assert!(!ReloadPrefs::default().auto_reload_when_idle);
        let parsed: ReloadPrefs = serde_json::from_str("{}").expect("an empty record");
        assert!(
            !parsed.auto_reload_when_idle,
            "a record without the field is off"
        );
    }

    #[test]
    fn auto_reload_missing_or_corrupt_files_read_as_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = temp_path(&dir);
        assert!(
            !ReloadPrefs::load_from(&path).auto_reload_when_idle,
            "missing"
        );
        std::fs::write(&path, "{\"autoReloadWhenIdle\": tru").expect("write");
        assert!(
            !ReloadPrefs::load_from(&path).auto_reload_when_idle,
            "corrupt"
        );
        std::fs::write(&path, "{\"autoReloadWhenIdle\": \"yes\"}").expect("write");
        assert!(
            !ReloadPrefs::load_from(&path).auto_reload_when_idle,
            "wrong type"
        );
    }

    #[test]
    fn auto_reload_choice_round_trips_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = temp_path(&dir);
        let on = ReloadPrefs {
            auto_reload_when_idle: true,
        };
        on.save_to(&path).expect("save");
        assert_eq!(ReloadPrefs::load_from(&path), on);
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the temporary file was renamed over the record"
        );
        ReloadPrefs::default().save_to(&path).expect("save");
        assert_eq!(ReloadPrefs::load_from(&path), ReloadPrefs::default());
    }
}
