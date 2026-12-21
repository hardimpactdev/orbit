//! The agent's own folder (README.md, "The agent folder"), next to the runtime folders and apart
//! from them, as Orbit keeps `/opt/orbit-agent` next to `/opt/orbit-agent`:
//!
//! ```text
//! <root>/<version>/bin/orbit-agent   immutable versioned copies (one version per folder)
//! <root>/current -> <version>        Linux (and pre-migration macOS) active link
//! <root>/live/bin/orbit-agent        macOS fixed-path active directory (real dir + real file)
//! <root>/current -> live             macOS stable link to the fixed-path directory
//! ```
//!
//! A new version goes next to the old one (`<root>/<version>`). On Linux, `current` flips to
//! `<version>`. On macOS, the swap atomically stages a fresh executable inode into
//! `<root>/live/bin/orbit-agent`, updates `live`'s markers, and keeps `current -> live` stable so
//! the LaunchDaemon's resolved path never changes across upgrades.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink,
};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::ToolError;

/// The agent's path inside a version or `live` folder (real file for legacy bare builds, or
/// relative compatibility symlink to `../Orbit Agent.app/Contents/MacOS/orbit-agent` for app
/// bundle builds).
pub const AGENT: &str = "bin/orbit-agent";
/// The signed macOS app bundle directory name inside a version or `live` folder.
pub const APP_BUNDLE_NAME: &str = "Orbit Agent.app";
/// The agent's executable path inside an `Orbit Agent.app` bundle version or `live` folder.
pub const APP_BUNDLE_AGENT: &str = "Orbit Agent.app/Contents/MacOS/orbit-agent";
/// Relative compatibility symlink target stored at `<dir>/bin/orbit-agent` for app bundle builds.
pub const COMPAT_BIN_SYMLINK_TARGET: &str = "../Orbit Agent.app/Contents/MacOS/orbit-agent";
/// The stable active symlink name inside `<root>`.
pub const CURRENT: &str = "current";
/// The fixed-path active directory name inside `<root>` on macOS.
pub const LIVE: &str = "live";
const LIVE_STAGE_PREFIX: &str = ".orbit-agent.";
const LIVE_STAGE_SUFFIX: &str = ".stage";
const LIVE_APP_STAGE_PREFIX: &str = ".Orbit Agent.app.";
const LIVE_APP_STAGE_SUFFIX: &str = ".stage";
const LIVE_APP_OLD_SUFFIX: &str = ".old";

/// On-disk layout of one `<root>/<version>` folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionLayout {
    /// Legacy bare single-file executable at `<dir>/bin/orbit-agent`.
    Bare { binary: PathBuf },
    /// Signed macOS app bundle at `<dir>/Orbit Agent.app` with main executable at
    /// `Contents/MacOS/orbit-agent` and compatibility symlink at `<dir>/bin/orbit-agent`.
    AppBundle { app_dir: PathBuf, binary: PathBuf },
}

impl VersionLayout {
    /// Path to the real executable file for this layout.
    pub fn binary(&self) -> &Path {
        match self {
            Self::Bare { binary } | Self::AppBundle { binary, .. } => binary,
        }
    }
}

/// How an agent version is activated under `<root>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode {
    /// `<root>/current -> <version>` (Linux and pre-migration macOS).
    #[default]
    Versioned,
    /// `<root>/current -> live` where `<root>/live/bin/orbit-agent` is a real root-owned fixed
    /// directory and executable copied atomically from `<root>/<version>/bin/orbit-agent` (macOS).
    FixedLive,
}

/// Where a running agent binary lives inside `<root>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunningBinary {
    /// Running from `<root>/<version>/bin/orbit-agent`.
    Versioned { version: String },
    /// Running from `<root>/live/bin/orbit-agent` (verified real directory, real regular file,
    /// matching `live/.orbit-version` and `<root>/<version>/bin/orbit-agent` digest).
    Live { version: String },
}

impl RunningBinary {
    /// The active version name.
    pub fn version(&self) -> &str {
        match self {
            Self::Versioned { version } | Self::Live { version } => version,
        }
    }

    /// The layout mode of this running binary.
    pub fn mode(&self) -> ActivationMode {
        match self {
            Self::Versioned { .. } => ActivationMode::Versioned,
            Self::Live { .. } => ActivationMode::FixedLive,
        }
    }

    /// Whether the agent runs from the fixed `<root>/live/bin/orbit-agent` directory.
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
    }
}

/// A version folder name: 1 to 64 characters of `[A-Za-z0-9._+-]`, starting with a letter or
/// digit, and not the reserved names `current` or `live` (case-insensitive, preventing APFS
/// aliases).
pub fn valid_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
        && !version.eq_ignore_ascii_case(CURRENT)
        && !version.eq_ignore_ascii_case(LIVE)
}

/// The fixed-path active folder `<root>/live`.
pub fn live_dir(root: &Path) -> PathBuf {
    root.join(LIVE)
}

/// The fixed-path active binary `<root>/live/bin/orbit-agent`.
pub fn live_agent(root: &Path) -> PathBuf {
    live_dir(root).join(AGENT)
}

/// The app bundle `<root>/<version>/Orbit Agent.app`.
pub fn app_bundle(root: &Path, version: &str) -> PathBuf {
    root.join(version).join(APP_BUNDLE_NAME)
}

/// The main executable inside `<root>/<version>/Orbit Agent.app`.
pub fn app_bundle_agent(root: &Path, version: &str) -> PathBuf {
    root.join(version).join(APP_BUNDLE_AGENT)
}

/// The fixed-path active app bundle `<root>/live/Orbit Agent.app`.
pub fn live_app_bundle(root: &Path) -> PathBuf {
    live_dir(root).join(APP_BUNDLE_NAME)
}

/// The fixed-path active app bundle executable `<root>/live/Orbit Agent.app/Contents/MacOS/orbit-agent`.
pub fn live_app_bundle_agent(root: &Path) -> PathBuf {
    live_dir(root).join(APP_BUNDLE_AGENT)
}

/// Whether `dir` holds a real `Orbit Agent.app` directory with a real main executable file.
pub fn is_app_bundle_dir(dir: &Path) -> bool {
    let app = dir.join(APP_BUNDLE_NAME);
    let exe = dir.join(APP_BUNDLE_AGENT);
    fs::symlink_metadata(&app).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && fs::symlink_metadata(&exe).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

/// Whether `<root>/<version>` holds an `Orbit Agent.app` bundle.
pub fn has_app_bundle(root: &Path, version: &str) -> bool {
    valid_version(version) && is_app_bundle_dir(&root.join(version))
}

/// Whether `<root>/live` currently holds an `Orbit Agent.app` bundle.
pub fn live_has_app_bundle(root: &Path) -> bool {
    is_app_bundle_dir(&live_dir(root))
}

/// Path to the real executable file inside `<root>/<version>` (bundle main executable if present,
/// otherwise legacy `bin/orbit-agent`).
pub fn version_executable(root: &Path, version: &str) -> PathBuf {
    if has_app_bundle(root, version) {
        app_bundle_agent(root, version)
    } else {
        agent(root, version)
    }
}

/// Path to the real executable file inside `<root>/live` (bundle main executable if present,
/// otherwise legacy `bin/orbit-agent`).
pub fn live_executable(root: &Path) -> PathBuf {
    if live_has_app_bundle(root) {
        live_app_bundle_agent(root)
    } else {
        live_agent(root)
    }
}

/// The version folder `exe` sits in, when `exe` is `<root>/<version>/bin/orbit-agent` or
/// `<root>/<version>/Orbit Agent.app/Contents/MacOS/orbit-agent`.
pub fn version_of(root: &Path, exe: &Path) -> Option<String> {
    let rest = exe.strip_prefix(root).ok()?;
    let parts: Vec<_> = rest.components().collect();
    match parts.as_slice() {
        [
            Component::Normal(version),
            Component::Normal(bin),
            Component::Normal(name),
        ] if *bin == "bin" && *name == "orbit-agent" => {
            let version = version.to_str()?;
            valid_version(version).then(|| version.to_owned())
        }
        [
            Component::Normal(version),
            Component::Normal(app),
            Component::Normal(contents),
            Component::Normal(macos),
            Component::Normal(name),
        ] if *app == APP_BUNDLE_NAME
            && *contents == "Contents"
            && *macos == "MacOS"
            && *name == "orbit-agent" =>
        {
            let version = version.to_str()?;
            valid_version(version).then(|| version.to_owned())
        }
        _ => None,
    }
}

/// Whether `exe` has path components `<root>/live/bin/orbit-agent` (pure component check).
fn has_live_bare_components(root: &Path, exe: &Path) -> bool {
    let Ok(rest) = exe.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<_> = rest.components().collect();
    matches!(
        parts.as_slice(),
        [
            Component::Normal(live),
            Component::Normal(bin),
            Component::Normal(name),
        ] if *live == LIVE && *bin == "bin" && *name == "orbit-agent"
    )
}

/// Whether `exe` has path components `<root>/live/Orbit Agent.app/Contents/MacOS/orbit-agent`.
fn has_live_bundle_components(root: &Path, exe: &Path) -> bool {
    let Ok(rest) = exe.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<_> = rest.components().collect();
    matches!(
        parts.as_slice(),
        [
            Component::Normal(live),
            Component::Normal(app),
            Component::Normal(contents),
            Component::Normal(macos),
            Component::Normal(name),
        ] if *live == LIVE
            && *app == APP_BUNDLE_NAME
            && *contents == "Contents"
            && *macos == "MacOS"
            && *name == "orbit-agent"
    )
}

/// Whether `exe` resolves to the active fixed path under `<root>/live` — either legacy
/// `<root>/live/bin/orbit-agent` (real file) or `<root>/live/Orbit Agent.app/Contents/MacOS/orbit-agent`
/// (real bundle executable, including paths reached through `current` or the `bin/orbit-agent`
/// compatibility symlink).
pub fn is_live_exe_path(root: &Path, exe: &Path) -> bool {
    let live = live_dir(root);
    if !fs::symlink_metadata(&live).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
        return false;
    }

    let live_app = live_app_bundle(root);
    match fs::symlink_metadata(&live_app) {
        Ok(app_meta) => {
            if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
                return false;
            }
            let contents = live_app.join("Contents");
            let macos = contents.join("MacOS");
            let bundle_exe = live_app_bundle_agent(root);
            let real_on_disk = fs::symlink_metadata(&contents)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                && fs::symlink_metadata(&macos)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                && fs::symlink_metadata(&bundle_exe)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());
            if !real_on_disk {
                return false;
            }
            if has_live_bundle_components(root, exe) {
                return true;
            }
            let Ok(canon_root) = fs::canonicalize(root) else {
                return false;
            };
            let Ok(canon_exe) = fs::canonicalize(exe) else {
                return false;
            };
            has_live_bundle_components(&canon_root, &canon_exe)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let live_bin = live.join("bin");
            let live_exe = live_agent(root);
            let real_on_disk = fs::symlink_metadata(&live_bin)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                && fs::symlink_metadata(&live_exe)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());
            if !real_on_disk {
                return false;
            }
            if has_live_bare_components(root, exe) {
                return true;
            }
            let Ok(canon_root) = fs::canonicalize(root) else {
                return false;
            };
            let Ok(canon_exe) = fs::canonicalize(exe) else {
                return false;
            };
            has_live_bare_components(&canon_root, &canon_exe)
        }
        Err(_) => false,
    }
}

/// The agent binary of `version`.
pub fn agent(root: &Path, version: &str) -> PathBuf {
    root.join(version).join(AGENT)
}

/// The marker a version folder keeps: `.orbit-version` or `.orbit-sha256` (the release tarball's
/// digest, as the release Tools keep it).
pub fn marker(root: &Path, version: &str, name: &str) -> Option<String> {
    read_regular_marker(&root.join(version).join(name))
}

/// Reads a marker file from `<root>/live/<name>` without following symlinks.
pub fn live_marker(root: &Path, name: &str) -> Option<String> {
    read_regular_marker(&live_dir(root).join(name))
}

fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn read_regular_marker(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let mut file = open_nofollow(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn expected_owner_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    unsafe { libc::geteuid() }
}

fn check_real_dir(path: &Path, expected_uid: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} must be a real directory, not a symlink",
            path.display()
        )));
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::other(format!(
            "{} has unexpected owner uid {} (expected {expected_uid})",
            path.display(),
            meta.uid()
        )));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} must not be group- or world-writable",
            path.display()
        )));
    }
    Ok(())
}

fn check_real_file(path: &Path, expected_uid: Option<u32>, require_exec: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::other(format!(
            "{} must be a real regular file, not a symlink",
            path.display()
        )));
    }
    if let Some(uid) = expected_uid
        && meta.uid() != uid
    {
        return Err(io::Error::other(format!(
            "{} has unexpected owner uid {} (expected {uid})",
            path.display(),
            meta.uid()
        )));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} must not be group- or world-writable",
            path.display()
        )));
    }
    if require_exec && meta.permissions().mode() & 0o111 == 0 {
        return Err(io::Error::other(format!(
            "{} is not executable",
            path.display()
        )));
    }
    Ok(())
}

fn check_compat_bin_symlink(bin_agent: &Path, expected_uid: Option<u32>) -> io::Result<()> {
    let meta = fs::symlink_metadata(bin_agent)?;
    if !meta.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "{} must be the app bundle compatibility symlink",
            bin_agent.display()
        )));
    }
    if let Some(uid) = expected_uid
        && meta.uid() != uid
    {
        return Err(io::Error::other(format!(
            "{} has unexpected symlink owner uid {} (expected {uid})",
            bin_agent.display(),
            meta.uid()
        )));
    }
    let target = fs::read_link(bin_agent)?;
    if target != Path::new(COMPAT_BIN_SYMLINK_TARGET) {
        return Err(io::Error::other(format!(
            "{} points to {}, expected {COMPAT_BIN_SYMLINK_TARGET}",
            bin_agent.display(),
            target.display()
        )));
    }
    Ok(())
}

fn check_app_bundle_tree(app_dir: &Path, expected_uid: Option<u32>) -> io::Result<PathBuf> {
    let check_dir = |path: &Path| -> io::Result<()> {
        if let Some(uid) = expected_uid {
            check_real_dir(path, uid)
        } else {
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::other(format!(
                    "{} must be a real directory, not a symlink",
                    path.display()
                )));
            }
            if meta.permissions().mode() & 0o022 != 0 {
                return Err(io::Error::other(format!(
                    "{} must not be group- or world-writable",
                    path.display()
                )));
            }
            Ok(())
        }
    };
    check_dir(app_dir)?;
    let contents = app_dir.join("Contents");
    check_dir(&contents)?;
    check_dir(&contents.join("MacOS"))?;
    check_dir(&contents.join("Resources"))?;
    let binary = contents.join("MacOS/orbit-agent");
    check_real_file(&binary, expected_uid, true)?;
    let info_plist = contents.join("Info.plist");
    check_real_file(&info_plist, expected_uid, false)?;
    let icns = contents.join("Resources/Orbit.icns");
    check_real_file(&icns, expected_uid, false)?;
    if fs::symlink_metadata(&icns)?.len() == 0 {
        return Err(io::Error::other(format!(
            "{} must not be empty",
            icns.display()
        )));
    }
    Ok(binary)
}

/// Validates `<root>/<version>` and returns its layout (`Bare` or `AppBundle`).
pub fn check_version_layout(root: &Path, version: &str) -> io::Result<VersionLayout> {
    if !valid_version(version) {
        return Err(io::Error::other("invalid agent version"));
    }
    let version_dir = root.join(version);
    let version_meta = fs::symlink_metadata(&version_dir)?;
    if version_meta.file_type().is_symlink() || !version_meta.is_dir() {
        return Err(io::Error::other(format!(
            "agent version folder {} must be a real directory",
            version_dir.display()
        )));
    }
    let bin_dir = version_dir.join("bin");
    let bin_meta = fs::symlink_metadata(&bin_dir)?;
    if bin_meta.file_type().is_symlink() || !bin_meta.is_dir() {
        return Err(io::Error::other(format!(
            "agent version bin folder {} must be a real directory",
            bin_dir.display()
        )));
    }
    let app_dir = version_dir.join(APP_BUNDLE_NAME);
    match fs::symlink_metadata(&app_dir) {
        Ok(_) => {
            let binary = check_app_bundle_tree(&app_dir, None)?;
            check_compat_bin_symlink(&version_dir.join(AGENT), None)?;
            Ok(VersionLayout::AppBundle { app_dir, binary })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let binary = agent(root, version);
            check_real_file(&binary, None, true)?;
            Ok(VersionLayout::Bare { binary })
        }
        Err(err) => Err(err),
    }
}

fn check_version_binary(root: &Path, version: &str) -> io::Result<PathBuf> {
    check_version_layout(root, version).map(|layout| layout.binary().to_path_buf())
}

/// Validates `<root>/live` and returns its active version when `live` (either legacy bare
/// `live/bin/orbit-agent` or signed `live/Orbit Agent.app` + compat symlink) is real, properly
/// owned, non-group/world-writable, `live/.orbit-version` names a valid immutable version folder
/// of matching layout, and the executable digest matches `<root>/<version>`.
pub fn live_version(root: &Path) -> Option<String> {
    live_version_with_owner(root, expected_owner_uid())
}

pub(super) fn live_version_with_owner(root: &Path, expected_uid: u32) -> Option<String> {
    let live = live_dir(root);
    check_real_dir(&live, expected_uid).ok()?;
    check_real_dir(&live.join("bin"), expected_uid).ok()?;
    let version = live_marker(root, super::VERSION_MARKER)?;
    let live_app = live_app_bundle(root);
    match fs::symlink_metadata(&live_app) {
        Ok(_) => {
            let live_exe = check_app_bundle_tree(&live_app, Some(expected_uid)).ok()?;
            check_compat_bin_symlink(&live_agent(root), Some(expected_uid)).ok()?;
            let VersionLayout::AppBundle {
                binary: version_exe,
                ..
            } = check_version_layout(root, &version).ok()?
            else {
                return None;
            };
            let live_sha = sha256_file_nofollow(&live_exe).ok()?;
            let version_sha = sha256_file_nofollow(&version_exe).ok()?;
            (live_sha == version_sha).then_some(version)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let live_exe = live_agent(root);
            check_real_file(&live_exe, Some(expected_uid), true).ok()?;
            let VersionLayout::Bare {
                binary: version_exe,
            } = check_version_layout(root, &version).ok()?
            else {
                return None;
            };
            let live_sha = sha256_file_nofollow(&live_exe).ok()?;
            let version_sha = sha256_file_nofollow(&version_exe).ok()?;
            (live_sha == version_sha).then_some(version)
        }
        Err(_) => None,
    }
}

/// Resolves which version and layout `exe` runs from under `root`.
///
/// Returns `Some(RunningBinary::Live { version })` only when `exe` resolves to the real fixed path
/// `<root>/live/bin/orbit-agent` and `live` matches its immutable `<root>/<version>` copy; returns
/// `Some(RunningBinary::Versioned { version })` when `exe` sits in `<root>/<version>/bin/orbit-agent`.
pub fn inspect_running(root: &Path, exe: &Path) -> Option<RunningBinary> {
    if is_live_exe_path(root, exe) {
        return live_version(root).map(|version| RunningBinary::Live { version });
    }
    version_for_root(root, exe).map(|version| RunningBinary::Versioned { version })
}

/// Whether a macOS agent running at `exe` inside `root` is in the transient legacy version-path
/// migration state (`<root>/<version>/bin/orbit-agent` before fixed-path activation into
/// `<root>/live/bin/orbit-agent`). While true, background brew/host-tool work is deferred so
/// macOS privacy prompts are never triggered from a throwaway version path.
pub fn awaiting_fixed_path(root: &Path, exe: &Path) -> bool {
    matches!(
        inspect_running(root, exe),
        Some(RunningBinary::Versioned { .. })
    )
}

/// The target `current` points at, or `None` when there is no `current`.
pub fn current(root: &Path) -> io::Result<Option<String>> {
    match fs::read_link(root.join(CURRENT)) {
        Ok(target) => Ok(target.to_str().map(str::to_owned)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn flip_link(root: &Path, target: &str) -> io::Result<()> {
    let staged = root.join(format!(".{CURRENT}.{}.flip", std::process::id()));
    match fs::remove_file(&staged) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    symlink(target, &staged)?;
    if let Err(e) = fs::rename(&staged, root.join(CURRENT)) {
        let _ = fs::remove_file(&staged);
        return Err(e);
    }
    fs::File::open(root)?.sync_all()
}

/// Points `current` at a complete agent version with one rename.
pub fn flip(root: &Path, version: &str) -> io::Result<()> {
    check_version_binary(root, version)?;
    flip_link(root, version)
}

/// Points `current` at the verified fixed-path `live` directory with one rename (no-op if `current`
/// already points at `live`).
pub fn flip_live(root: &Path) -> io::Result<()> {
    flip_live_with_owner(root, expected_owner_uid())
}

fn flip_live_with_owner(root: &Path, expected_uid: u32) -> io::Result<()> {
    if live_version_with_owner(root, expected_uid).is_none() {
        return Err(io::Error::other(
            "live directory is missing, untrusted, or does not match its version copy",
        ));
    }
    if current(root)?.as_deref() == Some(LIVE) {
        return Ok(());
    }
    flip_link(root, LIVE)
}

fn ensure_real_dir(path: &Path, expected_uid: u32) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => check_real_dir(path, expected_uid),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o755).create(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            check_real_dir(path, expected_uid)
        }
        Err(err) => Err(err),
    }
}

fn check_not_symlink_if_present(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::other(format!(
            "{} must not be a symlink",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Removes any leftover `.orbit-agent.*.stage` files in `<root>/live/bin/` and leftover
/// `.Orbit Agent.app.*.{stage,old}` directories in `<root>/live/`.
pub fn sweep_live_stages(root: &Path) {
    let live = live_dir(root);
    if let Ok(entries) = fs::read_dir(&live) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with(LIVE_APP_STAGE_PREFIX)
                && (name.ends_with(LIVE_APP_STAGE_SUFFIX) || name.ends_with(LIVE_APP_OLD_SUFFIX))
            {
                let _ = remove_tree(&entry.path());
            }
        }
    }
    let bin_dir = live.join("bin");
    let Ok(entries) = fs::read_dir(&bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(LIVE_STAGE_PREFIX) && name.ends_with(LIVE_STAGE_SUFFIX) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Updates `<root>/live/.orbit-version` and `<root>/live/.orbit-sha256` atomically from
/// `<root>/<version>` without following symlinks.
pub fn sync_live_markers(root: &Path, version: &str) -> io::Result<()> {
    if !valid_version(version) {
        return Err(io::Error::other("invalid agent version"));
    }
    let live = live_dir(root);
    let version_marker = live.join(super::VERSION_MARKER);
    let sha_marker = live.join(super::SHA256_MARKER);
    check_not_symlink_if_present(&version_marker)?;
    check_not_symlink_if_present(&sha_marker)?;
    match marker(root, version, super::SHA256_MARKER) {
        Some(sha) => crate::write_file(&sha_marker, format!("{sha}\n").as_bytes(), 0o644)?,
        None => match fs::remove_file(&sha_marker) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        },
    }
    crate::write_file(&version_marker, format!("{version}\n").as_bytes(), 0o644)?;
    fs::File::open(&live)?.sync_all()
}

/// Candidate target passed to a verification callback during fixed-path live activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyTarget<'a> {
    /// Legacy bare single-file `orbit-agent` executable.
    BareBinary(&'a Path),
    /// Signed `Orbit Agent.app` bundle directory.
    AppBundle(&'a Path),
}

/// Atomically installs `<root>/<version>` (either legacy bare `bin/orbit-agent` or signed
/// `Orbit Agent.app` bundle + `bin/orbit-agent` compatibility symlink) into `<root>/live`,
/// never writing in place, updates `live`'s markers, and points `current -> live`. Returns the
/// verified executable's SHA-256.
pub fn activate_live(
    root: &Path,
    version: &str,
    expected_binary_sha256: Option<&str>,
    mut verify: impl FnMut(&Path) -> Result<(), ToolError>,
) -> Result<String, ToolError> {
    activate_live_with_owner_checked(
        root,
        version,
        expected_binary_sha256,
        expected_owner_uid(),
        |target| match target {
            VerifyTarget::BareBinary(bin) => verify(bin),
            VerifyTarget::AppBundle(app) => verify(app),
        },
    )
}

/// Atomically installs `<root>/<version>` into `<root>/live`, passing a typed [`VerifyTarget`]
/// so callers enforce bare-binary vs app-bundle verification explicitly.
pub fn activate_live_checked(
    root: &Path,
    version: &str,
    expected_binary_sha256: Option<&str>,
    verify: impl FnMut(VerifyTarget<'_>) -> Result<(), ToolError>,
) -> Result<String, ToolError> {
    activate_live_with_owner_checked(
        root,
        version,
        expected_binary_sha256,
        expected_owner_uid(),
        verify,
    )
}

#[cfg(test)]
pub(super) fn activate_live_with_owner(
    root: &Path,
    version: &str,
    expected_binary_sha256: Option<&str>,
    expected_uid: u32,
    mut verify: impl FnMut(&Path) -> Result<(), ToolError>,
) -> Result<String, ToolError> {
    activate_live_with_owner_checked(
        root,
        version,
        expected_binary_sha256,
        expected_uid,
        |target| match target {
            VerifyTarget::BareBinary(bin) => verify(bin),
            VerifyTarget::AppBundle(app) => verify(app),
        },
    )
}

fn check_existing_live_bin_slot(path: &Path, expected_uid: u32) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            check_compat_bin_symlink(path, Some(expected_uid))
        }
        Ok(_) => check_real_file(path, Some(expected_uid), false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn copy_file_nofollow(src: &Path, dst: &Path, mode: u32) -> io::Result<String> {
    let mut src_file = open_nofollow(src)?;
    let src_meta = src_file.metadata()?;
    if !src_meta.is_file() {
        return Err(io::Error::other("source entry is not a regular file"));
    }
    let mut dst_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 1 << 16];
    loop {
        let read = src_file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        dst_file.write_all(&buf[..read])?;
        hasher.update(&buf[..read]);
    }
    dst_file.sync_all()?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn copy_bundle_tree_nofollow(src_dir: &Path, dst_dir: &Path) -> io::Result<()> {
    let src_meta = fs::symlink_metadata(src_dir)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} must be a real directory",
            src_dir.display()
        )));
    }
    fs::DirBuilder::new().mode(0o755).create(dst_dir)?;
    fs::set_permissions(dst_dir, fs::Permissions::from_mode(0o755))?;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let src_child = entry.path();
        let dst_child = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src_child)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::other(format!(
                "app bundle entry {} must not be a symlink",
                src_child.display()
            )));
        }
        if meta.is_dir() {
            copy_bundle_tree_nofollow(&src_child, &dst_child)?;
        } else if meta.is_file() {
            if meta.nlink() != 1 {
                return Err(io::Error::other(format!(
                    "app bundle entry {} must not be hardlinked",
                    src_child.display()
                )));
            }
            let mode = if meta.permissions().mode() & 0o111 != 0 {
                0o755
            } else {
                0o644
            };
            copy_file_nofollow(&src_child, &dst_child, mode)?;
        } else {
            return Err(io::Error::other(format!(
                "app bundle entry {} is not a regular file or directory",
                src_child.display()
            )));
        }
    }
    fs::File::open(dst_dir)?.sync_all()
}

/// Atomically installs `staged` at `live_app` (using APFS `renamex_np(RENAME_SWAP)` on macOS when
/// `live_app` already exists, falling back to move-aside rename otherwise) and cleans up the
/// displaced previous directory.
fn install_app_bundle_dir(live: &Path, staged: &Path, live_app: &Path) -> io::Result<()> {
    match fs::symlink_metadata(live_app) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::rename(staged, live_app)?;
            fs::File::open(live)?.sync_all()
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::other(format!(
                    "{} must be a real directory",
                    live_app.display()
                )));
            }
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::ffi::OsStrExt as _;
                let c_staged = std::ffi::CString::new(staged.as_os_str().as_bytes())
                    .map_err(|_| io::Error::other("staged app path contains NUL"))?;
                let c_live = std::ffi::CString::new(live_app.as_os_str().as_bytes())
                    .map_err(|_| io::Error::other("live app path contains NUL"))?;
                // SAFETY: both pointers are valid NUL-terminated paths on the same filesystem.
                let rc = unsafe {
                    libc::renamex_np(c_staged.as_ptr(), c_live.as_ptr(), libc::RENAME_SWAP)
                };
                if rc == 0 {
                    let _ = remove_tree(staged);
                    return fs::File::open(live)?.sync_all();
                }
                let err = io::Error::last_os_error();
                let raw = err.raw_os_error();
                if raw != Some(libc::ENOTSUP) && raw != Some(libc::EINVAL) {
                    return Err(err);
                }
            }
            let displaced = live.join(format!(
                "{LIVE_APP_STAGE_PREFIX}{}.{}{LIVE_APP_OLD_SUFFIX}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            fs::rename(live_app, &displaced)?;
            if let Err(err) = fs::rename(staged, live_app) {
                let _ = fs::rename(&displaced, live_app);
                return Err(err);
            }
            let _ = remove_tree(&displaced);
            fs::File::open(live)?.sync_all()
        }
        Err(err) => Err(err),
    }
}

fn install_compat_bin_symlink(live_bin_dir: &Path, live_exe: &Path) -> io::Result<()> {
    let staged_link = live_bin_dir.join(format!(
        "{LIVE_STAGE_PREFIX}{}.{}{LIVE_STAGE_SUFFIX}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    symlink(COMPAT_BIN_SYMLINK_TARGET, &staged_link)?;
    if let Err(err) = fs::rename(&staged_link, live_exe) {
        let _ = fs::remove_file(&staged_link);
        return Err(err);
    }
    fs::File::open(live_bin_dir)?.sync_all()
}

pub(super) fn activate_live_with_owner_checked(
    root: &Path,
    version: &str,
    expected_binary_sha256: Option<&str>,
    expected_uid: u32,
    mut verify: impl FnMut(VerifyTarget<'_>) -> Result<(), ToolError>,
) -> Result<String, ToolError> {
    let failed = |what: &str, err: io::Error| {
        ToolError::new("tool.agent_replace_failed", format!("{what}: {err}"))
    };
    let layout = check_version_layout(root, version).map_err(|e| failed("source layout", e))?;
    let source = layout.binary();
    let source_sha = sha256_file_nofollow(source).map_err(|e| failed("source digest", e))?;
    if let Some(expected) = expected_binary_sha256
        && source_sha != expected
    {
        return Err(ToolError::new(
            "tool.agent_replace_failed",
            format!("version {version} binary digest does not match expected signed release"),
        ));
    }

    let live = live_dir(root);
    let live_bin_dir = live.join("bin");
    let live_exe = live_agent(root);
    let live_app = live_app_bundle(root);
    ensure_real_dir(&live, expected_uid).map_err(|e| failed("live dir", e))?;
    ensure_real_dir(&live_bin_dir, expected_uid).map_err(|e| failed("live bin dir", e))?;
    check_existing_live_bin_slot(&live_exe, expected_uid).map_err(|e| failed("live binary", e))?;
    if fs::symlink_metadata(&live_app).is_ok() {
        check_real_dir(&live_app, expected_uid).map_err(|e| failed("live app bundle", e))?;
    }
    sweep_live_stages(root);

    match layout {
        VersionLayout::Bare { binary } => {
            verify(VerifyTarget::BareBinary(&binary))?;
            let staged = live_bin_dir.join(format!(
                "{LIVE_STAGE_PREFIX}{}.{}{LIVE_STAGE_SUFFIX}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            let copy_result = (|| -> Result<String, ToolError> {
                let staged_sha = copy_file_nofollow(&binary, &staged, 0o755)
                    .map_err(|e| failed("copy staged live binary", e))?;
                if staged_sha != source_sha {
                    return Err(ToolError::new(
                        "tool.agent_replace_failed",
                        "staged live binary digest changed during copy",
                    ));
                }
                verify(VerifyTarget::BareBinary(&staged))?;
                fs::rename(&staged, &live_exe).map_err(|e| failed("rename live binary", e))?;
                fs::File::open(&live_bin_dir)
                    .and_then(|d| d.sync_all())
                    .map_err(|e| failed("sync live bin dir", e))?;
                // When rolling back from an Orbit Agent.app bundle to a legacy bare binary,
                // atomically move the displaced app bundle aside before removing it.
                if fs::symlink_metadata(&live_app).is_ok() {
                    let displaced = live.join(format!(
                        "{LIVE_APP_STAGE_PREFIX}{}.{}{LIVE_APP_OLD_SUFFIX}",
                        std::process::id(),
                        Uuid::new_v4().simple()
                    ));
                    fs::rename(&live_app, &displaced)
                        .map_err(|e| failed("retire live app bundle", e))?;
                    let _ = remove_tree(&displaced);
                }
                sync_live_markers(root, version).map_err(|e| failed("live markers", e))?;
                flip_live_with_owner(root, expected_uid)
                    .map_err(|e| failed("flip current to live", e))?;
                Ok(staged_sha)
            })();
            if copy_result.is_err() {
                let _ = fs::remove_file(&staged);
            }
            copy_result
        }
        VersionLayout::AppBundle { app_dir, .. } => {
            verify(VerifyTarget::AppBundle(&app_dir))?;
            let staged_app = live.join(format!(
                "{LIVE_APP_STAGE_PREFIX}{}.{}{LIVE_APP_STAGE_SUFFIX}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            let copy_result = (|| -> Result<String, ToolError> {
                copy_bundle_tree_nofollow(&app_dir, &staged_app)
                    .map_err(|e| failed("stage live app bundle", e))?;
                let staged_exe = staged_app.join("Contents/MacOS/orbit-agent");
                let staged_sha = sha256_file_nofollow(&staged_exe)
                    .map_err(|e| failed("staged app digest", e))?;
                if staged_sha != source_sha {
                    return Err(ToolError::new(
                        "tool.agent_replace_failed",
                        "staged live app bundle binary digest changed during copy",
                    ));
                }
                verify(VerifyTarget::AppBundle(&staged_app))?;
                install_app_bundle_dir(&live, &staged_app, &live_app)
                    .map_err(|e| failed("install live app bundle", e))?;
                install_compat_bin_symlink(&live_bin_dir, &live_exe)
                    .map_err(|e| failed("install live compat symlink", e))?;
                sync_live_markers(root, version).map_err(|e| failed("live markers", e))?;
                flip_live_with_owner(root, expected_uid)
                    .map_err(|e| failed("flip current to live", e))?;
                Ok(staged_sha)
            })();
            if copy_result.is_err() {
                let _ = remove_tree(&staged_app);
            }
            copy_result
        }
    }
}

/// Whether `<root>/<a>` and `<root>/<b>` both exist and are the same folder (same device and inode). On a
/// case-insensitive file system `V1` and `v1` name one folder; a link can alias one too.
pub fn same_folder(root: &Path, a: &str, b: &str) -> bool {
    match (fs::metadata(root.join(a)), fs::metadata(root.join(b))) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// The SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(fs::File::open(path)?)
}

fn sha256_file_nofollow(path: &Path) -> io::Result<String> {
    let file = open_nofollow(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    sha256_reader(file)
}

fn sha256_reader(mut file: fs::File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Builds `<root>/<version>` from `binary` (moved, mode 0755) as its agent and `markers` as files.
/// The folder is built under a staging name and renamed last, so a version that exists is
/// complete. A `<version>` that exists already is replaced; the caller never builds the version
/// `current` points at.
pub fn build(
    root: &Path,
    version: &str,
    binary: &Path,
    markers: &[(&str, &str)],
) -> io::Result<()> {
    if !valid_version(version) {
        return Err(io::Error::other("invalid agent version"));
    }
    let stage = root.join(format!(".{version}.stage"));
    remove_tree(&stage)?;
    let result = (|| {
        fs::create_dir_all(stage.join("bin"))?;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(stage.join("bin"), fs::Permissions::from_mode(0o755))?;
        let agent = stage.join(AGENT);
        fs::rename(binary, &agent)?;
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755))?;
        fs::File::open(&agent)?.sync_all()?;
        for (name, value) in markers {
            crate::write_file(&stage.join(name), format!("{value}\n").as_bytes(), 0o644)?;
        }
        let target = root.join(version);
        remove_tree(&target)?;
        fs::rename(&stage, &target)?;
        fs::File::open(root)?.sync_all()
    })();
    if result.is_err() {
        let _ = remove_tree(&stage);
    }
    result
}

/// Builds `<root>/<version>` from an unpacked `Orbit Agent.app` bundle directory (moved in),
/// creates the backward-compatibility relative symlink `<stage>/bin/orbit-agent -> ../Orbit Agent.app/Contents/MacOS/orbit-agent`,
/// and writes `markers`. Atomic via staging rename, matching [`build`].
pub fn build_app_bundle(
    root: &Path,
    version: &str,
    app_dir: &Path,
    markers: &[(&str, &str)],
) -> io::Result<()> {
    if !valid_version(version) {
        return Err(io::Error::other("invalid agent version"));
    }
    let stage = root.join(format!(".{version}.stage"));
    remove_tree(&stage)?;
    let result = (|| {
        fs::create_dir_all(stage.join("bin"))?;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(stage.join("bin"), fs::Permissions::from_mode(0o755))?;
        let staged_app = stage.join(APP_BUNDLE_NAME);
        fs::rename(app_dir, &staged_app)?;
        let staged_exe = check_app_bundle_tree(&staged_app, None)?;
        fs::set_permissions(&staged_exe, fs::Permissions::from_mode(0o755))?;
        fs::File::open(&staged_exe)?.sync_all()?;
        symlink(COMPAT_BIN_SYMLINK_TARGET, stage.join(AGENT))?;
        for (name, value) in markers {
            crate::write_file(&stage.join(name), format!("{value}\n").as_bytes(), 0o644)?;
        }
        let target = root.join(version);
        remove_tree(&target)?;
        fs::rename(&stage, &target)?;
        fs::File::open(root)?.sync_all()
    })();
    if result.is_err() {
        let _ = remove_tree(&stage);
    }
    result
}

/// The version folder `exe` sits in, checking both `root`/`exe` directly and their canonicalized
/// paths so symlinks (such as `current` or platform temp-dir aliases) still match.
pub fn version_for_root(root: &Path, exe: &Path) -> Option<String> {
    if let Some(version) = version_of(root, exe) {
        return Some(version);
    }
    let root = fs::canonicalize(root).ok()?;
    let exe = fs::canonicalize(exe).ok()?;
    version_of(&root, &exe)
}

/// Removes older `<root>/<version>` folders not listed in `keep`.
///
/// Only genuine agent version directories (valid version name, directory, containing
/// `bin/orbit-agent`) are considered; `current`, hidden staging/fetch directories, regular files,
/// symlinks, and unrelated directories are left untouched. Per-entry removal errors are logged and
/// skipped so pruning stays best-effort.
pub fn prune(root: &Path, keep: &BTreeSet<String>) -> io::Result<Vec<String>> {
    let mut removed = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(%err, root = %root.display(), "could not read entry while pruning agent versions");
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                tracing::warn!(%err, path = %entry.path().display(), "could not stat entry while pruning agent versions");
                continue;
            }
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_version(&name) || keep.contains(&name) {
            continue;
        }
        let path = entry.path();
        if !path.join(AGENT).is_file() && !path.join(APP_BUNDLE_AGENT).is_file() {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => removed.push(name),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    %err,
                    version = %name,
                    path = %path.display(),
                    "could not remove superseded agent version"
                );
            }
        }
    }
    removed.sort();
    Ok(removed)
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("orbit-runtime-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn version_names() {
        for ok in ["v1", "0.1.0", "ed9bcf9", "2026.12.07+abc", "a_b-c"] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "",
            "current",
            "CURRENT",
            "Current",
            "live",
            "LIVE",
            "Live",
            ".v1",
            "-v1",
            "a/b",
            "a b",
            "..",
            &"a".repeat(65),
        ] {
            assert!(!valid_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn activate_live_replaces_inode_atomically_enforces_symlink_owner_and_mode_safety() {
        let root = root();
        for (ver, body, sha) in [
            ("v1", "signed v1 binary", "1".repeat(64)),
            ("v2", "signed v2 binary", "2".repeat(64)),
        ] {
            let src = root.join(format!(".{ver}.src"));
            fs::write(&src, body).unwrap();
            build(
                &root,
                ver,
                &src,
                &[(".orbit-version", ver), (".orbit-sha256", &sha)],
            )
            .unwrap();
        }
        flip(&root, "v1").unwrap();
        assert!(awaiting_fixed_path(&root, &agent(&root, "v1")));
        assert!(!awaiting_fixed_path(
            &root,
            Path::new("/usr/local/bin/orbit-agent")
        ));

        // Activate v1 into fixed `live` directory.
        let v1_sha = sha256_file(&agent(&root, "v1")).unwrap();
        let activated = activate_live(&root, "v1", Some(&v1_sha), |_| Ok(())).unwrap();
        assert_eq!(activated, v1_sha);
        assert_eq!(current(&root).unwrap().as_deref(), Some(LIVE));
        assert!(
            !fs::symlink_metadata(live_dir(&root))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !fs::symlink_metadata(live_agent(&root))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(live_version(&root).as_deref(), Some("v1"));
        assert_eq!(
            inspect_running(&root, &root.join("current").join(AGENT)),
            Some(RunningBinary::Live {
                version: "v1".into()
            })
        );
        assert!(!awaiting_fixed_path(
            &root,
            &root.join("current").join(AGENT)
        ));

        // Hold an open file descriptor to v1's live binary and record its inode; activating v2
        // must replace the directory entry with a new inode and never write in place.
        let mut old_fd = fs::File::open(live_agent(&root)).unwrap();
        let old_ino = old_fd.metadata().unwrap().ino();
        let v2_sha = sha256_file(&agent(&root, "v2")).unwrap();
        activate_live(&root, "v2", Some(&v2_sha), |_| Ok(())).unwrap();
        let new_ino = fs::symlink_metadata(live_agent(&root)).unwrap().ino();
        assert_ne!(old_ino, new_ino, "live binary must not be written in place");
        let mut old_bytes = String::new();
        old_fd.read_to_string(&mut old_bytes).unwrap();
        assert_eq!(old_bytes, "signed v1 binary");
        assert_eq!(
            fs::read_to_string(live_agent(&root)).unwrap(),
            "signed v2 binary"
        );
        assert_eq!(live_version(&root).as_deref(), Some("v2"));
        assert_eq!(live_marker(&root, ".orbit-sha256"), Some("2".repeat(64)));

        // Wrong owner UID is refused for both inspection and activation.
        let wrong_uid = expected_owner_uid().wrapping_add(1);
        assert_eq!(live_version_with_owner(&root, wrong_uid), None);
        assert!(activate_live_with_owner(&root, "v1", None, wrong_uid, |_| Ok(())).is_err());

        // Group/world-writable live directory is refused.
        fs::set_permissions(live_dir(&root), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(live_version(&root), None);
        assert!(activate_live(&root, "v1", None, |_| Ok(())).is_err());
        fs::set_permissions(live_dir(&root), fs::Permissions::from_mode(0o755)).unwrap();

        // Tampered live binary digest fails closed.
        let tampered = live_dir(&root).join("bin/.tampered");
        fs::write(&tampered, "wrong bytes").unwrap();
        fs::set_permissions(&tampered, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&tampered, live_agent(&root)).unwrap();
        assert_eq!(live_version(&root), None);
        assert_eq!(inspect_running(&root, &live_agent(&root)), None);

        // Symlinked `live` directory is refused.
        fs::remove_dir_all(live_dir(&root)).unwrap();
        symlink("v2", live_dir(&root)).unwrap();
        assert!(!is_live_exe_path(&root, &live_agent(&root)));
        assert_eq!(live_version(&root), None);
        assert!(activate_live(&root, "v2", None, |_| Ok(())).is_err());

        // Prune never deletes `live` (real dir) even when not in `keep`.
        fs::remove_file(live_dir(&root)).unwrap();
        activate_live(&root, "v2", Some(&v2_sha), |_| Ok(())).unwrap();
        let removed = prune(&root, &BTreeSet::from(["v2".into()])).unwrap();
        assert_eq!(removed, ["v1"]);
        assert!(live_dir(&root).is_dir());
        assert_eq!(live_version(&root).as_deref(), Some("v2"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_running_version_comes_from_the_binary_path() {
        let root = Path::new("/opt/orbit-agent");
        assert_eq!(
            version_of(root, Path::new("/opt/orbit-agent/v7/bin/orbit-agent")),
            Some("v7".into())
        );
        for other in [
            "/usr/local/bin/orbit-agent",
            "/opt/orbit-agent/current/bin/orbit-agent",
            "/opt/orbit-agent/v7/orbit-agent",
            "/opt/orbit-agent/v7/bin/other",
            "/opt/orbit-agent-x/v7/bin/orbit-agent",
        ] {
            assert_eq!(version_of(root, Path::new(other)), None, "{other}");
        }
    }

    #[test]
    fn a_new_version_holds_its_own_agent_and_markers_and_does_not_flip() {
        let root = root();
        fs::create_dir_all(root.join("v1/bin")).unwrap();
        fs::write(root.join("v1").join(AGENT), "old agent").unwrap();
        fs::set_permissions(agent(&root, "v1"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("v1/.orbit-sha256"), "v1sha\n").unwrap();
        flip(&root, "v1").unwrap();

        let download = root.join(".v2.download");
        fs::write(&download, "new agent").unwrap();
        build(&root, "v2", &download, &[(".orbit-sha256", "abc")]).unwrap();

        let new = root.join("v2");
        assert_eq!(fs::read_to_string(new.join(AGENT)).unwrap(), "new agent");
        assert_eq!(
            fs::read_to_string(root.join("v1").join(AGENT)).unwrap(),
            "old agent"
        );
        assert_eq!(
            fs::metadata(new.join(AGENT)).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let mut names: Vec<_> = fs::read_dir(&new)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [".orbit-sha256", "bin"]);
        assert_eq!(marker(&root, "v2", ".orbit-sha256").as_deref(), Some("abc"));
        assert_eq!(
            marker(&root, "v1", ".orbit-sha256").as_deref(),
            Some("v1sha")
        );
        assert!(!download.exists());
        assert!(!root.join(".v2.stage").exists());
        assert_eq!(current(&root).unwrap().as_deref(), Some("v1"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_version_that_exists_and_is_not_current_is_built_again() {
        let root = root();
        fs::create_dir_all(root.join("v2/bin")).unwrap();
        fs::write(root.join("v2").join(AGENT), "broken").unwrap();
        fs::write(root.join("v2/stale"), "stale").unwrap();
        let download = root.join(".v2.download");
        fs::write(&download, "v2").unwrap();
        build(&root, "v2", &download, &[]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("v2").join(AGENT)).unwrap(),
            "v2"
        );
        assert!(!root.join("v2/stale").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_first_version_needs_no_current() {
        let root = root();
        let download = root.join(".v1.download");
        fs::write(&download, "first").unwrap();
        build(&root, "v1", &download, &[]).unwrap();
        assert_eq!(current(&root).unwrap(), None);
        assert_eq!(fs::read_to_string(agent(&root, "v1")).unwrap(), "first");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flip_requires_a_usable_target_and_keeps_the_live_agent_on_failure() {
        let root = root();
        for version in ["v1", "v2"] {
            let download = root.join(".download");
            fs::write(&download, version).unwrap();
            build(&root, version, &download, &[]).unwrap();
        }
        flip(&root, "v1").unwrap();
        flip(&root, "v2").unwrap();
        fs::remove_file(agent(&root, "v1")).unwrap();

        assert!(flip(&root, "v1").is_err());
        assert_eq!(current(&root).unwrap().as_deref(), Some("v2"));
        assert_eq!(
            fs::read_to_string(root.join("current").join(AGENT)).unwrap(),
            "v2"
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn digest_of_a_file() {
        let root = root();
        fs::write(root.join("f"), "abc").unwrap();
        assert_eq!(
            sha256_file(&root.join("f")).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prune_deletes_older_versions_and_ignores_kept_and_non_version_entries() {
        let root = root();
        for version in ["v1", "v2", "v3", "v4"] {
            let download = root.join(".download");
            fs::write(&download, version).unwrap();
            build(&root, version, &download, &[]).unwrap();
        }
        flip(&root, "v4").unwrap();
        // Non-version entries that must never be touched.
        fs::write(root.join("README"), "keep").unwrap();
        fs::create_dir_all(root.join(".v5.stage")).unwrap();
        fs::create_dir_all(root.join("notes")).unwrap();
        symlink("v4", root.join("alias")).unwrap();

        let keep = BTreeSet::from(["v4".into(), "v3".into()]);
        let removed = prune(&root, &keep).unwrap();
        assert_eq!(removed, ["v1", "v2"]);
        assert!(!root.join("v1").exists());
        assert!(!root.join("v2").exists());
        assert!(root.join("v3").is_dir());
        assert!(root.join("v4").is_dir());
        assert_eq!(current(&root).unwrap().as_deref(), Some("v4"));
        assert!(root.join("README").is_file());
        assert!(root.join(".v5.stage").is_dir());
        assert!(root.join("notes").is_dir());
        assert!(root.join("alias").is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    fn make_staged_app(root: &Path, tag: &str, body: &str) -> PathBuf {
        let app = root.join(format!(".{tag}.app"));
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        let exe = app.join("Contents/MacOS/orbit-agent");
        fs::write(&exe, body).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            "<plist version=\"1.0\"><dict/></plist>\n",
        )
        .unwrap();
        fs::write(app.join("Contents/Resources/Orbit.icns"), b"icns-data").unwrap();
        // The bundle must not be group- or world-writable, whatever the umask the test runs under (a task check runs
        // with 002).
        for dir in ["", "Contents", "Contents/MacOS", "Contents/Resources"] {
            fs::set_permissions(app.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
        }
        for file in ["Contents/Info.plist", "Contents/Resources/Orbit.icns"] {
            fs::set_permissions(app.join(file), fs::Permissions::from_mode(0o644)).unwrap();
        }
        app
    }

    #[test]
    fn app_bundle_transition_bare_to_bundle_upgrade_and_rollback_to_bare() {
        let root = root();
        // v1: legacy bare binary
        let v1_src = root.join(".v1.src");
        fs::write(&v1_src, "bare v1 binary").unwrap();
        build(
            &root,
            "v1",
            &v1_src,
            &[(".orbit-version", "v1"), (".orbit-sha256", &"1".repeat(64))],
        )
        .unwrap();

        // v2 & v3: Orbit Agent.app bundles
        for (ver, body, sha_char) in [
            ("v2", "bundle v2 binary", "2"),
            ("v3", "bundle v3 binary", "3"),
        ] {
            let staged = make_staged_app(&root, ver, body);
            build_app_bundle(
                &root,
                ver,
                &staged,
                &[
                    (".orbit-version", ver),
                    (".orbit-sha256", &sha_char.repeat(64)),
                ],
            )
            .unwrap();
            assert_eq!(
                fs::read_link(agent(&root, ver)).unwrap(),
                Path::new(COMPAT_BIN_SYMLINK_TARGET)
            );
            assert_eq!(fs::read_to_string(agent(&root, ver)).unwrap(), body);
            assert_eq!(
                version_of(&root, &app_bundle_agent(&root, ver)).as_deref(),
                Some(ver)
            );
        }

        // Start on live bare v1.
        let v1_sha = sha256_file(&agent(&root, "v1")).unwrap();
        activate_live(&root, "v1", Some(&v1_sha), |_| Ok(())).unwrap();
        assert!(!live_has_app_bundle(&root));
        assert_eq!(live_version(&root).as_deref(), Some("v1"));
        assert!(is_live_exe_path(&root, &live_agent(&root)));

        // Transition bare v1 -> app bundle v2 (keeping open fd on bare v1).
        let mut bare_fd = fs::File::open(live_agent(&root)).unwrap();
        let v2_sha = sha256_file(&app_bundle_agent(&root, "v2")).unwrap();
        activate_live(&root, "v2", Some(&v2_sha), |_| Ok(())).unwrap();
        assert!(live_has_app_bundle(&root));
        assert_eq!(live_version(&root).as_deref(), Some("v2"));
        assert_eq!(
            fs::read_link(live_agent(&root)).unwrap(),
            Path::new(COMPAT_BIN_SYMLINK_TARGET)
        );
        assert!(is_live_exe_path(&root, &live_app_bundle_agent(&root)));
        assert!(is_live_exe_path(&root, &live_agent(&root)));
        assert!(is_live_exe_path(
            &root,
            &root.join("current").join(APP_BUNDLE_AGENT)
        ));
        assert!(is_live_exe_path(&root, &root.join("current").join(AGENT)));
        assert_eq!(
            inspect_running(&root, &root.join("current").join(APP_BUNDLE_AGENT)),
            Some(RunningBinary::Live {
                version: "v2".into()
            })
        );
        let mut bare_bytes = String::new();
        bare_fd.read_to_string(&mut bare_bytes).unwrap();
        assert_eq!(bare_bytes, "bare v1 binary");

        // Upgrade app bundle v2 -> app bundle v3 (new inode, old fd stays readable).
        let mut v2_fd = fs::File::open(live_app_bundle_agent(&root)).unwrap();
        let v2_ino = v2_fd.metadata().unwrap().ino();
        let v3_sha = sha256_file(&app_bundle_agent(&root, "v3")).unwrap();
        activate_live(&root, "v3", Some(&v3_sha), |_| Ok(())).unwrap();
        assert!(live_has_app_bundle(&root));
        assert_eq!(live_version(&root).as_deref(), Some("v3"));
        let v3_ino = fs::symlink_metadata(live_app_bundle_agent(&root))
            .unwrap()
            .ino();
        assert_ne!(
            v2_ino, v3_ino,
            "bundle upgrade must replace executable inode"
        );
        let mut v2_bytes = String::new();
        v2_fd.read_to_string(&mut v2_bytes).unwrap();
        assert_eq!(v2_bytes, "bundle v2 binary");
        assert_eq!(
            fs::read_to_string(live_app_bundle_agent(&root)).unwrap(),
            "bundle v3 binary"
        );

        // Rollback app bundle v3 -> legacy bare v1.
        activate_live(&root, "v1", Some(&v1_sha), |_| Ok(())).unwrap();
        assert!(!live_has_app_bundle(&root));
        assert!(!live_app_bundle(&root).exists());
        assert!(
            !fs::symlink_metadata(live_agent(&root))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(live_version(&root).as_deref(), Some("v1"));
        assert_eq!(
            fs::read_to_string(live_agent(&root)).unwrap(),
            "bare v1 binary"
        );
        assert!(is_live_exe_path(&root, &live_agent(&root)));

        fs::remove_dir_all(root).unwrap();
    }
}
