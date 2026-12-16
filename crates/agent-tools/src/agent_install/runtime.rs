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

/// The agent's path inside a version or `live` folder.
pub const AGENT: &str = "bin/orbit-agent";
/// The stable active symlink name inside `<root>`.
pub const CURRENT: &str = "current";
/// The fixed-path active directory name inside `<root>` on macOS.
pub const LIVE: &str = "live";
const LIVE_STAGE_PREFIX: &str = ".orbit-agent.";
const LIVE_STAGE_SUFFIX: &str = ".stage";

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

/// The version folder `exe` sits in, when `exe` is `<root>/<version>/bin/orbit-agent`.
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
        _ => None,
    }
}

/// Whether `exe` has path components `<root>/live/bin/orbit-agent` (pure component check).
fn has_live_components(root: &Path, exe: &Path) -> bool {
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

/// Whether `exe` resolves to the real fixed path `<root>/live/bin/orbit-agent` (never a symlink).
pub fn is_live_exe_path(root: &Path, exe: &Path) -> bool {
    let live = live_dir(root);
    let live_bin = live.join("bin");
    let live_exe = live_agent(root);
    let real_on_disk = fs::symlink_metadata(&live)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && fs::symlink_metadata(&live_bin).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && fs::symlink_metadata(&live_exe)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());
    if !real_on_disk {
        return false;
    }
    if has_live_components(root, exe) {
        return true;
    }
    let Ok(canon_root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(canon_exe) = fs::canonicalize(exe) else {
        return false;
    };
    has_live_components(&canon_root, &canon_exe)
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

fn check_version_binary(root: &Path, version: &str) -> io::Result<PathBuf> {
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
    let binary = agent(root, version);
    check_real_file(&binary, None, true)?;
    Ok(binary)
}

/// Validates `<root>/live` and returns its active version when `live`, `live/bin`, and
/// `live/bin/orbit-agent` are real, properly owned, non-group/world-writable, `live/.orbit-version`
/// names a valid immutable version folder, and `live/bin/orbit-agent`'s digest matches
/// `<root>/<version>/bin/orbit-agent`.
pub fn live_version(root: &Path) -> Option<String> {
    live_version_with_owner(root, expected_owner_uid())
}

pub(super) fn live_version_with_owner(root: &Path, expected_uid: u32) -> Option<String> {
    let live = live_dir(root);
    check_real_dir(&live, expected_uid).ok()?;
    check_real_dir(&live.join("bin"), expected_uid).ok()?;
    let live_exe = live_agent(root);
    check_real_file(&live_exe, Some(expected_uid), true).ok()?;
    let version = live_marker(root, super::VERSION_MARKER)?;
    let version_exe = check_version_binary(root, &version).ok()?;
    let live_sha = sha256_file_nofollow(&live_exe).ok()?;
    let version_sha = sha256_file_nofollow(&version_exe).ok()?;
    (live_sha == version_sha).then_some(version)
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

/// Removes any leftover `.orbit-agent.*.stage` files in `<root>/live/bin/`.
pub fn sweep_live_stages(root: &Path) {
    let bin_dir = live_dir(root).join("bin");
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

/// Atomically installs `<root>/<version>/bin/orbit-agent` into the real fixed directory
/// `<root>/live/bin/orbit-agent` (creating a brand-new staged inode and renaming it over
/// `live/bin/orbit-agent`, never writing in place), updates `live`'s markers, and points
/// `current -> live`. Returns the verified binary's SHA-256.
pub fn activate_live(
    root: &Path,
    version: &str,
    expected_binary_sha256: Option<&str>,
    verify: impl FnMut(&Path) -> Result<(), ToolError>,
) -> Result<String, ToolError> {
    activate_live_with_owner(
        root,
        version,
        expected_binary_sha256,
        expected_owner_uid(),
        verify,
    )
}

pub(super) fn activate_live_with_owner(
    root: &Path,
    version: &str,
    expected_binary_sha256: Option<&str>,
    expected_uid: u32,
    mut verify: impl FnMut(&Path) -> Result<(), ToolError>,
) -> Result<String, ToolError> {
    let failed = |what: &str, err: io::Error| {
        ToolError::new("tool.agent_replace_failed", format!("{what}: {err}"))
    };
    let source = check_version_binary(root, version).map_err(|e| failed("source binary", e))?;
    let source_sha = sha256_file_nofollow(&source).map_err(|e| failed("source digest", e))?;
    if let Some(expected) = expected_binary_sha256
        && source_sha != expected
    {
        return Err(ToolError::new(
            "tool.agent_replace_failed",
            format!("version {version} binary digest does not match expected signed release"),
        ));
    }
    verify(&source)?;

    let live = live_dir(root);
    let live_bin_dir = live.join("bin");
    let live_exe = live_agent(root);
    ensure_real_dir(&live, expected_uid).map_err(|e| failed("live dir", e))?;
    ensure_real_dir(&live_bin_dir, expected_uid).map_err(|e| failed("live bin dir", e))?;
    if fs::symlink_metadata(&live_exe).is_ok() {
        check_real_file(&live_exe, Some(expected_uid), false)
            .map_err(|e| failed("live binary", e))?;
    }
    sweep_live_stages(root);

    let staged = live_bin_dir.join(format!(
        "{LIVE_STAGE_PREFIX}{}.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple(),
        LIVE_STAGE_SUFFIX.trim_start_matches('.')
    ));
    let copy_result = (|| -> Result<String, ToolError> {
        let mut src = open_nofollow(&source).map_err(|e| failed("open source", e))?;
        let src_meta = src.metadata().map_err(|e| failed("stat source", e))?;
        if !src_meta.is_file() {
            return Err(ToolError::new(
                "tool.agent_replace_failed",
                "source binary is not a regular file",
            ));
        }
        let mut dst = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&staged)
            .map_err(|e| failed("create staged live binary", e))?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .map_err(|e| failed("chmod staged live binary", e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0_u8; 1 << 16];
        loop {
            let read = src
                .read(&mut buf)
                .map_err(|e| failed("read source binary", e))?;
            if read == 0 {
                break;
            }
            dst.write_all(&buf[..read])
                .map_err(|e| failed("write staged live binary", e))?;
            hasher.update(&buf[..read]);
        }
        dst.sync_all()
            .map_err(|e| failed("sync staged live binary", e))?;
        drop(dst);
        let staged_sha: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if staged_sha != source_sha {
            return Err(ToolError::new(
                "tool.agent_replace_failed",
                "staged live binary digest changed during copy",
            ));
        }
        verify(&staged)?;
        fs::rename(&staged, &live_exe).map_err(|e| failed("rename live binary", e))?;
        fs::File::open(&live_bin_dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| failed("sync live bin dir", e))?;
        sync_live_markers(root, version).map_err(|e| failed("live markers", e))?;
        flip_live_with_owner(root, expected_uid).map_err(|e| failed("flip current to live", e))?;
        Ok(staged_sha)
    })();
    if copy_result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    copy_result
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
        if !path.join(AGENT).is_file() {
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
}
