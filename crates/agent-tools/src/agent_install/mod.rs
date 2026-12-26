//! The agent Tool: the agent installs and updates itself as the core Tool `orbit-agent` (manager
//! `agent`). It comes through `tool.install`, `tool.update` and `tool.converge` with the release
//! Tools' pin (`release: {url, sha256, source}`), and `tool.remove` refuses it (`tool.core`).
//!
//! 1. [`write`] downloads the pinned tarball, checks its SHA-256 before unpacking it, and builds
//!    the next version `/opt/<prefix>-agent/<version>` next to the running version
//!    ([`runtime::build`]).
//! 2. Once the action's result is journaled and its receipt sent, the order consumer starts the swap ([`start`]) in its
//!    own job, from the running version's binary: the transient unit `<prefix>-agent-install.service` on Linux
//!    ([`systemd`]), the one-shot LaunchDaemon `<unit>-install` on macOS ([`launchd`]). The swap ([`swap`]) flips
//!    `current`, restarts the agent, and flips back when the new agent does not come up.
//!
//! Both platforms share the layout (`<root>/<version>/bin/orbit-agent`, `current -> <version>`, the markers), the pin
//! check, the download and unpack ([`crate::tarball`]), the plan and record files and the swap's state machine. Only how
//! the agent's service manager is asked to start, restart and report the agent differs.
//!
//! The heartbeat reports the outcome: `runtime_version` names the version that runs, `sha256` its
//! binary, and `install` the swap's record ([`record_path`]).
//!
//! Ported from the old agent's `commands/agent.rs` (`agent.install`): the pinned digest, the
//! unchanged answer for a pin already in place, the busy refusal and the health-checked rollback.
//! Orbit fetched the binary from its Swamp node over SSH (`workflow-fleet-release-node.yaml`,
//! `observer_fetch`); here the agent fetches it itself, as the release Tools do
//! ([`crate::release`]).

#[cfg(target_os = "macos")]
pub mod launchd;
#[cfg(any(target_os = "macos", test))]
pub mod macos_signature;
pub mod runtime;
pub mod swap;
#[cfg(target_os = "linux")]
mod systemd;

#[cfg(target_os = "macos")]
use launchd as platform;
#[cfg(target_os = "linux")]
use systemd as platform;

#[cfg(target_os = "macos")]
pub use launchd::start;
#[cfg(target_os = "linux")]
pub use systemd::{ProxyHandover, start, under_systemd};

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use ::zip::ZipArchive;
use ::zip::read::{ArchiveOffset, Config as ZipConfig, ZipReadOptions};
use chrono::{DateTime, Utc};
use orbit_host::System;
use orbit_proto::macos_signing::{MAX_ARCHIVE_BYTES, MAX_ARCHIVE_ENTRIES, MAX_EXTRACTED_BYTES};
use orbit_proto::{InstallOutcome, InstallRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{ToolError, ToolInput, tarball, write_file};

/// The legacy agent Tool's manager.
pub const MANAGER: &str = "agent";
/// The unified Orbit Tool manager accepted alongside [`MANAGER`] for [`PACKAGE`].
pub const ORBIT_MANAGER: &str = "orbit";
/// The agent Tool's package.
pub const PACKAGE: &str = "orbit-agent";
/// The release manifest component the agent Tool installs (`agent-<platform>` entries), and its name before the rename,
/// which stored pins still have.
pub const COMPONENTS: &[&str] = &["agent", "technician"];
/// The argument that starts the binary as the swap: `orbit-agent agent-install-swap <plan>`.
pub const SWAP_ARG: &str = "agent-install-swap";
const VERSION_MARKER: &str = ".orbit-version";
const SHA256_MARKER: &str = ".orbit-sha256";

/// What the observer writes after each heartbeat it published; the swap reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub pid: u32,
    pub runtime_version: Option<String>,
    pub sent_at: DateTime<Utc>,
    /// SHA-256 of the running agent binary, as lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Canonicalized executable path of the running agent process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<PathBuf>,
}

/// The observer's health file in the agent's state folder.
pub fn health_path(state: &Path) -> PathBuf {
    state.join("heartbeat.json")
}

/// The last swap's record in the agent's state folder.
pub fn record_path(state: &Path) -> PathBuf {
    state.join("agent-install.json")
}

/// The swap plan file for one install, keyed by its id, so two installs never share a plan.
pub fn plan_path(state: &Path, id: Uuid) -> PathBuf {
    state.join(format!("{PLAN_PREFIX}{}.json", id.simple()))
}

const PLAN_PREFIX: &str = "agent-install-plan-";
/// The single shared plan file older agents wrote; swept like an orphan.
const LEGACY_PLAN: &str = "agent-install-plan.json";
/// A plan file older than this belongs to no swap: a swap reads its plan when it starts and ends
/// within minutes.
const ORPHAN_PLAN_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Removes plan files no swap can still need: the legacy shared plan file and per-plan files
/// older than [`ORPHAN_PLAN_AGE`]. A fresh plan file may belong to a swap about to start, so it
/// stays. Returns the removed files.
pub fn sweep_plans(state: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(state) else {
        return Vec::new();
    };
    let now = std::time::SystemTime::now();
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let plan = name.starts_with(PLAN_PREFIX) && name.ends_with(".json");
        if !plan && name != LEGACY_PLAN {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= ORPHAN_PLAN_AGE);
        if (name == LEGACY_PLAN || old) && fs::remove_file(entry.path()).is_ok() {
            removed.push(entry.path());
        }
    }
    removed
}

/// Removes one plan file; a missing file is fine.
pub fn remove_plan(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%err, path = %path.display(), "could not remove the agent install plan");
    }
}

/// Writes `value` as JSON (mode 0600) under a new name, then renames it over `path`.
pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_file(path, &serde_json::to_vec(value)?, 0o600)
}

/// The refusal of `tool.remove` and of any turn-off of the agent Tool.
pub fn core_refusal() -> ToolError {
    ToolError::new(
        "tool.core",
        "orbit-agent is the core Tool; it cannot be removed or turned off",
    )
}

/// Whether a `(manager, package)` pair targets the agent Tool (`("agent", _)` or
/// `("orbit", "orbit-agent")`). Keeping `("agent", _)` preserves the existing agent package
/// validation error for invalid packages under the legacy manager.
pub fn is_agent_target(manager: &str, package: &str) -> bool {
    manager == MANAGER || (manager == ORBIT_MANAGER && package == PACKAGE)
}

/// Whether a Tool is the agent Tool.
pub fn is_agent(input: &ToolInput) -> bool {
    is_agent_target(&input.manager, &input.package)
}

/// One agent write at a time in this agent; [`ACTIVE_SWAP`] holds the guard across the window
/// between `write` preparing a plan and the swap unit starting (or being abandoned).
static BUSY: Mutex<()> = Mutex::new(());
static ACTIVE_SWAP: Mutex<Option<Uuid>> = Mutex::new(None);

fn active_swap() -> std::sync::MutexGuard<'static, Option<Uuid>> {
    ACTIVE_SWAP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Releases the in-process swap guard for `id` once its swap was abandoned or its restart wait
/// expired without restarting this process.
pub fn release_swap(id: Uuid) {
    let mut active = active_swap();
    if *active == Some(id) {
        *active = None;
    }
}

thread_local! {
    /// The swap a write on this thread prepared; the executor starts it after the answer is sent.
    static PENDING: RefCell<Option<swap::Plan>> = const { RefCell::new(None) };
}

/// The swap the last action on this thread prepared, if any. Clears it.
pub fn take_pending() -> Option<swap::Plan> {
    PENDING.with(|p| p.borrow_mut().take())
}

/// Where the agent Tool lives on this node.
#[derive(Debug, Clone)]
pub struct Node {
    /// The agent's own folder: `/opt/<prefix>-agent` on Linux, `/opt/orbit-agent` on macOS.
    pub runtime: PathBuf,
    /// The agent's service: its systemd unit, or its LaunchDaemon label.
    pub unit: String,
    pub state: PathBuf,
    /// The swap's own job: the transient unit `<prefix>-agent-install` on Linux, the one-shot LaunchDaemon
    /// `<unit>-install` on macOS.
    pub swap_unit: String,
}

/// The checked parts of an agent Tool.
struct Pin<'a> {
    version: &'a str,
    release: &'a tarball::ReleaseInput,
}

fn pin(input: &ToolInput) -> Result<Pin<'_>, ToolError> {
    if input.package != PACKAGE {
        return Err(ToolError::new(
            "tool.package_invalid",
            format!("the agent manager writes only {PACKAGE}"),
        ));
    }
    let release = input.release.as_ref().ok_or_else(|| {
        ToolError::new(
            "tool.release_invalid",
            "the agent Tool needs release {url, sha256, source}",
        )
    })?;
    release.validate()?;
    // A pin from the promoted release manifest must be this host's Agent build.
    release.check_manifest(Some(COMPONENTS), &tarball::host_platform())?;
    if release.unit.is_some() {
        return Err(ToolError::new(
            "tool.release_invalid",
            "the agent Tool restarts its own unit; leave release.unit out",
        ));
    }
    let version = input
        .desired_version
        .as_deref()
        .filter(|v| runtime::valid_version(v))
        .ok_or_else(|| {
            ToolError::new(
                "tool.release_invalid",
                "the agent Tool needs an exact desired_version: 1-64 of [A-Za-z0-9._+-]",
            )
        })?;
    Ok(Pin { version, release })
}

/// What [`prepare`] found.
#[derive(Debug, PartialEq)]
enum Staged {
    /// The pinned version already runs in the target layout.
    Unchanged { version: String },
    /// `<runtime>/<version>` is built and verified; `previous` runs now.
    Ready {
        previous: String,
        previous_mode: runtime::ActivationMode,
        target_mode: runtime::ActivationMode,
        target_binary_sha256: String,
        previous_binary_sha256: Option<String>,
        recovery_version: Option<String>,
    },
}

/// Checks the running version, downloads and checks the pin, and builds its version folder. It
/// changes nothing that runs: only the swap flips `current` or activates `live`. `verify` checks
/// the unpacked binary of a new version (or a migrating same-version binary) before activation.
#[cfg(test)]
fn prepare<S: System>(
    system: &S,
    node: &Node,
    exe: &Path,
    input: &ToolInput,
    verify: impl Fn(&Path) -> Result<(), ToolError>,
) -> Result<Staged, ToolError> {
    prepare_with_mode(
        system,
        node,
        exe,
        input,
        runtime::ActivationMode::Versioned,
        verify,
    )
}

#[cfg(test)]
fn prepare_with_mode<S: System>(
    system: &S,
    node: &Node,
    exe: &Path,
    input: &ToolInput,
    target_mode: runtime::ActivationMode,
    verify: impl Fn(&Path) -> Result<(), ToolError>,
) -> Result<Staged, ToolError> {
    prepare_with_verifiers(system, node, exe, input, target_mode, &verify, &verify)
}

fn prepare_with_verifiers<S: System>(
    system: &S,
    node: &Node,
    exe: &Path,
    input: &ToolInput,
    target_mode: runtime::ActivationMode,
    verify_binary: impl Fn(&Path) -> Result<(), ToolError>,
    verify_app_bundle: impl Fn(&Path) -> Result<(), ToolError>,
) -> Result<Staged, ToolError> {
    let Pin { version, release } = pin(input)?;
    let root = &node.runtime;
    let allow_app_bundle = target_mode == runtime::ActivationMode::FixedLive;
    let running = runtime::inspect_running(root, exe)
        .filter(|r| target_mode == runtime::ActivationMode::FixedLive || !r.is_live())
        .ok_or_else(|| {
            ToolError::new(
                "tool.agent_not_in_runtime",
                format!(
                    "the agent does not run from {}/<version>/{}",
                    root.display(),
                    runtime::AGENT
                ),
            )
        })?;
    if read_only(root) {
        return Err(ToolError::new(
            "tool.agent_runtime_read_only",
            format!(
                "{} is read-only here; the host that owns it updates it",
                root.display()
            ),
        ));
    }
    let failed = |what: &str, e: io::Error| {
        ToolError::new("tool.agent_replace_failed", format!("{what}: {e}"))
    };
    let running_version = running.version().to_owned();
    let previous_mode = running.mode();
    let previous_binary_sha256 =
        runtime::sha256_file(&runtime::version_executable(root, &running_version))
            .ok()
            .or_else(|| runtime::sha256_file(exe).ok());

    if running_version == version {
        return match (target_mode, running.is_live()) {
            // Migration Step 2 on macOS: the first signed migration-capable build landed in
            // `<root>/<version>` via the old 112da45a helper. A second same-SHA same-signed-pin
            // `tool.update` verifies the archive, signature, and on-disk immutable binary digest,
            // then schedules an atomic fixed-path swap into `<root>/live`.
            (runtime::ActivationMode::FixedLive, false) => {
                let current = runtime::current(root).map_err(|e| failed("current", e))?;
                if current.as_deref() == Some(runtime::LIVE) {
                    return Err(ToolError::new(
                        "tool.agent_runtime_drift",
                        format!(
                            "current points at {} but the agent runs {running_version} from a version folder; restart the agent",
                            runtime::LIVE
                        ),
                    ));
                }
                if runtime::same_folder(root, version, runtime::LIVE) {
                    return Err(ToolError::new(
                        "tool.agent_version_conflict",
                        format!(
                            "version {version} names the {} folder; pin a version with its own folder",
                            runtime::LIVE
                        ),
                    ));
                }
                let existing_marker = runtime::marker(root, version, SHA256_MARKER);
                if let Some(sha) = existing_marker.as_deref()
                    && sha != release.sha256
                {
                    return Err(conflict(version));
                }
                let stage = Stage::new(root, version).map_err(|e| failed("stage", e))?;
                let candidate = stage.fetch(system, release, allow_app_bundle)?;
                candidate.verify(&verify_binary, &verify_app_bundle)?;
                let staged_sha =
                    runtime::sha256_file(candidate.binary()).map_err(|e| failed("digest", e))?;
                let installed_layout = runtime::check_version_layout(root, version)
                    .map_err(|e| failed("installed layout", e))?;
                let installed_sha = runtime::sha256_file(installed_layout.binary())
                    .map_err(|e| failed("installed digest", e))?;
                if installed_sha != staged_sha {
                    return Err(conflict(version));
                }
                match (&candidate, &installed_layout) {
                    (FetchedCandidate::BareBinary(_), runtime::VersionLayout::Bare { binary }) => {
                        verify_binary(binary)?;
                    }
                    (
                        FetchedCandidate::AppBundle { .. },
                        runtime::VersionLayout::AppBundle { app_dir, .. },
                    ) => {
                        verify_app_bundle(app_dir)?;
                    }
                    _ => return Err(conflict(version)),
                }
                if existing_marker.is_none() {
                    for (name, value) in
                        [(VERSION_MARKER, version), (SHA256_MARKER, &release.sha256)]
                    {
                        write_file(
                            &root.join(version).join(name),
                            format!("{value}\n").as_bytes(),
                            0o644,
                        )
                        .map_err(|e| failed("marker", e))?;
                    }
                }
                let recovery_version = read_recovery_version(&node.state, root, version);
                Ok(Staged::Ready {
                    previous: running_version,
                    previous_mode: runtime::ActivationMode::Versioned,
                    target_mode: runtime::ActivationMode::FixedLive,
                    target_binary_sha256: staged_sha,
                    previous_binary_sha256: Some(installed_sha),
                    recovery_version,
                })
            }
            // Already running the pinned version on the verified fixed path: idempotent check.
            (runtime::ActivationMode::FixedLive, true) => {
                let current = runtime::current(root).map_err(|e| failed("current", e))?;
                if current.as_deref() != Some(runtime::LIVE) {
                    return Err(ToolError::new(
                        "tool.agent_runtime_drift",
                        format!(
                            "current points at {current:?} instead of {} while running {running_version}; restart the agent",
                            runtime::LIVE
                        ),
                    ));
                }
                let live_sha = runtime::live_marker(root, SHA256_MARKER);
                let ver_sha = runtime::marker(root, version, SHA256_MARKER);
                if live_sha.as_deref() == Some(release.sha256.as_str())
                    && ver_sha.as_deref() == Some(release.sha256.as_str())
                {
                    return Ok(Staged::Unchanged {
                        version: running_version,
                    });
                }
                if live_sha.as_deref().is_some_and(|sha| sha != release.sha256)
                    || ver_sha.as_deref().is_some_and(|sha| sha != release.sha256)
                {
                    return Err(conflict(version));
                }
                let stage = Stage::new(root, version).map_err(|e| failed("stage", e))?;
                let candidate = stage.fetch(system, release, allow_app_bundle)?;
                candidate.verify(&verify_binary, &verify_app_bundle)?;
                if runtime::sha256_file(candidate.binary()).ok() != runtime::sha256_file(exe).ok() {
                    return Err(conflict(version));
                }
                for (name, value) in [(VERSION_MARKER, version), (SHA256_MARKER, &release.sha256)] {
                    write_file(
                        &root.join(version).join(name),
                        format!("{value}\n").as_bytes(),
                        0o644,
                    )
                    .map_err(|e| failed("marker", e))?;
                }
                runtime::sync_live_markers(root, version).map_err(|e| failed("live markers", e))?;
                Ok(Staged::Unchanged {
                    version: running_version,
                })
            }
            // Linux (and generic Versioned layout): unchanged when pin matches running version.
            (runtime::ActivationMode::Versioned, _) => {
                match runtime::marker(root, version, SHA256_MARKER) {
                    Some(sha) if sha == release.sha256 => Ok(Staged::Unchanged {
                        version: running_version,
                    }),
                    Some(_) => Err(conflict(version)),
                    // A version laid down by node bootstrap or app-dev has no marker yet: the pin
                    // is that version only when its binary is the running binary.
                    None => {
                        let stage = Stage::new(root, version).map_err(|e| failed("stage", e))?;
                        let candidate = stage.fetch(system, release, false)?;
                        if runtime::sha256_file(candidate.binary()).ok()
                            != runtime::sha256_file(exe).ok()
                        {
                            return Err(conflict(version));
                        }
                        for (name, value) in
                            [(VERSION_MARKER, version), (SHA256_MARKER, &release.sha256)]
                        {
                            write_file(
                                &root.join(version).join(name),
                                format!("{value}\n").as_bytes(),
                                0o644,
                            )
                            .map_err(|e| failed("marker", e))?;
                        }
                        Ok(Staged::Unchanged {
                            version: running_version,
                        })
                    }
                }
            }
        };
    }

    let current = runtime::current(root).map_err(|e| failed("current", e))?;
    if current.as_deref() == Some(version) {
        return Err(ToolError::new(
            "tool.agent_runtime_drift",
            format!(
                "current points at {version} but the agent runs {running_version}; restart the agent"
            ),
        ));
    }
    if current.as_deref() == Some(runtime::LIVE) {
        if !running.is_live() {
            return Err(ToolError::new(
                "tool.agent_runtime_drift",
                format!(
                    "current points at {} but the agent runs {running_version} from a version folder; restart the agent",
                    runtime::LIVE
                ),
            ));
        }
        if runtime::live_version(root).as_deref() == Some(version) {
            return Err(ToolError::new(
                "tool.agent_runtime_drift",
                format!(
                    "{} already holds {version} but the agent runs {running_version}; restart the agent",
                    runtime::LIVE
                ),
            ));
        }
    }
    // `runtime::build*` replaces `<root>/<version>`: it must never be the running, current, or
    // reserved `live`/`current` folder under another name (`V1` for `v1` on case-insensitive APFS,
    // or a link), or the build would delete the way back or corrupt `live`.
    for (what, protected) in [
        ("runs", Some(running_version.as_str())),
        ("is current", current.as_deref()),
        ("is reserved live", Some(runtime::LIVE)),
        ("is reserved current", Some(runtime::CURRENT)),
    ] {
        if let Some(protected) = protected
            && runtime::same_folder(root, version, protected)
        {
            return Err(ToolError::new(
                "tool.agent_version_conflict",
                format!(
                    "version {version} names the folder of {protected}, which {what}; pin a version with its own folder"
                ),
            ));
        }
    }
    let stage = Stage::new(root, version).map_err(|e| failed("stage", e))?;
    let candidate = stage.fetch(system, release, allow_app_bundle)?;
    candidate.verify(&verify_binary, &verify_app_bundle)?;
    let target_binary_sha256 =
        runtime::sha256_file(candidate.binary()).map_err(|e| failed("digest", e))?;
    let markers = [(VERSION_MARKER, version), (SHA256_MARKER, &release.sha256)];
    match candidate {
        FetchedCandidate::BareBinary(binary) => {
            runtime::build(root, version, &binary, &markers).map_err(|e| failed("build", e))?;
        }
        FetchedCandidate::AppBundle { app_dir, .. } => {
            runtime::build_app_bundle(root, version, &app_dir, &markers)
                .map_err(|e| failed("build", e))?;
        }
    }
    Ok(Staged::Ready {
        previous: running_version,
        previous_mode,
        target_mode,
        target_binary_sha256,
        previous_binary_sha256,
        recovery_version: None,
    })
}

/// Reads the prior `previous` version from `agent-install.json` when it still exists on disk and
/// differs from `version`, so same-version migration preserves the original pre-migration recovery
/// folder.
fn read_recovery_version(state: &Path, root: &Path, version: &str) -> Option<String> {
    let record: InstallRecord = serde_json::from_slice(&fs::read(record_path(state)).ok()?).ok()?;
    let prev = record.previous;
    (runtime::valid_version(&prev)
        && prev != version
        && runtime::version_executable(root, &prev).is_file())
    .then_some(prev)
}

fn conflict(version: &str) -> ToolError {
    ToolError::new(
        "tool.agent_version_conflict",
        format!("version {version} runs with another digest; pin a new version"),
    )
}

/// What [`Stage::fetch`] unpacked from the verified release archive.
enum FetchedCandidate {
    /// Legacy bare single-file `orbit-agent` executable from a `.tar.gz` archive.
    BareBinary(PathBuf),
    /// Signed `Orbit Agent.app` bundle directory + main executable from a `.zip` archive.
    AppBundle { app_dir: PathBuf, binary: PathBuf },
}

impl FetchedCandidate {
    fn binary(&self) -> &Path {
        match self {
            Self::BareBinary(binary) | Self::AppBundle { binary, .. } => binary,
        }
    }

    fn verify(
        &self,
        verify_binary: &impl Fn(&Path) -> Result<(), ToolError>,
        verify_app_bundle: &impl Fn(&Path) -> Result<(), ToolError>,
    ) -> Result<(), ToolError> {
        match self {
            Self::BareBinary(binary) => verify_binary(binary),
            Self::AppBundle { app_dir, .. } => verify_app_bundle(app_dir),
        }
    }
}

/// Largest ZIP central directory + EOCD tail accepted when unpacking an `Orbit Agent.app` `.zip`.
const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
const ZIP_UNIX_TYPE_MASK: u32 = 0o170_000;
const ZIP_UNIX_REG: u32 = 0o100_000;
const ZIP_UNIX_DIR: u32 = 0o040_000;

/// Extracts a signed `Orbit Agent.app` `.zip` archive into `folder` with strict containment:
/// no path traversal, no symlinks, no hardlinks/special files, no duplicate/overlapping entries,
/// exact `Orbit Agent.app/` root, bounded entry count and extracted byte size, and required
/// `Contents/Info.plist`, `Contents/Resources/Orbit.icns`, and executable
/// `Contents/MacOS/orbit-agent`.
fn unpack_app_bundle_zip(
    release: &tarball::ReleaseInput,
    archive: &Path,
    folder: &Path,
) -> Result<(PathBuf, PathBuf), ToolError> {
    let mismatch = |what: String| ToolError::new("tool.release_layout_mismatch", what);
    if release.source != runtime::APP_BUNDLE_AGENT {
        return Err(mismatch(format!(
            "Orbit Agent.app zip source must be {}, got {}",
            runtime::APP_BUNDLE_AGENT,
            release.source
        )));
    }
    let file = fs::File::open(archive)
        .map_err(|e| mismatch(format!("the app bundle zip could not be opened: {e}")))?;
    let len = file
        .metadata()
        .map_err(|e| mismatch(format!("the app bundle zip could not be statted: {e}")))?
        .len();
    if len == 0 || len > MAX_ARCHIVE_BYTES {
        return Err(mismatch(format!(
            "the app bundle zip size {len} exceeds limit of {MAX_ARCHIVE_BYTES} bytes"
        )));
    }
    let mut zip = ZipArchive::with_config(
        ZipConfig {
            archive_offset: ArchiveOffset::Known(0),
        },
        file,
    )
    .map_err(|e| mismatch(format!("the app bundle zip is invalid: {e}")))?;
    if zip.len() > MAX_ARCHIVE_ENTRIES {
        return Err(mismatch(format!(
            "the app bundle zip holds more than {MAX_ARCHIVE_ENTRIES} entries"
        )));
    }
    if len.saturating_sub(zip.central_directory_start()) > MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err(mismatch(
            "the app bundle zip central directory is out of bounds".into(),
        ));
    }
    if zip.has_duplicate_names() {
        return Err(mismatch("the app bundle zip names an entry twice".into()));
    }
    if zip
        .has_overlapping_entries()
        .map_err(|e| mismatch(format!("the app bundle zip has invalid offsets: {e}")))?
    {
        return Err(mismatch(
            "the app bundle zip has overlapping entries".into(),
        ));
    }

    let mut remaining = MAX_EXTRACTED_BYTES;
    // Keyed by Unicode-case-folded relative path so case-insensitive APFS collisions
    // (file/file, file/dir, or differently-cased ancestor directories) fail closed on both
    // Linux and macOS.
    let mut seen: HashMap<String, (PathBuf, bool)> = HashMap::new();
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index_with_options(
                index,
                ZipReadOptions::new().enforce_header_consistency(true),
            )
            .map_err(|e| mismatch(format!("the app bundle zip entry could not be read: {e}")))?;
        let raw_name = entry
            .name()
            .map_err(|e| mismatch(format!("the app bundle zip entry name is invalid: {e}")))?
            .into_owned();
        if raw_name.is_empty()
            || raw_name.contains(['\\', '\0'])
            || raw_name.starts_with('/')
            || raw_name.contains("//")
            || entry.enclosed_name().is_none()
        {
            return Err(mismatch(format!(
                "zip entry {raw_name:?} escapes the bundle folder"
            )));
        }
        let path = Path::new(&raw_name);
        let mut relative = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => relative.push(part),
                _ => {
                    return Err(mismatch(format!(
                        "zip entry {raw_name:?} escapes the bundle folder"
                    )));
                }
            }
        }
        let first = relative.components().next();
        if first
            != Some(Component::Normal(std::ffi::OsStr::new(
                runtime::APP_BUNDLE_NAME,
            )))
        {
            return Err(mismatch(format!(
                "zip entry {raw_name:?} lies outside {}/",
                runtime::APP_BUNDLE_NAME
            )));
        }
        if entry.encrypted() {
            return Err(mismatch(format!("zip entry {raw_name:?} is encrypted")));
        }
        if entry.is_symlink() {
            return Err(mismatch(format!(
                "zip entry {raw_name:?} is a symlink, which is not permitted"
            )));
        }
        let unix_mode = entry.unix_mode();
        if let Some(mode) = unix_mode {
            let file_type = mode & ZIP_UNIX_TYPE_MASK;
            if file_type != 0 && file_type != ZIP_UNIX_REG && file_type != ZIP_UNIX_DIR {
                return Err(mismatch(format!(
                    "zip entry {raw_name:?} has disallowed Unix file type 0o{file_type:o}"
                )));
            }
        }
        let is_dir = entry.is_dir();
        let mut ancestor = PathBuf::new();
        for part in relative.parent().into_iter().flat_map(Path::components) {
            ancestor.push(part);
            let folded_ancestor = ancestor.to_string_lossy().to_lowercase();
            match seen.get(&folded_ancestor) {
                Some((prev_path, was_dir)) if *was_dir && *prev_path == ancestor => {}
                Some(_) => {
                    return Err(mismatch(format!(
                        "zip entry {raw_name:?} collides case-insensitively with an existing path"
                    )));
                }
                None => {
                    seen.insert(folded_ancestor, (ancestor.clone(), true));
                }
            }
        }
        let folded = relative.to_string_lossy().to_lowercase();
        match seen.get(&folded) {
            Some((prev_path, was_dir)) if *was_dir && is_dir && *prev_path == relative => {}
            Some(_) => {
                return Err(mismatch(format!(
                    "zip entry {raw_name:?} appears twice or collides case-insensitively"
                )));
            }
            None => {
                seen.insert(folded, (relative.clone(), is_dir));
            }
        }

        // Refuse writing through any symlink component.
        let mut walked = folder.to_path_buf();
        for part in relative.components() {
            walked.push(part);
            match fs::symlink_metadata(&walked) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(mismatch(format!(
                        "zip entry {raw_name:?} passes through a symlink"
                    )));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => {
                    return Err(mismatch(format!("inspect unpack path: {err}")));
                }
            }
        }

        let target = folder.join(&relative);
        if is_dir {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&target)
                .map_err(|e| mismatch(format!("create bundle dir: {e}")))?;
        } else {
            if !entry.is_file() {
                return Err(mismatch(format!(
                    "zip entry {raw_name:?} is not a regular file or directory"
                )));
            }
            if let Some(parent) = target.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o755)
                    .create(parent)
                    .map_err(|e| mismatch(format!("create bundle parent dir: {e}")))?;
            }
            let mode = match unix_mode {
                Some(m) if (m & 0o111) != 0 => 0o755,
                _ => 0o644,
            };
            let declared_size = entry.size();
            if declared_size > remaining {
                return Err(mismatch(format!(
                    "the app bundle zip unpacks to more than {MAX_EXTRACTED_BYTES} bytes"
                )));
            }
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&target)
                .map_err(|e| mismatch(format!("create bundle file: {e}")))?;
            let written = io::copy(
                &mut (&mut entry).take(declared_size.saturating_add(1)),
                &mut out,
            )
            .map_err(|e| mismatch(format!("extract bundle file {raw_name:?}: {e}")))?;
            if written != declared_size || written > remaining {
                return Err(mismatch(format!(
                    "zip entry {raw_name:?} size mismatch ({written} != {declared_size})"
                )));
            }
            remaining -= written;
            fs::set_permissions(&target, fs::Permissions::from_mode(mode))
                .map_err(|e| mismatch(format!("chmod bundle file: {e}")))?;
        }
    }

    let app_dir = folder.join(runtime::APP_BUNDLE_NAME);
    let binary = folder.join(runtime::APP_BUNDLE_AGENT);
    let plist = app_dir.join("Contents/Info.plist");
    let icon = app_dir.join("Contents/Resources/Orbit.icns");
    let is_real_dir =
        |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    let is_nonempty_file = |p: &Path| {
        fs::symlink_metadata(p)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file() && m.len() > 0)
    };
    if !is_real_dir(&app_dir) {
        return Err(mismatch(format!(
            "the app bundle zip is missing {}/",
            runtime::APP_BUNDLE_NAME
        )));
    }
    if !is_nonempty_file(&plist) {
        return Err(mismatch(
            "Orbit Agent.app zip is missing non-empty Contents/Info.plist".into(),
        ));
    }
    if !is_nonempty_file(&icon) {
        return Err(mismatch(
            "Orbit Agent.app zip is missing non-empty Contents/Resources/Orbit.icns".into(),
        ));
    }
    if !is_nonempty_file(&binary) || !tarball::executable(&binary) {
        return Err(mismatch(format!(
            "Orbit Agent.app zip has no executable {}",
            runtime::APP_BUNDLE_AGENT
        )));
    }
    Ok((app_dir, binary))
}

/// A private scratch folder in the agent folder, removed on drop.
struct Stage(PathBuf);

impl Stage {
    fn new(root: &Path, version: &str) -> io::Result<Self> {
        let path = root.join(format!(".{version}.fetch-{}", Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    /// Downloads and checks the pinned release archive (either legacy `.tar.gz` or signed
    /// `Orbit Agent.app` `.zip`), unpacks it safely, and returns the candidate.
    fn fetch<S: System>(
        &self,
        system: &S,
        release: &tarball::ReleaseInput,
        allow_app_bundle: bool,
    ) -> Result<FetchedCandidate, ToolError> {
        let file = self.0.join("release.archive");
        tarball::download(system, release, &file)?;
        let unpacked = self.0.join("unpacked");
        fs::create_dir(&unpacked)
            .map_err(|e| ToolError::new("tool.agent_replace_failed", format!("unpack: {e}")))?;

        let mut magic = [0_u8; 4];
        let read_n = fs::File::open(&file)
            .and_then(|mut f| f.read(&mut magic))
            .map_err(|e| {
                ToolError::new("tool.agent_replace_failed", format!("archive header: {e}"))
            })?;
        if read_n >= 4 && magic == *b"PK\x03\x04" {
            if !allow_app_bundle {
                return Err(ToolError::new(
                    "tool.release_layout_mismatch",
                    "ZIP app bundles are only supported for fixed-path macOS installs",
                ));
            }
            let (app_dir, binary) = unpack_app_bundle_zip(release, &file, &unpacked)?;
            release.check_binary(&binary)?;
            return Ok(FetchedCandidate::AppBundle { app_dir, binary });
        }

        let binary = tarball::unpack(release, &file, &unpacked, tarball::Symlinks::Reject)?;
        Ok(FetchedCandidate::BareBinary(binary))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_only(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: `c` is a valid C string and `stat` is a properly sized out value.
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        libc::statvfs(c.as_ptr(), &mut stat) == 0 && stat.f_flag & libc::ST_RDONLY != 0
    }
}

/// One service manager call's bound (`systemctl`, `systemd-run`, `launchctl`, `codesign`): each asks one thing and
/// returns.
const COMMAND_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs `command` within [`COMMAND_LIMIT`] with its output discarded, and returns how it exited.
fn run_bounded(command: &mut Command) -> io::Result<std::process::ExitStatus> {
    let mut bounded = orbit_command::BoundedCommand::new(command.get_program(), COMMAND_LIMIT);
    bounded
        .args(command.get_args())
        .discard_stdout()
        .discard_stderr();
    match bounded.run() {
        Ok(out) => Ok(out.status),
        Err(orbit_command::Error::Spawn(err)) => Err(err),
        Err(err) => Err(io::Error::other(err.to_string())),
    }
}

fn busy() -> ToolError {
    ToolError::new(BUSY_CODE, "another agent install runs on this node")
}

fn write_answer(
    node: &Node,
    input: &ToolInput,
    status: &str,
    outcome: &str,
    installed: &str,
) -> Value {
    let sha256 = input.release.as_ref().map(|r| r.sha256.clone());
    json!({
        "package": PACKAGE, "manager": &input.manager, "status": status, "outcome": outcome,
        "installed_version": installed, "desired_version": input.desired_version,
        "source_sha256": sha256, "unit": node.unit, "acquired": outcome == "applied",
    })
}

/// Installs or updates the agent Tool on this node. The swap starts after the answer is sent.
pub fn write(node: &Node, input: &ToolInput) -> Result<Value, ToolError> {
    let _one = BUSY.try_lock().map_err(|_| busy())?;
    if active_swap().is_some() {
        return Err(busy());
    }
    platform::ready(node)?;
    if platform::swap_running(node) {
        return Err(busy());
    }
    let exe = platform::own_exe()
        .map_err(|e| ToolError::new("tool.agent_replace_failed", format!("own binary: {e}")))?;
    let answer = |status: &str, outcome: &str, installed: &str| {
        write_answer(node, input, status, outcome, installed)
    };
    let system = orbit_host::NodeSystem::new();
    match prepare_with_verifiers(
        &system,
        node,
        &exe,
        input,
        platform::ACTIVATION_MODE,
        platform::verify_binary,
        platform::verify_app_bundle,
    )? {
        Staged::Unchanged { version } => {
            let mut out = answer("installed", "unchanged", &version);
            out["binary_sha256"] = json!(runtime::sha256_file(&exe).ok());
            Ok(out)
        }
        Staged::Ready {
            previous,
            previous_mode,
            target_mode,
            target_binary_sha256,
            previous_binary_sha256,
            recovery_version,
        } => {
            let plan = swap::Plan {
                id: Uuid::new_v4(),
                root: node.runtime.clone(),
                version: input.desired_version.clone().unwrap_or_default(),
                previous: previous.clone(),
                #[cfg(target_os = "macos")]
                unit: launchd::target_unit(&node.unit),
                #[cfg(not(target_os = "macos"))]
                unit: node.unit.clone(),
                state: node.state.clone(),
                target_mode,
                previous_mode,
                target_binary_sha256: Some(target_binary_sha256),
                previous_binary_sha256,
                recovery_version,
            };
            for old in sweep_plans(&node.state) {
                tracing::info!(path = %old.display(), "removed an orphaned agent install plan");
            }
            write_json(&plan_path(&node.state, plan.id), &plan)
                .map_err(|e| ToolError::new("tool.agent_replace_failed", format!("plan: {e}")))?;
            *active_swap() = Some(plan.id);
            let mut out = answer("swapping", "applied", &previous);
            out["install_id"] = json!(plan.id);
            out["swap_unit"] = json!(platform::swap_job(node));
            PENDING.with(|p| *p.borrow_mut() = Some(plan));
            Ok(out)
        }
    }
}

/// Runs the platform's swap start command for `plan` (`systemd-run`, or `launchctl bootstrap`). A swap that cannot start
/// leaves the running version and removes its plan only after recording why. Returns whether the swap started.
fn start_with(
    node: &Node,
    plan: &swap::Plan,
    mut command: Command,
    run: impl FnOnce(&mut Command) -> io::Result<std::process::ExitStatus>,
) -> bool {
    let started = run(&mut command);
    match started {
        Ok(status) if status.success() => {
            tracing::info!(id = %plan.id, version = %plan.version, job = %node.swap_unit, "agent swap started");
            true
        }
        other => {
            tracing::error!(?other, "agent swap did not start");
            abandon(
                node,
                plan,
                "tool.agent_swap_start_failed",
                &format!(
                    "{} ended with {other:?}",
                    command.get_program().to_string_lossy()
                ),
            );
            false
        }
    }
}

/// Records that the swap never started and removes its plan only after saving the record.
/// The heartbeat reports the record under the plan's install id.
pub fn abandon(node: &Node, plan: &swap::Plan, code: &str, reason: &str) {
    settle_abandoned(node, plan, code, None, reason);
}

/// Records that `busy` kept `plan`'s swap from starting (`tool.agent_update_busy`), so the running
/// version stays. The Gateway reads `busy` from the record, never the text.
pub fn abandon_busy(
    node: &Node,
    plan: &swap::Plan,
    busy: Option<orbit_proto::BusyReason>,
    reason: &str,
) {
    settle_abandoned(node, plan, BUSY_CODE, busy, reason);
}

/// The code of a swap that did not start because the node was busy.
const BUSY_CODE: &str = "tool.agent_update_busy";

fn settle_abandoned(
    node: &Node,
    plan: &swap::Plan,
    code: &str,
    busy_reason: Option<orbit_proto::BusyReason>,
    reason: &str,
) {
    let record = InstallRecord {
        id: plan.id,
        version: plan.version.clone(),
        previous: plan.previous.clone(),
        outcome: InstallOutcome::RolledBack,
        error: Some(format!("{code}: {reason}")),
        error_code: Some(code.into()),
        busy_reason,
        at: Utc::now(),
    };
    let path = record_path(&plan.state);
    match swap::retry_record_write(|| write_json(&path, &record)) {
        Ok(()) => remove_plan(&plan_path(&node.state, plan.id)),
        Err(err) => {
            tracing::error!(%err, id = %plan.id, "could not save abandoned install record, retaining plan")
        }
    }
    release_swap(plan.id);
}

/// What an interrupted swap's record says once the agent started again.
const INTERRUPTED: &str = "tool.agent_swap_interrupted";

/// Settles a `Swapping` record or a plan whose first record never reached disk.
/// Call once at startup before the first heartbeat. A running swap still owns both files.
pub fn recover_interrupted(node: &Node) -> Option<InstallRecord> {
    let exe = platform::own_exe().ok();
    let record = recover_with_verifiers(
        node,
        exe.as_deref(),
        platform::ACTIVATION_MODE,
        platform::verify_binary,
        platform::verify_app_bundle,
        || platform::swap_running(node),
    )?;
    platform::swap_recovered(node);
    tracing::warn!(id = %record.id, outcome = ?record.outcome, "settled an interrupted agent install");
    Some(record)
}

#[cfg(test)]
fn recover_with(
    node: &Node,
    running: Option<&str>,
    swap_active: impl FnOnce() -> bool,
) -> Option<InstallRecord> {
    let exe = running.map(|ver| runtime::agent(&node.runtime, ver));
    recover_with_mode(
        node,
        exe.as_deref(),
        runtime::ActivationMode::Versioned,
        |_| Ok(()),
        swap_active,
    )
}

#[cfg(test)]
fn recover_with_mode(
    node: &Node,
    exe: Option<&Path>,
    target_mode: runtime::ActivationMode,
    verify_live: impl Fn(&Path) -> Result<(), ToolError>,
    swap_active: impl FnOnce() -> bool,
) -> Option<InstallRecord> {
    recover_with_verifiers(
        node,
        exe,
        target_mode,
        &verify_live,
        &verify_live,
        swap_active,
    )
}

/// Only the newest valid plan for this node can own the single heartbeat receipt.
fn latest_plan(node: &Node) -> Option<(std::time::SystemTime, swap::Plan)> {
    fs::read_dir(&node.state)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.to_str()?;
            if !name.starts_with(PLAN_PREFIX) || !name.ends_with(".json") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            let plan: swap::Plan = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
            if entry.path() != plan_path(&node.state, plan.id)
                || plan.state != node.state
                || plan.root != node.runtime
                || plan.unit != node.unit
            {
                return None;
            }
            Some((metadata.modified().ok()?, plan))
        })
        .max_by_key(|(modified, plan)| (*modified, plan.id))
}

fn interrupted_record(node: &Node, path: &Path) -> Option<InstallRecord> {
    let record = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<InstallRecord>(&bytes).ok(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            // A transient read failure must not let a stale plan replace a newer receipt.
            tracing::warn!(%err, "could not read install record during recovery");
            return None;
        }
    };
    // Both files are atomically replaced. Prefer an existing receipt on a timestamp
    // tie, and never reconstruct an outcome already recorded for this install id.
    if let Some((modified, plan)) = latest_plan(node)
        && record.as_ref().is_none_or(|record| {
            record.id != plan.id
                && fs::metadata(path)
                    .and_then(|m| m.modified())
                    .is_ok_and(|at| at < modified)
        })
    {
        return Some(InstallRecord {
            id: plan.id,
            version: plan.version,
            previous: plan.previous,
            outcome: InstallOutcome::Swapping,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        });
    }
    record.filter(|record| record.outcome == InstallOutcome::Swapping)
}

fn recover_with_verifiers(
    node: &Node,
    exe: Option<&Path>,
    target_mode: runtime::ActivationMode,
    verify_live_binary: impl Fn(&Path) -> Result<(), ToolError>,
    verify_live_app_bundle: impl Fn(&Path) -> Result<(), ToolError>,
    swap_active: impl FnOnce() -> bool,
) -> Option<InstallRecord> {
    let path = record_path(&node.state);
    let record = interrupted_record(node, &path)?;
    if swap_active() {
        return None;
    }
    runtime::sweep_live_stages(&node.runtime);

    // If a crash occurred on macOS right after updating `<root>/live` and before updating
    // `live/.orbit-version`, reconcile the markers from the verified matching immutable version
    // copy before inspecting `running`.
    if target_mode == runtime::ActivationMode::FixedLive
        && let Some(exe) = exe
        && runtime::is_live_exe_path(&node.runtime, exe)
        && runtime::live_version(&node.runtime).is_none()
        && let Ok(exe_sha) = runtime::sha256_file(exe)
    {
        let live_verified = if runtime::live_has_app_bundle(&node.runtime) {
            verify_live_app_bundle(&runtime::live_app_bundle(&node.runtime)).is_ok()
        } else {
            verify_live_binary(exe).is_ok()
        };
        if live_verified {
            for candidate in [record.version.as_str(), record.previous.as_str()] {
                if runtime::valid_version(candidate)
                    && runtime::sha256_file(&runtime::version_executable(&node.runtime, candidate))
                        .ok()
                        .as_deref()
                        == Some(exe_sha.as_str())
                    && runtime::sync_live_markers(&node.runtime, candidate).is_ok()
                {
                    break;
                }
            }
        }
    }

    let running = exe.and_then(|exe| runtime::inspect_running(&node.runtime, exe));
    let landed_on_target = match (&running, target_mode) {
        (Some(runtime::RunningBinary::Live { version }), runtime::ActivationMode::FixedLive) => {
            version == &record.version
        }
        (
            Some(runtime::RunningBinary::Versioned { version }),
            runtime::ActivationMode::Versioned,
        ) => version == &record.version,
        _ => false,
    };

    let settled = if landed_on_target {
        let mut outcome = InstallOutcome::Installed;
        let mut error = None;
        let mut error_code = None;
        if target_mode == runtime::ActivationMode::FixedLive
            && runtime::current(&node.runtime).ok().flatten().as_deref() != Some(runtime::LIVE)
            && let Err(err) = runtime::flip_live(&node.runtime)
        {
            outcome = InstallOutcome::RollbackFailed;
            error_code = Some("tool.agent_rollback_failed".into());
            error = Some(format!(
                "tool.agent_rollback_failed: live runs {} but current is not {}: {err}",
                record.version,
                runtime::LIVE
            ));
        }
        InstallRecord {
            outcome,
            error,
            error_code,
            at: Utc::now(),
            ..record
        }
    } else {
        let runs = match &running {
            Some(runtime::RunningBinary::Live { version }) => format!("{version} (live)"),
            Some(runtime::RunningBinary::Versioned { version }) => version.clone(),
            None => "an agent outside the agent folder".into(),
        };
        let mut outcome = InstallOutcome::RolledBack;
        let mut error =
            format!("{INTERRUPTED}: interrupted swap recovered on startup; the agent runs {runs}");
        // The next restart must start the version and layout that run now, not the unverified one.
        match &running {
            Some(runtime::RunningBinary::Versioned { version })
                if runtime::current(&node.runtime).ok().flatten().as_deref()
                    != Some(version.as_str()) =>
            {
                if let Err(err) = runtime::flip(&node.runtime, version) {
                    outcome = InstallOutcome::RollbackFailed;
                    error = format!(
                        "{error}; tool.agent_rollback_failed: current is not {version}: {err}"
                    );
                }
            }
            Some(runtime::RunningBinary::Live { .. })
                if runtime::current(&node.runtime).ok().flatten().as_deref()
                    != Some(runtime::LIVE) =>
            {
                if let Err(err) = runtime::flip_live(&node.runtime) {
                    outcome = InstallOutcome::RollbackFailed;
                    error = format!(
                        "{error}; tool.agent_rollback_failed: current is not {}: {err}",
                        runtime::LIVE
                    );
                }
            }
            _ => {}
        }
        InstallRecord {
            outcome,
            error_code: Some(
                if outcome == InstallOutcome::RollbackFailed {
                    "tool.agent_rollback_failed"
                } else {
                    INTERRUPTED
                }
                .into(),
            ),
            error: Some(error),
            at: Utc::now(),
            ..record
        }
    };
    if let Err(err) = swap::retry_record_write(|| write_json(&path, &settled)) {
        tracing::error!(%err, "could not settle the interrupted agent install record");
        return None;
    }
    remove_plan(&plan_path(&node.state, settled.id));
    Some(settled)
}

#[cfg(test)]
mod tests;
