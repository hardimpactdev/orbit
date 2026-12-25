//! Lightweight macOS bundle update detector for Orbit's silent `macos.app_install` swaps.
//!
//! Orbit's `macos.app_install` atomically replaces `/Applications/Conn.app` on disk via
//! `rename(2)` without terminating a running Conn instance (`restart_if_running: false`). The
//! swap moves the previous bundle into Orbit's rollback directory
//! (`<state_dir>/app-install-rollback/<app>/<prev_id>/`, one copy kept), and
//! `std::env::current_exe()` on macOS can follow the running bundle there. So we capture the
//! canonical bundle install path and launch-time commit SHA ONCE at app launch, then periodically
//! re-read `<install_path>/Contents/Info.plist` off the UI thread.
//!
//! An update is only reported when BOTH the launch-time commit and the on-disk commit are valid
//! 40-character lowercase hex Git SHAs and differ — so local `cargo run` and unsigned/dev bundles
//! without a release commit never show a false update button.
//!
//! Rename: the app shipped as `Commander.app` (`com.nckrtl.conn`) before `Conn.app`
//! (`dev.hardimpact.conn`). A process launched from `/Applications/Commander.app` follows Orbit's
//! one-time upgrade to the sibling `/Applications/Conn.app`, so the sidebar update button relaunches
//! the renamed bundle.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often the running app checks `<install_path>/Contents/Info.plist` on disk.
pub(crate) const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Primary `Info.plist` key stamped by `scripts/bundle-app.sh --unsigned-release` and verified by
/// Orbit's `macos.app_sign` / `macos.app_install` pipeline.
const PLIST_KEY_ORBIT_SOURCE_COMMIT: &str = "OrbitSourceCommit";

/// Compatibility fallback `Info.plist` key checked only when `OrbitSourceCommit` is absent.
const PLIST_KEY_CONN_APP_COMMIT: &str = "ConnAppCommit";

const PLIST_KEY_BUNDLE_IDENTIFIER: &str = "CFBundleIdentifier";
const PLIST_KEY_SHORT_VERSION: &str = "CFBundleShortVersionString";
const PLIST_KEY_BUNDLE_VERSION: &str = "CFBundleVersion";

/// Release bundle directory name and `CFBundleIdentifier` Orbit installs the app under.
const CONN_BUNDLE: (&str, &str) = ("Conn.app", "dev.hardimpact.conn");

/// The same before the rename, honored only for the one-time upgrade.
pub(crate) const COMMANDER_BUNDLE: (&str, &str) = ("Commander.app", "com.nckrtl.conn");

/// `CFBundleIdentifier` of the daily development app (`Conn Dev.app`), and what it was before the
/// rename, installed as `Conn.app`.
const DAILY_BUNDLE_ID: &str = "dev.hardimpact.conn.dev";
const OLD_DAILY_BUNDLE_ID: &str = "com.nckrtl.conn.dev";

/// Version metadata parsed from `<bundle>.app/Contents/Info.plist`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BundleVersionInfo {
    /// Validated 40-character lowercase hex commit SHA.
    pub(crate) commit: String,
    /// `CFBundleIdentifier`, when present.
    pub(crate) bundle_identifier: Option<String>,
    pub(crate) short_version: Option<String>,
    pub(crate) bundle_version: Option<String>,
}

/// Launch-time identity of the running `.app` bundle, captured once before any `rename(2)` swap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunningBundle {
    /// Canonical on-disk `.app` bundle path (e.g. `/Applications/Conn.app`).
    pub(crate) install_path: PathBuf,
    /// Validated 40-character lowercase hex commit SHA running in this process.
    pub(crate) running_commit: String,
    /// Launch-time `CFBundleIdentifier`, when present.
    pub(crate) running_bundle_identifier: Option<String>,
    pub(crate) running_short_version: Option<String>,
}

/// Verified on-disk bundle update waiting for the user to restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AvailableUpdate {
    /// Canonical on-disk `.app` bundle path to relaunch.
    pub(crate) install_path: PathBuf,
    /// Validated 40-character lowercase hex commit SHA now installed on disk.
    pub(crate) new_commit: String,
    pub(crate) new_short_version: Option<String>,
    pub(crate) new_bundle_version: Option<String>,
}

impl AvailableUpdate {
    /// Short 7-character display prefix of the on-disk commit SHA.
    #[must_use]
    pub(crate) fn short_commit(&self) -> &str {
        self.new_commit.get(..7).unwrap_or(&self.new_commit)
    }

    /// Tooltip string for the sidebar update button.
    #[must_use]
    pub(crate) fn tooltip_label(&self) -> String {
        match self
            .new_short_version
            .as_deref()
            .filter(|v| !v.trim().is_empty())
        {
            Some(version) => format!(
                "Update ready (v{version} · {}) — Click to restart",
                self.short_commit()
            ),
            None => format!("Update ready ({}) — Click to restart", self.short_commit()),
        }
    }
}

/// Whether a pre-warmed guest still matches what is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WarmCheck {
    /// The installed update is the guest's commit.
    Current,
    /// The installed bundle is the running commit again (or unreadable): no update.
    RolledBack,
    /// Another commit is installed than the guest runs.
    Superseded,
}

/// [`WarmCheck`] of a guest running `warm_commit` against what `check_for_update` returned.
#[must_use]
pub(crate) fn warm_check(installed: Option<&AvailableUpdate>, warm_commit: &str) -> WarmCheck {
    match installed {
        None => WarmCheck::RolledBack,
        Some(update) if update.new_commit == warm_commit => WarmCheck::Current,
        Some(_) => WarmCheck::Superseded,
    }
}

/// Returns `true` iff `raw` is an exact 40-character lowercase hexadecimal Git commit SHA.
#[must_use]
pub(crate) fn is_valid_commit_sha(raw: &str) -> bool {
    raw.len() == 40
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Walks up from `<bundle>.app/Contents/MacOS/<binary>` to `<bundle>.app`, returning `None` for
/// non-bundle binaries (such as `target/debug/conn` from `cargo run`).
#[must_use]
pub(crate) fn app_bundle_root_from_exe(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    if bundle_dir.extension().and_then(|e| e.to_str()) != Some("app") {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

/// Every bundle ID the app has or had: each keeps its state in the same files. The two from before
/// the rename belong to apps that know of no other.
pub(crate) const BUNDLE_IDS: [&str; 4] = [
    CONN_BUNDLE.1,
    DAILY_BUNDLE_ID,
    COMMANDER_BUNDLE.1,
    OLD_DAILY_BUNDLE_ID,
];

/// Whether `bundle_id` belongs to an app from before the rename.
#[must_use]
pub(crate) fn is_from_before_the_rename(bundle_id: &str) -> bool {
    bundle_id == COMMANDER_BUNDLE.1 || bundle_id == OLD_DAILY_BUNDLE_ID
}

/// Whether this process runs from a bundle with one of [`BUNDLE_IDS`]: not `cargo run`, say.
#[must_use]
pub(crate) fn runs_from_the_app() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| app_bundle_root_from_exe(&exe))
        .is_some_and(|bundle| is_the_app(&bundle))
}

/// Whether the bundle at `bundle_dir` has one of [`BUNDLE_IDS`].
fn is_the_app(bundle_dir: &Path) -> bool {
    plist::Value::from_file(bundle_dir.join("Contents").join("Info.plist")).is_ok_and(|info| {
        info.as_dictionary()
            .and_then(|dict| dict.get(PLIST_KEY_BUNDLE_IDENTIFIER)?.as_string())
            .is_some_and(|id| BUNDLE_IDS.contains(&id))
    })
}

/// Whether this process runs from a bundle that answers `conn-dev://` links and not `conn://`: the
/// links it copies carry the scheme that leads back to it.
#[must_use]
pub(crate) fn answers_only_development_links() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| app_bundle_root_from_exe(&exe))
        .is_some_and(|bundle| declares_only_development_links(&bundle))
}

/// [`answers_only_development_links`] of the bundle at `bundle_dir`, by the URL schemes its
/// `Info.plist` declares.
fn declares_only_development_links(bundle_dir: &Path) -> bool {
    let Ok(info) = plist::Value::from_file(bundle_dir.join("Contents").join("Info.plist")) else {
        return false;
    };
    let types = info
        .as_dictionary()
        .and_then(|dict| dict.get("CFBundleURLTypes"))
        .and_then(plist::Value::as_array);
    let schemes: Vec<&str> = types
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_dictionary()?.get("CFBundleURLSchemes")?.as_array())
        .flatten()
        .filter_map(plist::Value::as_string)
        .collect();
    schemes.contains(&"conn-dev") && !schemes.contains(&"conn")
}

/// Reads and validates the commit SHA and version metadata from `<bundle_dir>/Contents/Info.plist`.
///
/// Refuses symlinked `bundle_dir`, `Contents/`, or `Info.plist` entries (leaving parent path
/// components untouched so `/var -> /private/var` tempdirs work). Returns `None` if `Info.plist`
/// is missing, unreadable, malformed, or lacks a valid 40-hex commit SHA.
#[must_use]
pub(crate) fn read_bundle_info(bundle_dir: &Path) -> Option<BundleVersionInfo> {
    let bundle_meta = std::fs::symlink_metadata(bundle_dir).ok()?;
    if bundle_meta.file_type().is_symlink() || !bundle_meta.is_dir() {
        return None;
    }
    let contents_dir = bundle_dir.join("Contents");
    let contents_meta = std::fs::symlink_metadata(&contents_dir).ok()?;
    if contents_meta.file_type().is_symlink() || !contents_meta.is_dir() {
        return None;
    }
    let plist_path = contents_dir.join("Info.plist");
    let plist_meta = std::fs::symlink_metadata(&plist_path).ok()?;
    if plist_meta.file_type().is_symlink() || !plist_meta.is_file() {
        return None;
    }
    let value = plist::Value::from_file(&plist_path).ok()?;
    let dict = value.as_dictionary()?;

    // Read `OrbitSourceCommit` primarily; only fall back to `ConnAppCommit` when the primary key
    // is absent so an invalid `OrbitSourceCommit` fails closed.
    let commit = if let Some(val) = dict.get(PLIST_KEY_ORBIT_SOURCE_COMMIT) {
        val.as_string()?
    } else {
        dict.get(PLIST_KEY_CONN_APP_COMMIT)?.as_string()?
    };

    if !is_valid_commit_sha(commit) {
        return None;
    }

    let bundle_identifier = dict
        .get(PLIST_KEY_BUNDLE_IDENTIFIER)
        .and_then(plist::Value::as_string)
        .map(str::to_owned);
    let short_version = dict
        .get(PLIST_KEY_SHORT_VERSION)
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let bundle_version = dict
        .get(PLIST_KEY_BUNDLE_VERSION)
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(BundleVersionInfo {
        commit: commit.to_owned(),
        bundle_identifier,
        short_version,
        bundle_version,
    })
}

impl RunningBundle {
    /// Captures the running macOS `.app` bundle root and launch-time commit SHA once at startup.
    ///
    /// Returns `None` on non-macOS platforms, under unit tests, or when running outside a
    /// commit-stamped `.app` bundle (e.g. `cargo run`).
    #[must_use]
    pub(crate) fn detect_at_launch() -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            let exe = std::env::current_exe().ok()?;
            Self::detect_from_exe_path(&exe)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Portable core of [`Self::detect_at_launch`]: derives `<bundle>.app` from `exe_path` and
    /// reads its launch-time `Contents/Info.plist`.
    #[must_use]
    pub(crate) fn detect_from_exe_path(exe_path: &Path) -> Option<Self> {
        let install_path = app_bundle_root_from_exe(exe_path)?;
        let info = read_bundle_info(&install_path)?;
        Some(Self {
            install_path,
            running_commit: info.commit,
            running_bundle_identifier: info.bundle_identifier,
            running_short_version: info.short_version,
        })
    }

    /// Re-reads `<install_path>/Contents/Info.plist` on disk and returns `Some(AvailableUpdate)`
    /// iff the installed bundle carries a valid 40-hex commit SHA different from
    /// `self.running_commit`.
    ///
    /// When running from `Commander.app` and that path holds no newer bundle, also checks the
    /// renamed sibling `Conn.app`, which must carry its own `CFBundleIdentifier`.
    #[must_use]
    pub(crate) fn check_for_update(&self) -> Option<AvailableUpdate> {
        if let Some(update) = self.update_at(&self.install_path) {
            return Some(update);
        }
        let renamed = self.renamed_transition_path()?;
        let update = self.update_at(&renamed)?;
        let on_disk_id = read_bundle_info(&renamed)?.bundle_identifier;
        (on_disk_id.as_deref() == Some(CONN_BUNDLE.1)).then_some(update)
    }

    /// Sibling `Conn.app` path when this process runs from a release `Commander.app`.
    fn renamed_transition_path(&self) -> Option<PathBuf> {
        let name = self.install_path.file_name()?.to_str()?;
        ((name, self.running_bundle_identifier.as_deref()?) == COMMANDER_BUNDLE)
            .then(|| self.install_path.with_file_name(CONN_BUNDLE.0))
    }

    /// Whether `update` is the bundle this one was renamed to. The two carry different signing
    /// identities, so neither accepts the other's browser host.
    #[must_use]
    pub(crate) fn is_renamed_to(&self, update: &Path) -> bool {
        self.renamed_transition_path().as_deref() == Some(update)
    }

    /// Re-reads the installed bundle now, never trusting the last poll, and tells whether a
    /// pre-warmed guest running `warm_commit` is still the update to hand over to.
    #[must_use]
    pub(crate) fn revalidate_warm(&self, warm_commit: &str) -> WarmCheck {
        warm_check(self.check_for_update().as_ref(), warm_commit)
    }

    /// Whether the bundle installed at this process's launch path still carries this process's
    /// own commit (a pre-warmed guest checks it before it takes over alone): `false` once it
    /// rolled back or a newer one was installed, and when it cannot be read.
    #[must_use]
    pub(crate) fn still_installed(&self) -> bool {
        read_bundle_info(&self.install_path).is_some_and(|info| info.commit == self.running_commit)
    }

    fn update_at(&self, bundle_dir: &Path) -> Option<AvailableUpdate> {
        let on_disk = read_bundle_info(bundle_dir)?;
        if on_disk.commit == self.running_commit {
            return None;
        }
        Some(AvailableUpdate {
            install_path: bundle_dir.to_path_buf(),
            new_commit: on_disk.commit,
            new_short_version: on_disk.short_version,
            new_bundle_version: on_disk.bundle_version,
        })
    }
}

/// Spawns a detached macOS helper that waits for `current_pid` to exit cleanly (after GPUI's
/// `on_app_quit` hooks flush state) and then launches the updated bundle at `install_path` via
/// `/usr/bin/open`.
#[cfg(target_os = "macos")]
#[cfg_attr(
    test,
    expect(dead_code, reason = "tests stub the relaunch in app::session")
)]
pub(crate) fn spawn_relaunch_after_exit(
    install_path: &Path,
    current_pid: u32,
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    // Wait up to 15 seconds (300 * 50 ms) for the old process (including any CEF teardown and
    // GPUI `on_app_quit` hooks) to exit cleanly. Only launch the updated bundle once the old PID
    // has actually exited so LaunchServices never activates the dying process instead.
    const RELAUNCH_SCRIPT: &str = concat!(
        "pid=\"$1\"; app=\"$2\"; i=0; ",
        "while kill -0 \"$pid\" 2>/dev/null && [ \"$i\" -lt 300 ]; do ",
        "sleep 0.05; i=$((i + 1)); ",
        "done; ",
        "if ! kill -0 \"$pid\" 2>/dev/null; then ",
        "exec /usr/bin/open \"$app\"; ",
        "fi"
    );

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(RELAUNCH_SCRIPT)
        .arg("_")
        .arg(current_pid.to_string())
        .arg(install_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

    let _child = cmd.spawn()?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[cfg_attr(
    test,
    expect(dead_code, reason = "tests stub the relaunch in app::session")
)]
pub(crate) fn spawn_relaunch_after_exit(
    _install_path: &Path,
    _current_pid: u32,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "bundle relaunch is only supported on macOS",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn write_test_bundle(bundle_dir: &Path, plist_xml: &str) -> PathBuf {
        let macos = bundle_dir.join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).expect("create bundle MacOS dir");
        let exe = macos.join("conn");
        std::fs::write(&exe, b"stub-bin").expect("write stub exe");
        std::fs::write(bundle_dir.join("Contents").join("Info.plist"), plist_xml)
            .expect("write Info.plist");
        exe
    }

    fn plist_with_key(key: &str, commit: &str, version: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn</string>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.conn</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>42</string>
  <key>{key}</key><string>{commit}</string>
</dict>
</plist>"#
        )
    }

    #[test]
    fn unchanged_commit_reports_no_update() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_dir = dir.path().join("Conn.app");
        let exe = write_test_bundle(
            &app_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0"),
        );

        let running =
            RunningBundle::detect_from_exe_path(&exe).expect("valid bundle should be detected");
        assert_eq!(running.running_commit, COMMIT_A, "captured launch commit");
        assert_eq!(
            running.check_for_update(),
            None,
            "unchanged on-disk commit must report None"
        );
    }

    #[test]
    fn changed_40_hex_commit_reports_available_update_after_atomic_swap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_dir = dir.path().join("Conn.app");
        let previous_dir = dir.path().join("Conn.app.previous");
        let staging_dir = dir.path().join("Conn.app.staging");

        let exe = write_test_bundle(
            &app_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0"),
        );
        let running =
            RunningBundle::detect_from_exe_path(&exe).expect("launch bundle should be detected");

        // Simulate Orbit's `macos.app_install` atomic rename swap:
        // old bundle moves to `.previous`, new bundle moves into `Conn.app`.
        write_test_bundle(
            &staging_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_B, "0.2.1"),
        );
        std::fs::rename(&app_dir, &previous_dir).expect("move old bundle to .previous");
        std::fs::rename(&staging_dir, &app_dir).expect("move new bundle into place");

        let update = running
            .check_for_update()
            .expect("swapped bundle with new 40-hex commit must be detected");
        assert_eq!(
            update.install_path, app_dir,
            "targets canonical install path"
        );
        assert_eq!(update.new_commit, COMMIT_B, "reports new commit SHA");
        assert_eq!(
            update.new_short_version.as_deref(),
            Some("0.2.1"),
            "reports new short version"
        );
        assert_eq!(
            update.tooltip_label(),
            "Update ready (v0.2.1 · bbbbbbb) — Click to restart",
            "tooltip includes version and short commit"
        );

        // Simulate rollback back to COMMIT_A: pill clears cleanly.
        std::fs::remove_dir_all(&app_dir).expect("remove new bundle");
        std::fs::rename(&previous_dir, &app_dir).expect("restore previous bundle");
        assert_eq!(
            running.check_for_update(),
            None,
            "rollback to running commit must clear update state"
        );
    }

    #[test]
    fn a_warm_guest_is_revalidated_against_the_disk_not_the_poll_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_dir = dir.path().join("Conn.app");
        let plist = app_dir.join("Contents").join("Info.plist");
        let exe = write_test_bundle(
            &app_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0"),
        );
        let running = RunningBundle::detect_from_exe_path(&exe).expect("running bundle");
        assert!(running.still_installed());
        assert_eq!(running.revalidate_warm(COMMIT_B), WarmCheck::RolledBack);

        std::fs::write(
            &plist,
            plist_with_key("OrbitSourceCommit", COMMIT_B, "0.2.1"),
        )
        .expect("install B");
        // What the 30 s poll cached.
        let cached = running.check_for_update();
        assert_eq!(running.revalidate_warm(COMMIT_B), WarmCheck::Current);
        assert!(!running.still_installed(), "a newer bundle replaced it");

        // Within the poll's cache window the disk changes again: the cache still says B.
        const COMMIT_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
        std::fs::write(
            &plist,
            plist_with_key("OrbitSourceCommit", COMMIT_C, "0.2.2"),
        )
        .expect("install C");
        assert_eq!(warm_check(cached.as_ref(), COMMIT_B), WarmCheck::Current);
        assert_eq!(running.revalidate_warm(COMMIT_B), WarmCheck::Superseded);

        std::fs::write(
            &plist,
            plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0"),
        )
        .expect("roll back");
        assert_eq!(running.revalidate_warm(COMMIT_B), WarmCheck::RolledBack);
        assert!(running.still_installed(), "the running commit is back");
        std::fs::remove_file(&plist).expect("remove");
        assert!(
            !running.still_installed(),
            "an unreadable bundle never matches"
        );
    }

    #[test]
    fn supports_conn_app_commit_key_as_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_dir = dir.path().join("Conn.app");
        let exe = write_test_bundle(
            &app_dir,
            &plist_with_key("ConnAppCommit", COMMIT_A, "0.2.0"),
        );

        let running =
            RunningBundle::detect_from_exe_path(&exe).expect("ConnAppCommit fallback should parse");
        std::fs::write(
            app_dir.join("Contents").join("Info.plist"),
            plist_with_key("ConnAppCommit", COMMIT_B, "0.2.2"),
        )
        .expect("update plist");

        let update = running
            .check_for_update()
            .expect("updated ConnAppCommit must be detected");
        assert_eq!(update.new_commit, COMMIT_B, "new commit should match");
    }

    #[test]
    fn dev_non_bundle_and_unstamped_bundle_never_detect_updates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cargo_exe = dir.path().join("target").join("debug").join("conn");
        std::fs::create_dir_all(cargo_exe.parent().expect("parent")).expect("mkdir");
        std::fs::write(&cargo_exe, b"dev").expect("write");
        assert_eq!(
            RunningBundle::detect_from_exe_path(&cargo_exe),
            None,
            "local cargo run binary outside .app bundle must return None"
        );

        let dev_bundle = dir.path().join("Conn Dev.app");
        let dev_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.conn.dev</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
</dict></plist>"#;
        let dev_exe = write_test_bundle(&dev_bundle, dev_plist);
        assert_eq!(
            RunningBundle::detect_from_exe_path(&dev_exe),
            None,
            "dev bundle without commit SHA must return None"
        );
    }

    #[test]
    fn the_app_is_known_by_each_of_its_bundle_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (id, known) in [
            ("dev.hardimpact.conn", true),
            ("dev.hardimpact.conn.dev", true),
            ("com.nckrtl.conn", true),
            ("com.nckrtl.conn.dev", true),
            ("com.example.conn", false),
        ] {
            let app = dir.path().join(format!("{id}.app"));
            write_test_bundle(
                &app,
                &format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>{id}</string></dict></plist>"#
                ),
            );
            assert_eq!(is_the_app(&app), known, "{id}");
        }
        assert!(!is_the_app(&dir.path().join("Gone.app")));
    }

    #[test]
    fn missing_corrupt_or_invalid_commit_plist_returns_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_dir = dir.path().join("Conn.app");
        let exe = write_test_bundle(
            &app_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0"),
        );
        let running = RunningBundle::detect_from_exe_path(&exe).expect("launch bundle detected");
        let plist_path = app_dir.join("Contents").join("Info.plist");

        // Missing plist.
        std::fs::remove_file(&plist_path).expect("remove plist");
        assert_eq!(
            running.check_for_update(),
            None,
            "missing Info.plist must return None"
        );

        // Corrupt XML plist.
        std::fs::write(&plist_path, "<plist><broken").expect("write corrupt plist");
        assert_eq!(
            running.check_for_update(),
            None,
            "corrupt Info.plist must return None"
        );

        // Short / invalid commit SHA.
        std::fs::write(
            &plist_path,
            plist_with_key("OrbitSourceCommit", "deadbeef", "0.2.1"),
        )
        .expect("write short commit");
        assert_eq!(
            running.check_for_update(),
            None,
            "short non-40-hex commit must return None"
        );

        // Uppercase or non-hex 40-char string.
        std::fs::write(
            &plist_path,
            plist_with_key(
                "OrbitSourceCommit",
                "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
                "0.2.1",
            ),
        )
        .expect("write uppercase commit");
        assert_eq!(
            running.check_for_update(),
            None,
            "uppercase non-canonical commit SHA must return None"
        );

        // Invalid OrbitSourceCommit must fail closed even if ConnAppCommit is present.
        let mixed_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>OrbitSourceCommit</key><string>invalid</string>
  <key>ConnAppCommit</key><string>{COMMIT_B}</string>
</dict></plist>"#
        );
        std::fs::write(&plist_path, mixed_plist).expect("write mixed plist");
        assert_eq!(
            running.check_for_update(),
            None,
            "invalid OrbitSourceCommit must fail closed without falling back"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_bundle_contents_or_plist_returns_none() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let real_bundle = dir.path().join("Real.app");
        let _ = write_test_bundle(
            &real_bundle,
            &plist_with_key("OrbitSourceCommit", COMMIT_B, "0.2.1"),
        );

        // 1. Symlinked bundle_dir (.app) must be rejected.
        let symlink_bundle = dir.path().join("Link.app");
        symlink(&real_bundle, &symlink_bundle).expect("symlink .app");
        assert_eq!(
            read_bundle_info(&symlink_bundle),
            None,
            "symlinked .app bundle directory must return None"
        );

        // 2. Symlinked Contents/ directory must be rejected.
        let symlink_contents_bundle = dir.path().join("LinkContents.app");
        std::fs::create_dir_all(&symlink_contents_bundle).expect("mkdir LinkContents.app");
        symlink(
            real_bundle.join("Contents"),
            symlink_contents_bundle.join("Contents"),
        )
        .expect("symlink Contents");
        assert_eq!(
            read_bundle_info(&symlink_contents_bundle),
            None,
            "symlinked Contents directory must return None"
        );

        // 3. Symlinked Info.plist file must be rejected (both direct read and update check).
        let app_dir = dir.path().join("Conn.app");
        let exe = write_test_bundle(
            &app_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0"),
        );
        let running =
            RunningBundle::detect_from_exe_path(&exe).expect("real bundle should be detected");
        let plist_path = app_dir.join("Contents").join("Info.plist");
        std::fs::remove_file(&plist_path).expect("remove real plist");
        symlink(real_bundle.join("Contents").join("Info.plist"), &plist_path)
            .expect("symlink Info.plist");
        assert_eq!(
            read_bundle_info(&app_dir),
            None,
            "symlinked Info.plist must return None"
        );
        assert_eq!(
            running.check_for_update(),
            None,
            "update check must refuse symlinked Info.plist"
        );
    }

    fn commander_plist(commit: &str, version: &str) -> String {
        plist_with_key("OrbitSourceCommit", commit, version)
            .replace("dev.hardimpact.conn", "com.nckrtl.conn")
    }

    #[test]
    fn commander_app_follows_the_one_time_rename_upgrade_to_conn_app() {
        let dir = tempfile::tempdir().expect("tempdir");
        let commander_dir = dir.path().join("Commander.app");
        let conn_dir = dir.path().join("Conn.app");
        let exe = write_test_bundle(&commander_dir, &commander_plist(COMMIT_A, "0.2.0"));
        let running =
            RunningBundle::detect_from_exe_path(&exe).expect("Commander.app should be detected");
        assert_eq!(
            running.running_bundle_identifier.as_deref(),
            Some("com.nckrtl.conn")
        );
        assert_eq!(running.check_for_update(), None, "no update before upgrade");

        // Orbit's transition upgrade installs `Conn.app` and retires `Commander.app`.
        write_test_bundle(
            &conn_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_B, "0.3.0"),
        );
        std::fs::remove_dir_all(&commander_dir).expect("retire Commander.app");
        let update = running
            .check_for_update()
            .expect("the renamed Conn.app update must be reported");
        assert_eq!(update.install_path, conn_dir);
        assert_eq!(update.new_commit, COMMIT_B);
        assert_eq!(update.new_short_version.as_deref(), Some("0.3.0"));
        assert!(running.is_renamed_to(&update.install_path));
        assert!(!running.is_renamed_to(&running.install_path));

        // A sibling Conn.app that is not the release app (an old dev bundle, or another app) is
        // never followed.
        for foreign in [
            "dev.hardimpact.conn.dev",
            "com.nckrtl.conn",
            "com.example.other",
        ] {
            std::fs::remove_dir_all(&conn_dir).expect("remove renamed");
            write_test_bundle(
                &conn_dir,
                &plist_with_key("OrbitSourceCommit", COMMIT_B, "0.3.0")
                    .replace("dev.hardimpact.conn", foreign),
            );
            assert_eq!(running.check_for_update(), None, "{foreign}");
        }

        // Only a release `Commander.app` looks at a `Conn.app` sibling.
        std::fs::remove_dir_all(&conn_dir).expect("remove foreign");
        write_test_bundle(
            &conn_dir,
            &plist_with_key("OrbitSourceCommit", COMMIT_B, "0.3.0"),
        );
        for (name, plist) in [
            ("Other.app", commander_plist(COMMIT_A, "0.2.0")),
            (
                "Commander.app",
                plist_with_key("OrbitSourceCommit", COMMIT_A, "0.2.0")
                    .replace("dev.hardimpact.conn", "com.example.other"),
            ),
        ] {
            let exe = write_test_bundle(&dir.path().join(name), &plist);
            let other = RunningBundle::detect_from_exe_path(&exe).expect("other bundle");
            assert_eq!(other.check_for_update(), None, "{name}");
        }
    }

    #[test]
    fn only_a_bundle_without_the_conn_scheme_copies_development_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (schemes, expected) in [
            (&["orbit-dev", "conn-dev"][..], true),
            (&["orbit", "conn"][..], false),
            (&["orbit", "conn", "orbit-dev", "conn-dev"][..], false),
            (&[][..], false),
        ] {
            let list: String = schemes
                .iter()
                .map(|scheme| format!("<string>{scheme}</string>"))
                .collect();
            write_test_bundle(
                &dir.path().join("Conn Dev.app"),
                &format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleURLTypes</key><array><dict>
<key>CFBundleURLSchemes</key><array>{list}</array></dict></array></dict></plist>"#
                ),
            );
            assert_eq!(
                declares_only_development_links(&dir.path().join("Conn Dev.app")),
                expected,
                "{schemes:?}"
            );
        }
        assert!(!declares_only_development_links(
            &dir.path().join("Gone.app")
        ));
    }
}
