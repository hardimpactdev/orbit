//! `macos.app_install`: fail-closed download, cryptographic verification, and atomic swap of
//! approved signed macOS `.app` bundles with 1-version local rollback.
//!
//! Executes 7 strictly fail-closed steps serialized under a dedicated [`APP_INSTALL_LOCK`]
//! (independent of `macos.app_sign` and `macos.ios_delivery`):
//!
//! 1. Static policy validation of [`AppInstallOrder`] (closed app enum, bundle ID, trusted Team ID
//!    loaded from root-owned `app-install.toml` or self-signature fallback, strict HTTPS URL
//!    matching `allowed_download_hosts`, `restart_if_running == false` for Commander and Orbit;
//!    `restart_if_running == true` permitted for Station).
//! 2. Idempotent short-circuit: when `<state_dir>/app-installs/<app>.json` matches
//!    `(source_commit, release_version, archive_sha256)` AND live `<dest>/<app>` passes `Info.plist`
//!    + deep `codesign` verification, return `outcome = "unchanged"` with zero HTTP requests.
//! 3. Direct streaming HTTPS download via `orbit_http::hardened_client` (`redirect::Policy::none()`,
//!    `no_proxy()`, explicit connect/read/total timeouts) into a `0700` staging directory, aborting
//!    immediately on byte-cap overrun and verifying exact byte count + SHA-256 (always redacting
//!    presigned query params and credentials from every log and error).
//! 4. Hardened two-pass ZIP extraction rejecting `..`, absolute paths, AppleDouble (`__MACOSX`,
//!    `._*`, `.DS_Store`), duplicate entries, special device nodes, zip bombs, and escaping symlinks
//!    while preserving Unix executable permissions and internal relative `.app`/`.framework` symlinks.
//! 5. Deep macOS code-signature, Team ID, Developer ID Application authority chain, hardened
//!    runtime, secure timestamp, `Info.plist` (including optional `expected_cef_runtime`), and
//!    bundled helper verification.
//! 6. Atomic swap into `<dest>/<app>` with 1-version local rollback under
//!    `<state_dir>/app-install-rollback/<app>/<prev_id>/`, post-swap `codesign --verify --deep --strict`
//!    re-verification with automatic atomic rollback on failure, optional launchd service restart
//!    with replacement executable verification (for Station when `restart_if_running` is set),
//!    max-1 rollback retention pruning, and running-process detection (`running_relaunch_needed`).
//! 7. Atomic `0600` receipt persistence at `<state_dir>/app-installs/<app>.json`, unconditional
//!    RAII staging cleanup, and sanitized [`AppInstallReceipt`] return.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink,
};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::ActionError;
use orbit_proto::macos_app_install::{
    AppInstallOrder, AppInstallOutcome, AppInstallReceipt, AppInstallTarget, ApprovedMacApp,
    DOWNLOAD_CONNECT_TIMEOUT, DOWNLOAD_READ_TIMEOUT, DOWNLOAD_TOTAL_TIMEOUT,
    MAX_APP_ARCHIVE_ENTRIES, MAX_APP_EXTRACTED_BYTES, MacAppInstallScope, error_code,
    redact_download_url,
};
use orbit_proto::macos_signing::{
    COMMANDER_CEF_PLIST_KEYS, CefDistributionPlistKeys, SignedCefRuntimeBinding,
    is_valid_bundle_identifier, is_valid_source_commit,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use zip::read::{ArchiveOffset, Config as ZipConfig, ZipArchive};

#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_app_forwarder as app_forwarder;
#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_app_sign as app_sign;
#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_policy_config as policy_config;
#[cfg(target_os = "macos")]
use crate::macos::app_forwarder;
#[cfg(target_os = "macos")]
use crate::macos::app_sign;
#[cfg(target_os = "macos")]
use crate::macos::policy_config;

use app_sign::{
    CODESIGN_PATH, LAUNCHCTL_PATH, PLUTIL_PATH, RunControls, SystemToolRunner, ToolOutput,
    ToolRunError, ToolRunner, bounded_label, check_not_fenced, current_effective_uid, hex_digest,
    parse_top_level_plist_values, verify_signature_details, verify_team_signature_details,
};

/// Process name of a running Conn (release or daily: both use the same state files).
const CONN_EXECUTABLE: &str = "conn";
/// Fixed system tool path for non-destructive running-process detection on macOS.
const PGREP_PATH: &str = "/usr/bin/pgrep";

/// Bounded timeouts for individual verification and launchd control tool invocations.
const QUICK_VERIFY_TIMEOUT: Duration = Duration::from_secs(60);
const DEEP_VERIFY_TIMEOUT: Duration = Duration::from_secs(120);
const PGREP_TIMEOUT: Duration = Duration::from_secs(10);
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounded handover wait `(max_checks, interval)` after `launchctl kickstart -k` (30s in prod).
#[cfg(not(test))]
const RESTART_POLL: (usize, Duration) = (120, Duration::from_millis(250));
#[cfg(test)]
const RESTART_POLL: (usize, Duration) = (3, Duration::ZERO);

/// Maximum byte length allowed for a symlink target stored inside an `.app` ZIP archive.
const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;

/// Maximum symlink resolution hops allowed when verifying internal bundle symlink containment.
const MAX_SYMLINK_DEPTH: usize = 32;

/// Maximum number of local rollback versions retained per approved app.
const MAX_ROLLBACK_COPIES: usize = 1;

/// Hard byte cap on any sanitized diagnostic message returned by `macos.app_install`.
const MAX_ERROR_BYTES: usize = 512;

/// Process-wide lock serializing concurrent `macos.app_install` executions without blocking
/// `macos.app_sign` or `macos.ios_delivery`.
static APP_INSTALL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn app_install_lock() -> &'static tokio::sync::Mutex<()> {
    APP_INSTALL_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Host filesystem context for executing `macos.app_install`.
#[derive(Debug, Clone)]
pub(crate) struct InstallEnv {
    /// Agent state root (`<state_dir>`).
    pub(crate) state_dir: PathBuf,
    /// System Applications directory (defaults to `/Applications` in production).
    pub(crate) system_applications_dir: PathBuf,
    /// Resolved `primary_user` home directory for [`MacAppInstallScope::UserApplications`].
    pub(crate) user_home_dir: Option<PathBuf>,
    /// Resolved `(uid, gid)` of `primary_user` for ownership transfer when installing under
    /// [`MacAppInstallScope::UserApplications`] as the root LaunchDaemon.
    pub(crate) primary_user_ids: Option<(u32, u32)>,
    /// Test-only override for trusted Apple Team IDs when not exercising `app-install.toml`.
    #[cfg(test)]
    pub(crate) trusted_team_ids_override: Option<Vec<String>>,
    /// Test-only switch allowing unprivileged temp-dir `app-install.toml` fixtures.
    #[cfg(test)]
    pub(crate) require_root_policy: bool,
    /// Test-only: treats the rollback directory as another volume, which a temp dir cannot be.
    #[cfg(test)]
    pub(crate) rollback_on_other_mount: bool,
}

impl InstallEnv {
    /// Builds production macOS host environment using `/Applications` and the resolved user home
    /// and numeric `(uid, gid)`.
    pub(crate) fn for_host(
        state_dir: PathBuf,
        user_home_dir: Option<PathBuf>,
        primary_user_ids: Option<(u32, u32)>,
    ) -> Self {
        Self {
            state_dir,
            system_applications_dir: PathBuf::from("/Applications"),
            user_home_dir,
            primary_user_ids,
            #[cfg(test)]
            trusted_team_ids_override: None,
            #[cfg(test)]
            require_root_policy: true,
            #[cfg(test)]
            rollback_on_other_mount: false,
        }
    }

    /// Loads optional `<state_dir>/app-install.toml` (failing closed on malformed/insecure files).
    fn load_install_policy(&self) -> Result<Option<policy_config::AppInstallPolicy>, ActionError> {
        #[cfg(test)]
        let res = if self.require_root_policy {
            policy_config::load_app_install(&self.state_dir)
        } else {
            policy_config::load_app_install_with_security(&self.state_dir, false)
        };
        #[cfg(not(test))]
        let res = policy_config::load_app_install(&self.state_dir);
        res.map_err(|err| {
            ActionError::coded(
                error_code::HOST_REFUSED,
                format!("invalid local app-install.toml policy: {err}"),
            )
        })
    }

    /// Resolves the trusted Apple Team IDs allowed to sign installed `.app` bundles when
    /// falling back to a legacy built-in app target:
    /// 1. Local root-owned `<state_dir>/app-install.toml` (if loaded).
    /// 2. Fallback to the running `orbit-agent` binary's own verified Apple Team ID (or
    ///    `ORBIT_APPLE_TEAM_ID`) during rolling upgrades before `app-install.toml` is written.
    fn resolve_trusted_team_ids_from(
        &self,
        policy: Option<&policy_config::AppInstallPolicy>,
    ) -> Result<Vec<String>, ActionError> {
        if let Some(policy) = policy {
            return Ok(policy.trusted_team_ids.clone());
        }
        #[cfg(test)]
        if let Some(ids) = &self.trusted_team_ids_override {
            return Ok(ids.clone());
        }
        #[cfg(target_os = "macos")]
        {
            let team_id =
                orbit_agent_tools::agent_install::macos_signature::resolve_trusted_team_id()
                    .map_err(|err| {
                        ActionError::coded(
                            error_code::HOST_REFUSED,
                            format!(
                                "macos.app_install requires app-install.toml or a signed orbit-agent binary ({err})"
                            ),
                        )
                    })?;
            Ok(vec![team_id])
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(ActionError::coded(
                error_code::HOST_REFUSED,
                "macos.app_install requires macOS or app-install.toml",
            ))
        }
    }

    /// Returns `(uid, gid)` ownership to apply when running as root (`geteuid() == 0`) for
    /// [`MacAppInstallScope::UserApplications`], or `None` when no ownership transfer is needed.
    fn user_applications_owner(
        &self,
        scope: MacAppInstallScope,
    ) -> Result<Option<(u32, u32)>, ActionError> {
        if scope == MacAppInstallScope::UserApplications && current_effective_uid() == 0 {
            let ids = self.primary_user_ids.ok_or_else(|| {
                ActionError::coded(
                    error_code::HOST_REFUSED,
                    "user_applications install_scope under root requires resolved primary_user uid/gid",
                )
            })?;
            Ok(Some(ids))
        } else {
            Ok(None)
        }
    }

    /// Returns the numeric UID whose `gui/<uid>` launchd domain hosts per-user services.
    fn primary_user_uid(&self) -> Option<u32> {
        self.primary_user_ids.map(|(uid, _)| uid).or_else(|| {
            let euid = current_effective_uid();
            (euid != 0).then_some(euid)
        })
    }

    fn target_applications_dir(&self, scope: MacAppInstallScope) -> Result<PathBuf, ActionError> {
        match scope {
            MacAppInstallScope::Applications => Ok(self.system_applications_dir.clone()),
            MacAppInstallScope::UserApplications => {
                let home = self.user_home_dir.as_ref().ok_or_else(|| {
                    ActionError::coded(
                        error_code::HOST_REFUSED,
                        "user_applications install_scope requires a configured non-root primary_user",
                    )
                })?;
                if !home.is_absolute() {
                    return Err(ActionError::coded(
                        error_code::HOST_REFUSED,
                        "resolved primary_user home directory must be absolute",
                    ));
                }
                Ok(home.join("Applications"))
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn remote_control_release(&self, console: u32) -> Option<(PathBuf, String)> {
        let app = ApprovedMacApp::RemoteControl;
        let record = read_installed_record(&self.receipt_path(app))?;
        if record.install_scope == MacAppInstallScope::UserApplications
            && self.primary_user_uid() != Some(console)
        {
            return None;
        }
        let path = self
            .target_applications_dir(record.install_scope)
            .ok()?
            .join(app.app_name());
        (record.app == app
            && record.remote_control_team.is_some()
            && path == Path::new(&record.install_path)
            && is_real_directory(&path))
        .then_some((path, record.archive_sha256))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn remote_control_team(&self) -> Option<String> {
        let policy = self.load_install_policy().ok()?;
        let app = ApprovedMacApp::RemoteControl;
        let record = read_installed_record(&self.receipt_path(app))?;
        let team = record.remote_control_team?;
        if let Some(target) = policy.as_ref().and_then(|p| p.app(app.slug())) {
            target.identity_for_bundle_id(app.bundle_id())?;
            if let Some(required) = &target.team_id {
                return (required == &team).then_some(team);
            }
        }
        let trusted = self.resolve_trusted_team_ids_from(policy.as_ref()).ok()?;
        trusted.contains(&team).then_some(team)
    }

    fn receipt_path(&self, app: impl Into<AppInstallTarget>) -> PathBuf {
        let target: AppInstallTarget = app.into();
        self.state_dir
            .join("app-installs")
            .join(format!("{}.json", target.slug()))
    }

    /// Whether an app on device `app_dev` can be renamed into a rollback slot on `rollback_dev`.
    fn shares_rollback_mount(&self, app_dev: u64, rollback_dev: u64) -> bool {
        #[cfg(test)]
        if self.rollback_on_other_mount {
            return false;
        }
        app_dev == rollback_dev
    }

    fn staging_root(&self) -> PathBuf {
        self.state_dir.join("app-install-staging")
    }

    fn rollback_app_root(&self, app: impl Into<AppInstallTarget>) -> PathBuf {
        let target: AppInstallTarget = app.into();
        self.state_dir
            .join("app-install-rollback")
            .join(target.slug())
    }
}

/// Maximum byte length allowed for a bounded relative resource symlink target inside an opted-in
/// nested bundle helper (`<nested_bundle>/Contents/MacOS/<name> -> ../Resources/<path>`).
const MAX_BOUNDED_RESOURCE_SYMLINK_TARGET_BYTES: usize = 256;

/// Resolved helper verification entry (from local `app-install.toml` or legacy built-in fallback).
#[derive(Debug, Clone)]
struct ResolvedInstallHelper {
    relative_path: String,
    identifier: String,
    nested_bundle_path: Option<String>,
    containing_bundle_path: Option<String>,
    allow_relative_resource_symlinks: bool,
}

/// Bounded symlink allowance enforced during archive extraction for one install order.
#[derive(Debug, Clone, Default)]
struct InstallSymlinkPolicy {
    /// Nested helper bundle paths (e.g. `Contents/Helpers/Acme Helper.app`) that opted into
    /// bounded `<nested>/Contents/MacOS/<name> -> ../Resources/<relative_safe_path>` symlinks.
    allowed_resource_symlink_bundles: BTreeSet<String>,
    /// Permits internal relative symlinks strictly inside `Contents/Frameworks/*.framework/` for
    /// apps declaring `requires_cef_runtime = true` or Team-ID trust-anchor installs.
    allow_framework_bundle_symlinks: bool,
    /// Permits bounded relative symlinks strictly inside any bundle's `Contents/Resources/`
    /// subtree (outer app or nested `.app`/`.appex`/`.xpc`/`.framework` bundles) in Team-ID
    /// trust-anchor mode.
    allow_bundle_resources_symlinks: bool,
    /// Permits bounded, non-executable, non-Mach-O
    /// `<bundle>/Contents/MacOS/<safe-leaf> -> ../Resources/<safe-rel>` data symlinks (targeting
    /// either a regular non-executable non-Mach-O file or a pure-data directory) for the outer
    /// `.app` and valid nested bundles in Team-ID trust-anchor mode.
    allow_team_anchor_macos_resource_symlinks: bool,
}

/// Maximum recursion depth when validating a pure-data directory targeted by a bounded
/// `<bundle>/Contents/MacOS/<leaf> -> ../Resources/<dir>` symlink.
const MAX_BOUNDED_RESOURCE_DIR_DEPTH: usize = 32;

/// Maximum filesystem entries inspected when validating a pure-data directory targeted by a
/// bounded `<bundle>/Contents/MacOS/<leaf> -> ../Resources/<dir>` symlink.
const MAX_BOUNDED_RESOURCE_DIR_ENTRIES: usize = MAX_APP_ARCHIVE_ENTRIES;

/// Maximum directory depth walked during Team-ID trust-anchor bundle verification.
const MAX_TEAM_ANCHOR_WALK_DEPTH: usize = 32;

/// Maximum filesystem entries walked during Team-ID trust-anchor bundle verification.
const MAX_TEAM_ANCHOR_WALK_ENTRIES: usize = MAX_APP_ARCHIVE_ENTRIES;

/// Resolved install specification for one `macos.app_install` order, preferring local root-owned
/// `app-install.toml` `[[apps]]`, falling back to legacy built-in `ApprovedMacApp`, and finally
/// supporting opt-in Team-ID trust-anchor mode for custom targets when enabled in `app-install.toml`.
#[derive(Debug, Clone)]
struct ResolvedInstallSpec {
    primary_app_name: String,
    /// Other archive roots of the ordered identity, normalized to `primary_app_name`.
    legacy_app_names: Vec<String>,
    /// Every other `(directory name, bundle ID)` this app is approved under. A managed install at
    /// one of them is retired when the ordered identity lands (see [`managed_retired_app_path`]).
    retired_apps: Vec<(String, String)>,
    executable_name: String,
    allowed_executable_names: Vec<String>,
    running_executable_names: Vec<String>,
    icon_name: Option<String>,
    commit_plist_key: Option<String>,
    allow_restart_if_running: bool,
    guard_unrelated_destination: bool,
    requires_cef_runtime: bool,
    reload_launch_agents: Vec<(String, bool)>,
    helper_layouts: Vec<Vec<ResolvedInstallHelper>>,
    legacy_builtin: Option<ApprovedMacApp>,
    team_anchor_mode: bool,
}

impl ResolvedInstallSpec {
    fn main_executable_path(&self) -> String {
        format!("Contents/MacOS/{}", self.executable_name)
    }

    fn allowed_main_executable_paths(&self) -> Vec<String> {
        self.allowed_executable_names
            .iter()
            .map(|exe| format!("Contents/MacOS/{exe}"))
            .collect()
    }

    fn icon_relative_path(&self) -> Option<String> {
        self.icon_name
            .as_deref()
            .map(|icon| format!("Contents/Resources/{icon}.icns"))
    }

    fn matches_icon_plist_value(&self, value: &str) -> bool {
        self.icon_name
            .as_deref()
            .is_some_and(|icon| value.strip_suffix(".icns").unwrap_or(value) == icon)
    }

    fn symlink_policy(&self) -> InstallSymlinkPolicy {
        if self.team_anchor_mode {
            return InstallSymlinkPolicy {
                allowed_resource_symlink_bundles: BTreeSet::new(),
                allow_framework_bundle_symlinks: true,
                allow_bundle_resources_symlinks: true,
                allow_team_anchor_macos_resource_symlinks: true,
            };
        }
        let allowed_resource_symlink_bundles = self
            .helper_layouts
            .iter()
            .flatten()
            .filter(|h| h.allow_relative_resource_symlinks)
            .filter_map(|h| h.nested_bundle_path.clone())
            .collect();
        InstallSymlinkPolicy {
            allowed_resource_symlink_bundles,
            allow_framework_bundle_symlinks: self.requires_cef_runtime,
            allow_bundle_resources_symlinks: false,
            allow_team_anchor_macos_resource_symlinks: false,
        }
    }

    fn select_helper_layout(&self, app_path: &Path) -> Vec<ResolvedInstallHelper> {
        if let Some(builtin) = self.legacy_builtin {
            let selected = builtin
                .select_helper_layout(|rel| fs::symlink_metadata(app_path.join(rel)).is_ok());
            return selected
                .iter()
                .map(|h| ResolvedInstallHelper {
                    relative_path: h.relative_path().to_owned(),
                    identifier: h.identifier().to_owned(),
                    nested_bundle_path: h.nested_bundle_path().map(str::to_owned),
                    containing_bundle_path: h.containing_bundle_path().map(str::to_owned),
                    allow_relative_resource_symlinks: false,
                })
                .collect();
        }
        if self.helper_layouts.is_empty() {
            return Vec::new();
        }
        if self.helper_layouts.len() == 1 {
            return self.helper_layouts[0].clone();
        }
        // Choose the most specific layout whose declared nested bundles and helper executables are
        // present on disk; `verify_macos_dir_entries` then enforces exact directory contents.
        self.helper_layouts
            .iter()
            .filter(|layout| {
                layout.iter().all(|h| {
                    let exec_ok = fs::symlink_metadata(app_path.join(&h.relative_path)).is_ok();
                    let nested_ok = h
                        .nested_bundle_path
                        .as_deref()
                        .is_none_or(|p| fs::symlink_metadata(app_path.join(p)).is_ok());
                    exec_ok && nested_ok
                })
            })
            .max_by_key(|layout| layout.len())
            .cloned()
            .unwrap_or_else(|| self.helper_layouts[0].clone())
    }
}

/// Resolves `order` against local root-owned `app-install.toml` FIRST, falling back cleanly to
/// legacy built-in `ApprovedMacApp` only when no `[[apps]]` entry exists for a built-in slug.
/// Fails closed on unknown targets, untrusted Team IDs, disallowed scopes, or policy mismatches.
fn resolve_install_spec(
    env: &InstallEnv,
    order: &AppInstallOrder,
) -> Result<ResolvedInstallSpec, ActionError> {
    let policy = env.load_install_policy()?;
    if let Some(policy_ref) = policy.as_ref()
        && let Some(app_policy) = policy_ref.app(order.app.slug())
    {
        let Some(identity) = app_policy.identity_for_bundle_id(&order.expected_bundle_id) else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "expected_bundle_id {:?} is not approved for app {:?} in local app-install.toml",
                    order.expected_bundle_id, app_policy.id
                ),
            ));
        };
        if !app_policy.allowed_scopes.contains(&order.install_scope) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "install_scope {:?} is not permitted for app {:?} in local app-install.toml",
                    order.install_scope, app_policy.id
                ),
            ));
        }
        if order.restart_if_running && !app_policy.allow_restart_if_running {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "restart_if_running is not permitted for app {:?} in local app-install.toml",
                    app_policy.id
                ),
            ));
        }
        if order.expected_cef_runtime.is_some() != app_policy.requires_cef_runtime {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                if app_policy.requires_cef_runtime {
                    format!(
                        "expected_cef_runtime is required for app {:?} in local app-install.toml",
                        app_policy.id
                    )
                } else {
                    format!(
                        "expected_cef_runtime is not permitted for app {:?} in local app-install.toml",
                        app_policy.id
                    )
                },
            ));
        }
        let trusted_teams: Vec<&str> = match &app_policy.team_id {
            Some(specific) => vec![specific.as_str()],
            None => policy_ref
                .trusted_team_ids
                .iter()
                .map(String::as_str)
                .collect(),
        };
        if !trusted_teams.contains(&order.expected_team_id.as_str()) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "order expected_team_id {} is not trusted for app {:?} in local app-install.toml",
                    order.expected_team_id, app_policy.id
                ),
            ));
        }
        return Ok(ResolvedInstallSpec {
            primary_app_name: identity.primary_app_name().to_owned(),
            legacy_app_names: identity.legacy_app_names().to_vec(),
            retired_apps: retired_apps(
                identity.primary_app_name(),
                app_policy.identities.iter().flat_map(|id| {
                    id.app_names
                        .iter()
                        .map(|name| (name.as_str(), id.bundle_id.as_str()))
                }),
            ),
            executable_name: identity.executable.clone(),
            allowed_executable_names: vec![identity.executable.clone()],
            running_executable_names: app_policy
                .identities
                .iter()
                .map(|id| id.executable.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            icon_name: app_policy.icon_name.clone(),
            commit_plist_key: app_policy.commit_plist_key.clone(),
            allow_restart_if_running: app_policy.allow_restart_if_running,
            guard_unrelated_destination: app_policy.guard_unrelated_destination,
            requires_cef_runtime: app_policy.requires_cef_runtime,
            reload_launch_agents: app_policy
                .reload_launch_agents
                .iter()
                .map(|la| (la.label.clone(), la.required))
                .collect(),
            helper_layouts: app_policy
                .helper_layouts
                .iter()
                .map(|layout| {
                    layout
                        .iter()
                        .map(|h| ResolvedInstallHelper {
                            relative_path: h.relative_path.clone(),
                            identifier: h.identifier.clone(),
                            nested_bundle_path: h.nested_bundle_path.clone(),
                            containing_bundle_path: h.containing_bundle_path.clone(),
                            allow_relative_resource_symlinks: h.allow_relative_resource_symlinks,
                        })
                        .collect()
                })
                .collect(),
            legacy_builtin: None,
            team_anchor_mode: false,
        });
    }

    if let Some(builtin) = order.app.as_builtin() {
        let trusted_team_ids = env.resolve_trusted_team_ids_from(policy.as_ref())?;
        if !trusted_team_ids
            .iter()
            .any(|t| t == &order.expected_team_id)
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "order expected_team_id {} is not in this host's trusted Apple Team IDs",
                    order.expected_team_id
                ),
            ));
        }

        let reload_launch_agents = if builtin == ApprovedMacApp::Station {
            orbit_agent::conn_guest::host::LAUNCHD_LABELS
                .into_iter()
                .map(|label| (label.to_owned(), true))
                .collect()
        } else {
            Vec::new()
        };

        let names = install_names(builtin, &order.expected_bundle_id)?;
        let primary_app_name = names[0].to_owned();
        let legacy_app_names: Vec<String> = names[1..].iter().map(|s| (*s).to_owned()).collect();
        let retired_apps = retired_apps(
            names[0],
            builtin
                .bundle()
                .identities()
                .iter()
                .flat_map(|id| id.names().iter().map(|name| (*name, id.bundle_id()))),
        );
        let allowed_executable_names: Vec<String> = builtin
            .bundle()
            .identities()
            .iter()
            .filter(|id| id.bundle_id() == order.expected_bundle_id)
            .map(|id| id.executable_name().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let running_executable_names: Vec<String> = builtin
            .bundle()
            .identities()
            .iter()
            .map(|id| id.executable_name().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let executable_name = allowed_executable_names
            .first()
            .cloned()
            .unwrap_or_else(|| builtin.executable_name().to_owned());

        return Ok(ResolvedInstallSpec {
            primary_app_name,
            // An app that was renamed can meet an unrelated app at its new name.
            guard_unrelated_destination: !retired_apps.is_empty(),
            legacy_app_names,
            retired_apps,
            executable_name,
            allowed_executable_names,
            running_executable_names,
            icon_name: (builtin != ApprovedMacApp::RemoteControl)
                .then(|| builtin.icon_name().to_owned()),
            commit_plist_key: Some(builtin.source_commit_plist_key().to_owned()),
            allow_restart_if_running: builtin.allows_restart_if_running(),
            requires_cef_runtime: builtin.allows_cef_runtime(),
            reload_launch_agents,
            helper_layouts: Vec::new(),
            legacy_builtin: Some(builtin),
            team_anchor_mode: false,
        });
    }

    // Opt-in Team-ID trust-anchor mode for custom targets not explicitly listed in `[[apps]]`.
    if let Some(policy_ref) = policy.as_ref()
        && policy_ref.allow_team_signed_apps
    {
        if !policy_ref
            .trusted_team_ids
            .iter()
            .any(|t| t == &order.expected_team_id)
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "order expected_team_id {} is not in this host's trusted Apple Team IDs",
                    order.expected_team_id
                ),
            ));
        }
        if !policy_ref
            .default_allowed_scopes
            .contains(&order.install_scope)
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "install_scope {:?} is not permitted by default_allowed_scopes in local app-install.toml",
                    order.install_scope
                ),
            ));
        }
        if order.restart_if_running {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "restart_if_running is not permitted in Team-ID trust-anchor mode",
            ));
        }
        if order.expected_cef_runtime.is_some() {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "expected_cef_runtime is not permitted in Team-ID trust-anchor mode",
            ));
        }
        if !is_valid_bundle_identifier(&order.expected_bundle_id)
            || !policy_ref.allows_team_anchor_bundle_id(&order.expected_bundle_id)
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "expected_bundle_id {:?} is not permitted by allowed_bundle_id_prefixes in local app-install.toml",
                    order.expected_bundle_id
                ),
            ));
        }
        return Ok(ResolvedInstallSpec {
            primary_app_name: String::new(),
            legacy_app_names: Vec::new(),
            retired_apps: Vec::new(),
            executable_name: String::new(),
            allowed_executable_names: Vec::new(),
            running_executable_names: Vec::new(),
            icon_name: None,
            commit_plist_key: None,
            allow_restart_if_running: false,
            guard_unrelated_destination: true,
            requires_cef_runtime: false,
            reload_launch_agents: Vec::new(),
            helper_layouts: Vec::new(),
            legacy_builtin: None,
            team_anchor_mode: true,
        });
    }

    Err(ActionError::coded(
        error_code::POLICY_VIOLATION,
        format!(
            "app target {:?} is not configured in local app-install.toml",
            order.app.slug()
        ),
    ))
}

/// Persisted local state record at `<state_dir>/app-installs/<app>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InstalledAppRecord {
    app: AppInstallTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_control_team: Option<String>,
    source_commit: String,
    release_version: String,
    archive_sha256: String,
    install_path: String,
    install_scope: MacAppInstallScope,
    installed_at: DateTime<Utc>,
}

/// Boxed future helper for object-safe async archive fetching.
pub(crate) type FetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(u64, String), ActionError>> + Send + 'a>>;

/// Seam for streaming a signed release archive from `download_url` into a private staging file.
pub(crate) trait ArchiveFetcher: Send + Sync {
    /// Streams `download_url` into `dest`, aborting immediately if bytes exceed `expected_bytes`,
    /// verifying exact byte length + SHA-256, and never leaking query params in errors.
    fn fetch<'a>(
        &'a self,
        download_url: &'a str,
        dest: &'a Path,
        expected_bytes: u64,
        expected_sha256: &'a str,
        controls: &'a RunControls,
    ) -> FetchFuture<'a>;
}

/// Production streaming HTTPS fetcher built on [`orbit_http::hardened_client`] (`Policy::none()`).
pub(crate) struct HttpArchiveFetcher;

impl ArchiveFetcher for HttpArchiveFetcher {
    fn fetch<'a>(
        &'a self,
        download_url: &'a str,
        dest: &'a Path,
        expected_bytes: u64,
        expected_sha256: &'a str,
        controls: &'a RunControls,
    ) -> FetchFuture<'a> {
        Box::pin(async move {
            download_archive_streaming(
                download_url,
                download_url,
                dest,
                expected_bytes,
                expected_sha256,
                controls,
            )
            .await
        })
    }
}

/// Streams an archive from `request_url` into `dest` using Orbit's hardened HTTP client
/// (`redirect::Policy::none()`, `no_proxy()`, explicit connect/read/total timeouts).
///
/// `display_url` is redacted before appearing in any diagnostic; `request_url` is never echoed.
async fn download_archive_streaming(
    request_url: &str,
    display_url: &str,
    dest: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    controls: &RunControls,
) -> Result<(u64, String), ActionError> {
    check_not_fenced(controls)?;
    let redacted = redact_download_url(display_url);

    let client = orbit_http::hardened_client(DOWNLOAD_CONNECT_TIMEOUT, DOWNLOAD_READ_TIMEOUT)
        .timeout(DOWNLOAD_TOTAL_TIMEOUT)
        .build()
        .map_err(|_| {
            ActionError::coded(
                error_code::DOWNLOAD_FAILED,
                format!("failed to build hardened HTTP client for {redacted}"),
            )
        })?;

    let mut response = client.get(request_url).send().await.map_err(|err| {
        let reason = classify_reqwest_error(&err);
        ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!("archive download failed ({reason}) for {redacted}"),
        )
    })?;

    let status = response.status();
    if status.is_redirection() {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!(
                "archive download refused unexpected HTTP redirect ({}) for {redacted}",
                status.as_u16()
            ),
        ));
    }
    if !status.is_success() {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!(
                "archive download returned HTTP {} for {redacted}",
                status.as_u16()
            ),
        ));
    }

    if let Some(declared_len) = response.content_length()
        && declared_len != expected_bytes
    {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            format!(
                "archive Content-Length ({declared_len}) does not match expected_archive_bytes ({expected_bytes}) for {redacted}"
            ),
        ));
    }

    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dest)
        .map_err(|_| {
            ActionError::coded(
                error_code::DOWNLOAD_FAILED,
                "failed to create private staging archive file",
            )
        })?;

    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    while let Some(chunk) = response.chunk().await.map_err(|err| {
        let reason = classify_reqwest_error(&err);
        ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!("archive stream interrupted ({reason}) for {redacted}"),
        )
    })? {
        check_not_fenced(controls)?;
        let chunk_len = u64::try_from(chunk.len()).map_err(|_| {
            ActionError::coded(error_code::DOWNLOAD_MISMATCH, "archive chunk size overflow")
        })?;
        total_bytes = total_bytes.checked_add(chunk_len).ok_or_else(|| {
            ActionError::coded(error_code::DOWNLOAD_MISMATCH, "archive byte count overflow")
        })?;
        if total_bytes > expected_bytes {
            return Err(ActionError::coded(
                error_code::DOWNLOAD_MISMATCH,
                format!(
                    "archive stream exceeded expected_archive_bytes ({expected_bytes}) for {redacted}"
                ),
            ));
        }
        hasher.update(&chunk);
        out.write_all(&chunk).map_err(|_| {
            ActionError::coded(
                error_code::DOWNLOAD_FAILED,
                "failed to write staging archive chunk",
            )
        })?;
    }

    out.flush().and_then(|()| out.sync_all()).map_err(|_| {
        ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            "failed to flush staging archive file",
        )
    })?;

    if total_bytes != expected_bytes {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            format!(
                "downloaded archive size ({total_bytes}) does not match expected_archive_bytes ({expected_bytes}) for {redacted}"
            ),
        ));
    }

    let actual_sha256 = hex_digest(&hasher.finalize());
    if actual_sha256 != expected_sha256 {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            format!("downloaded archive SHA-256 mismatch for {redacted}"),
        ));
    }

    Ok((total_bytes, actual_sha256))
}

/// Classifies a `reqwest::Error` without ever reading or formatting its embedded URL.
fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect error"
    } else if err.is_redirect() {
        "redirect refused"
    } else if err.is_body() {
        "body read error"
    } else if err.is_decode() {
        "decode error"
    } else if err.is_request() {
        "request error"
    } else {
        "transport error"
    }
}

/// Parsed top-level fields from `launchctl print gui/<uid>/<label>`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LaunchdJobStatus {
    state: Option<String>,
    pid: Option<u32>,
    program: Option<PathBuf>,
}

/// Verification, launchd control, and process-observation seam for macOS `.app` bundles.
///
/// Production code uses [`SystemBundleVerifier`] invoking fixed `/usr/bin/codesign`,
/// `/usr/bin/plutil`, `/usr/bin/pgrep`, `/bin/launchctl`, and `proc_pidpath`; unit tests inject
/// deterministic fakes on both Linux and macOS.
pub(crate) trait BundleVerifier: Send + Sync {
    /// Reads `Contents/Info.plist` as XML text.
    fn read_info_plist_xml(
        &self,
        app_path: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError>;

    /// Runs `codesign --verify [--deep] --strict --verbose=2 <target>`.
    fn codesign_verify(
        &self,
        target: &Path,
        deep: bool,
        controls: &RunControls,
    ) -> Result<(), ActionError>;

    /// Runs `codesign -dvv <target>` and returns combined stdout + stderr.
    fn codesign_details(
        &self,
        target: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError>;

    /// Non-destructively checks whether `executable_name` is currently running.
    fn is_app_running(&self, executable_names: &[String]) -> bool;

    /// Runs `launchctl print <target>` and returns `Some(stdout)` when loaded or `None` otherwise.
    fn launchctl_print(
        &self,
        target: &str,
        controls: &RunControls,
    ) -> Result<Option<String>, ActionError>;

    /// Runs `launchctl kickstart -k <target>` (sends `SIGTERM` to the running instance and starts
    /// the replacement).
    fn launchctl_kickstart(&self, target: &str, controls: &RunControls) -> Result<(), ActionError>;

    /// Returns the resolved executable path of `pid` (via `proc_pidpath` on macOS).
    fn process_executable_path(&self, pid: u32) -> Option<PathBuf>;
}

/// Real macOS bundle verifier invoking fixed `/usr/bin/codesign`, `/usr/bin/plutil`,
/// `/usr/bin/pgrep`, and `/bin/launchctl` binaries.
pub(crate) struct SystemBundleVerifier;

impl SystemBundleVerifier {
    fn run_fixed(
        tool: &str,
        args: &[&str],
        timeout: Duration,
        controls: &RunControls,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        check_not_fenced(controls)?;
        let runner = SystemToolRunner {
            cancel: controls.cancel.clone(),
        };
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(tool.to_owned());
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        runner.run(&argv, timeout).map_err(|err| match err {
            ToolRunError::Cancelled => orbit_proto::rpc::cancelled(),
            ToolRunError::Failed(detail) => {
                ActionError::coded(error_code::VERIFY_FAILED, format!("{context}: {detail}"))
            }
        })
    }
}

/// Maximum raw `Contents/Info.plist` size accepted before invoking `plutil` (1 MiB).
const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;

/// Opens `Contents/Info.plist` safely (`O_NOFOLLOW | O_CLOEXEC`, bounded `<= 1 MiB`) and, when the
/// raw file is not a binary plist (`b"bplist"`), validates its raw UTF-8 XML with
/// [`parse_top_level_plist_values`] BEFORE `plutil` runs so `plutil` can never silently strip
/// `<!ENTITY>` declarations or deduplicate duplicate `<key>` entries.
fn validate_raw_info_plist_before_plutil(plist_path: &Path) -> Result<(), ActionError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(plist_path)
        .map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "failed to open Contents/Info.plist as a regular non-symlink file",
            )
        })?;
    let meta = file.metadata().map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "failed to inspect Contents/Info.plist metadata",
        )
    })?;
    if !meta.is_file() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/Info.plist must be a regular file",
        ));
    }
    if meta.len() > MAX_INFO_PLIST_BYTES {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/Info.plist exceeds maximum allowed size (1 MiB)",
        ));
    }
    let mut raw = Vec::new();
    file.take(MAX_INFO_PLIST_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "failed to read Contents/Info.plist",
            )
        })?;
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MAX_INFO_PLIST_BYTES {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/Info.plist exceeds maximum allowed size (1 MiB)",
        ));
    }
    if raw.starts_with(b"bplist") {
        return Ok(());
    }
    let xml = String::from_utf8(raw).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/Info.plist XML is not valid UTF-8",
        )
    })?;
    parse_top_level_plist_values(&xml).map_err(remap_verify_error)?;
    Ok(())
}

impl BundleVerifier for SystemBundleVerifier {
    fn read_info_plist_xml(
        &self,
        app_path: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError> {
        let plist_path = app_path.join("Contents").join("Info.plist");
        validate_raw_info_plist_before_plutil(&plist_path)?;
        let plist_str = path_str(&plist_path, error_code::VERIFY_FAILED)?;
        let out = Self::run_fixed(
            PLUTIL_PATH,
            &["-convert", "xml1", "-o", "-", plist_str],
            QUICK_VERIFY_TIMEOUT,
            controls,
            "plutil convert Info.plist",
        )?;
        if !out.success {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("plutil convert Info.plist failed (exit status {code})"),
            ));
        }
        Ok(out.stdout)
    }

    fn codesign_verify(
        &self,
        target: &Path,
        deep: bool,
        controls: &RunControls,
    ) -> Result<(), ActionError> {
        let target_str = path_str(target, error_code::VERIFY_FAILED)?;
        let args: Vec<&str> = if deep {
            vec!["--verify", "--deep", "--strict", "--verbose=2", target_str]
        } else {
            vec!["--verify", "--strict", "--verbose=2", target_str]
        };
        let out = Self::run_fixed(
            CODESIGN_PATH,
            &args,
            if deep {
                DEEP_VERIFY_TIMEOUT
            } else {
                QUICK_VERIFY_TIMEOUT
            },
            controls,
            "codesign verify",
        )?;
        if !out.success {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("codesign verify failed (exit status {code})"),
            ));
        }
        Ok(())
    }

    fn codesign_details(
        &self,
        target: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError> {
        let target_str = path_str(target, error_code::VERIFY_FAILED)?;
        let out = Self::run_fixed(
            CODESIGN_PATH,
            &["-dvv", target_str],
            QUICK_VERIFY_TIMEOUT,
            controls,
            "codesign details",
        )?;
        if !out.success {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("codesign -dvv failed (exit status {code})"),
            ));
        }
        Ok(format!("{}\n{}", out.stdout, out.stderr))
    }

    fn is_app_running(&self, executable_names: &[String]) -> bool {
        let runner = SystemToolRunner { cancel: None };
        executable_names.iter().any(|name| {
            let argv = vec![PGREP_PATH.to_owned(), "-x".to_owned(), name.clone()];
            matches!(runner.run(&argv, PGREP_TIMEOUT), Ok(out) if out.success)
        })
    }

    fn launchctl_print(
        &self,
        target: &str,
        controls: &RunControls,
    ) -> Result<Option<String>, ActionError> {
        let out = Self::run_fixed(
            LAUNCHCTL_PATH,
            &["print", target],
            LAUNCHCTL_TIMEOUT,
            controls,
            "launchctl print",
        )
        .map_err(remap_swap_error)?;
        Ok(out.success.then_some(out.stdout))
    }

    fn launchctl_kickstart(&self, target: &str, controls: &RunControls) -> Result<(), ActionError> {
        let out = Self::run_fixed(
            LAUNCHCTL_PATH,
            &["kickstart", "-k", target],
            LAUNCHCTL_TIMEOUT,
            controls,
            "launchctl kickstart",
        )
        .map_err(remap_swap_error)?;
        if out.success {
            return Ok(());
        }
        let code = out
            .code
            .map_or_else(|| "signal".to_owned(), |c| c.to_string());
        Err(ActionError::coded(
            error_code::SWAP_FAILED,
            format!("launchctl kickstart -k {target} failed (exit status {code})"),
        ))
    }

    fn process_executable_path(&self, pid: u32) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            let pid = libc::c_int::try_from(pid).ok()?;
            let mut buf = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let size = u32::try_from(buf.len()).ok()?;
            // SAFETY: `buf` is writable for `size` bytes and outlives the call.
            let written = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), size) };
            buf.truncate(usize::try_from(written).ok().filter(|n| *n > 0)?);
            Some(PathBuf::from(OsString::from_vec(buf)))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            None
        }
    }
}

fn remap_swap_error(err: ActionError) -> ActionError {
    if err.code() == orbit_proto::rpc::CANCELLED {
        err
    } else {
        ActionError::coded(error_code::SWAP_FAILED, err.message().to_owned())
    }
}

/// RAII staging directory guard: removes `<state_dir>/app-install-staging/<uuid>` cleanly via
/// `spawn_blocking` on normal completion ([`Self::cleanup`]) and falls back to synchronous
/// removal in [`Drop`] on cancellation or panic so unverified artifacts never leak.
struct StagingGuard {
    dir: Option<PathBuf>,
}

impl StagingGuard {
    fn create(staging_root: &Path) -> Result<Self, ActionError> {
        ensure_private_dir(staging_root, error_code::STATE_FAILED)?;
        let dir = staging_root.join(Uuid::new_v4().to_string());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|_| {
                ActionError::coded(
                    error_code::STATE_FAILED,
                    "failed to create private app-install staging directory",
                )
            })?;
        Ok(Self { dir: Some(dir) })
    }

    fn path(&self) -> &Path {
        self.dir.as_deref().unwrap_or_else(|| Path::new(""))
    }

    fn archive_path(&self) -> PathBuf {
        self.path().join("archive.zip")
    }

    fn extract_root(&self) -> PathBuf {
        self.path().join("extracted")
    }

    /// Removes the staging directory on a blocking worker thread so Tokio workers stay responsive.
    async fn cleanup(mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_dir_all(&dir);
            })
            .await;
        }
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// Removes any orphaned `<state_dir>/app-install-staging/*` directories left by a prior crash.
/// Safe to invoke only while [`APP_INSTALL_LOCK`] is held.
fn sweep_orphaned_staging(staging_root: &Path) {
    let Ok(entries) = fs::read_dir(staging_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Executes one sealed `macos.app_install` order using production HTTP download and macOS
/// verification tools.
pub(crate) async fn run_with_controls(
    env: &InstallEnv,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    let fetcher = HttpArchiveFetcher;
    let verifier: Arc<dyn BundleVerifier> = Arc::new(SystemBundleVerifier);
    run_with_deps(env, &fetcher, verifier, params, controls).await
}

/// Executes one sealed `macos.app_install` order with injectable archive fetcher and bundle
/// verifier dependencies (shared by production and deterministic tests).
pub(crate) async fn run_with_deps(
    env: &InstallEnv,
    fetcher: &dyn ArchiveFetcher,
    verifier: Arc<dyn BundleVerifier>,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    let result = execute_install(env, fetcher, verifier, params, controls).await;
    match result {
        Ok(receipt) => serde_json::to_value(receipt).map_err(|_| {
            ActionError::coded(
                error_code::STATE_FAILED,
                "failed to encode macos.app_install receipt",
            )
        }),
        Err(err) => Err(sanitize_install_error(err)),
    }
}

enum PreDownloadDecision {
    Unchanged(AppInstallReceipt),
    Proceed {
        staging: StagingGuard,
        previous_commit: Option<String>,
    },
}

async fn execute_install(
    env: &InstallEnv,
    fetcher: &dyn ArchiveFetcher,
    verifier: Arc<dyn BundleVerifier>,
    params: &Value,
    controls: &RunControls,
) -> Result<AppInstallReceipt, ActionError> {
    // Step 1: Parse and statically validate AppInstallOrder before touching lock, disk, or network.
    // Never echo raw serde error text, which could embed presigned URL query parameters from
    // malformed field values.
    let order: AppInstallOrder = serde_json::from_value(params.clone()).map_err(|_| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            "invalid macos.app_install order parameters",
        )
    })?;
    order
        .validate()
        .map_err(|msg| ActionError::coded(error_code::VALIDATION_FAILED, msg))?;
    let spec = resolve_install_spec(env, &order)?;
    check_not_fenced(controls)?;

    let dest_dir = env.target_applications_dir(order.install_scope)?;
    let _ = env.user_applications_owner(order.install_scope)?;
    let fixed_live_app = if spec.team_anchor_mode {
        None
    } else {
        let live_app_path = dest_dir.join(&spec.primary_app_name);
        let live_app_path_str = path_str(&live_app_path, error_code::POLICY_VIOLATION)?.to_owned();
        Some((live_app_path, live_app_path_str))
    };

    // Serialize concurrent macos.app_install operations without blocking app_sign / ios_delivery.
    let _guard = app_install_lock().lock().await;
    check_not_fenced(controls)?;

    // Step 2 (offloaded to spawn_blocking so codesign/plutil/pgrep/fs never starve progress acks):
    // Sweep orphaned staging dirs, check persisted receipt + live signed bundle for idempotent
    // short-circuit, reject symlinked destination, and allocate fresh private 0700 staging dir.
    let pre_env = env.clone();
    let pre_order = order.clone();
    let pre_spec = spec.clone();
    let pre_dest_dir = dest_dir.clone();
    let pre_fixed_live = fixed_live_app.clone();
    let pre_verifier = Arc::clone(&verifier);
    let pre_controls = controls.clone();
    let pre_decision = tokio::task::spawn_blocking(move || {
        sweep_orphaned_staging(&pre_env.staging_root());

        let receipt_path = pre_env.receipt_path(pre_order.app.clone());
        let existing_record = read_installed_record(&receipt_path);
        let previous_commit = existing_record
            .as_ref()
            .map(|rec| rec.source_commit.clone())
            .filter(|sha| is_valid_source_commit(sha));

        if let Some((pre_live_path, pre_live_str)) = pre_fixed_live {
            if let Some(rec) = &existing_record
                && rec.app == pre_order.app
                && (pre_order.app != ApprovedMacApp::RemoteControl
                    || rec.remote_control_team.as_ref() == Some(&pre_order.expected_team_id))
                && rec.source_commit == pre_order.source_commit
                && rec.release_version == pre_order.release_version
                && rec.archive_sha256 == pre_order.expected_archive_sha256
                && rec.install_path == pre_live_str
                && is_real_directory(&pre_live_path)
                && verify_bundle_against_order(
                    &pre_live_path,
                    &pre_order,
                    &pre_spec,
                    pre_verifier.as_ref(),
                    &pre_controls,
                )
                .is_ok()
            {
                let running_relaunch_needed =
                    pre_verifier.is_app_running(&pre_spec.running_executable_names);
                return Ok(PreDownloadDecision::Unchanged(AppInstallReceipt {
                    app: pre_order.app,
                    outcome: AppInstallOutcome::Unchanged,
                    source_commit: pre_order.source_commit,
                    release_version: pre_order.release_version,
                    archive_sha256: pre_order.expected_archive_sha256,
                    install_path: pre_live_str,
                    previous_commit,
                    running_relaunch_needed,
                }));
            }

            refuse_rollback_while_conn_runs(
                &pre_env,
                &pre_order,
                &pre_live_path,
                pre_verifier.as_ref(),
            )?;

            // Refuse symlinked or non-directory destination path before downloading anything.
            if let Ok(meta) = fs::symlink_metadata(&pre_live_path)
                && (meta.file_type().is_symlink() || !meta.file_type().is_dir())
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "existing destination app path is not a regular directory",
                ));
            }

            // Guard against silently replacing an unrelated app occupying the destination path.
            if pre_spec.guard_unrelated_destination
                && is_real_directory(&pre_live_path)
                && !app_forwarder::is_forwarder(&pre_live_path)
                && existing_record
                    .as_ref()
                    .is_none_or(|rec| rec.install_path != pre_live_str)
                && !is_verified_app_identity(
                    &pre_live_path,
                    &pre_order.expected_bundle_id,
                    &pre_order.expected_team_id,
                    pre_verifier.as_ref(),
                    &pre_controls,
                )
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "refusing to replace an unrelated app occupying the destination path",
                ));
            }
        } else if let Some(rec) = &existing_record
            && rec.app == pre_order.app
            && rec.install_scope == pre_order.install_scope
            && rec.source_commit == pre_order.source_commit
            && rec.release_version == pre_order.release_version
            && rec.archive_sha256 == pre_order.expected_archive_sha256
        {
            let existing_path = PathBuf::from(&rec.install_path);
            if existing_path.parent() == Some(pre_dest_dir.as_path())
                && existing_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(policy_config::is_valid_app_dir_name)
                && is_real_directory(&existing_path)
                && let Ok(verified_exec) = verify_bundle_against_order(
                    &existing_path,
                    &pre_order,
                    &pre_spec,
                    pre_verifier.as_ref(),
                    &pre_controls,
                )
            {
                let running_relaunch_needed = pre_verifier.is_app_running(&[verified_exec]);
                return Ok(PreDownloadDecision::Unchanged(AppInstallReceipt {
                    app: pre_order.app,
                    outcome: AppInstallOutcome::Unchanged,
                    source_commit: pre_order.source_commit,
                    release_version: pre_order.release_version,
                    archive_sha256: pre_order.expected_archive_sha256,
                    install_path: rec.install_path.clone(),
                    previous_commit,
                    running_relaunch_needed,
                }));
            }
        }

        let staging = StagingGuard::create(&pre_env.staging_root())?;
        Ok(PreDownloadDecision::Proceed {
            staging,
            previous_commit,
        })
    })
    .await
    .map_err(|_| {
        ActionError::coded(
            error_code::STATE_FAILED,
            "macos.app_install pre-check task panicked",
        )
    })??;

    let (staging, previous_commit) = match pre_decision {
        PreDownloadDecision::Unchanged(receipt) => return Ok(receipt),
        PreDownloadDecision::Proceed {
            staging,
            previous_commit,
        } => (staging, previous_commit),
    };

    // Step 3 (async): Direct streaming HTTPS download into private 0700 staging file with exact
    // byte length + SHA-256 verification.
    let archive_path = staging.archive_path();
    let download_result = fetcher
        .fetch(
            &order.download_url,
            &archive_path,
            order.expected_archive_bytes,
            &order.expected_archive_sha256,
            controls,
        )
        .await;
    let (_downloaded_bytes, downloaded_sha256) = match download_result {
        Ok(res) => res,
        Err(err) => {
            staging.cleanup().await;
            return Err(err);
        }
    };
    if downloaded_sha256 != order.expected_archive_sha256 {
        staging.cleanup().await;
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            "verified archive SHA-256 does not match order expected_archive_sha256",
        ));
    }
    if let Err(err) = check_not_fenced(controls) {
        staging.cleanup().await;
        return Err(err);
    }

    // Steps 4, 5, 6, 7 (offloaded to spawn_blocking): Hardened ZIP extraction, deep codesign +
    // helper + Info.plist verification, same-mount/EXDEV-safe atomic swap + post-swap verify +
    // automatic rollback, atomic 0600 receipt persistence, and non-destructive pgrep check.
    let extract_root = staging.extract_root();
    let post_env = env.clone();
    let post_order = order.clone();
    let mut post_spec = spec.clone();
    let post_controls = controls.clone();
    let install_result = tokio::task::spawn_blocking(move || {
        // Step 4: Hardened two-pass ZIP extraction.
        let legacy_refs: Vec<&str> = post_spec
            .legacy_app_names
            .iter()
            .map(String::as_str)
            .collect();
        let allowed_exec_paths = post_spec.allowed_main_executable_paths();
        let icon_rel = post_spec.icon_relative_path();
        let symlink_policy = post_spec.symlink_policy();
        let expected_primary_name =
            (!post_spec.team_anchor_mode).then_some(post_spec.primary_app_name.as_str());
        let staged_app_path = extract_hardened_app_zip_spec(
            &archive_path,
            &extract_root,
            expected_primary_name,
            &legacy_refs,
            &allowed_exec_paths,
            icon_rel.as_deref(),
            &symlink_policy,
        )?;
        check_not_fenced(&post_controls)?;

        let (live_app_path, live_app_path_str) = if let Some(fixed) = fixed_live_app {
            fixed
        } else {
            let discovered_name = staged_app_path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| policy_config::is_valid_app_dir_name(n))
                .ok_or_else(|| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "extracted bundle directory name is not a valid .app name",
                    )
                })?
                .to_owned();
            post_spec.primary_app_name = discovered_name;
            let live_path = dest_dir.join(&post_spec.primary_app_name);
            let live_str = path_str(&live_path, error_code::POLICY_VIOLATION)?.to_owned();
            (live_path, live_str)
        };

        // Step 5: Deep macOS code-signature, Team ID, Info.plist (+ CEF binding), and helper
        // (or recursive nested Mach-O / nested bundle in Team-ID anchor mode) verification.
        let verified_exec = verify_bundle_against_order(
            &staged_app_path,
            &post_order,
            &post_spec,
            verifier.as_ref(),
            &post_controls,
        )?;
        check_not_fenced(&post_controls)?;

        // Team-ID anchor mode discovers `<Name>.app` from the archive, so enforce destination
        // symlink refusal and strict unrelated-app clobber protection before touching disk.
        if post_spec.team_anchor_mode {
            if let Ok(meta) = fs::symlink_metadata(&live_app_path)
                && (meta.file_type().is_symlink() || !meta.file_type().is_dir())
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "existing destination app path is not a regular directory",
                ));
            }
            if is_real_directory(&live_app_path)
                && !is_verified_app_identity(
                    &live_app_path,
                    &post_order.expected_bundle_id,
                    &post_order.expected_team_id,
                    verifier.as_ref(),
                    &post_controls,
                )
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "refusing to replace an unrelated app occupying the destination path",
                ));
            }
        }

        // Step 6: Ensure destination dir, apply primary_user ownership for UserApplications under
        // root, and perform instantaneous same-mount swap + 1-version local rollback + post-swap re-verify.
        let user_owner = post_env.user_applications_owner(post_order.install_scope)?;
        ensure_target_applications_dir(&dest_dir, post_order.install_scope, user_owner)?;
        if let Some((uid, gid)) = user_owner {
            lchown_tree(&staged_app_path, uid, gid).map_err(|_| {
                ActionError::coded(
                    error_code::SWAP_FAILED,
                    "failed to assign primary_user ownership to staged app bundle",
                )
            })?;
        }
        // Again right before the swap: Conn may have been opened during the download.
        refuse_rollback_while_conn_runs(&post_env, &post_order, &live_app_path, verifier.as_ref())?;
        let retired_app_path = managed_retired_app_path(
            &post_env,
            &dest_dir,
            &post_order,
            &post_spec,
            verifier.as_ref(),
            &post_controls,
        );
        remove_spent_forwarders(&dest_dir, &live_app_path, &post_spec, verifier.as_ref());
        let restarted = swap_with_rollback(
            &post_env,
            &dest_dir,
            &staged_app_path,
            &live_app_path,
            retired_app_path.as_ref().map(|(path, _)| path.as_path()),
            &post_order,
            &post_spec,
            user_owner,
            verifier.as_ref(),
            &post_controls,
        )?;
        // A Commander still running only ever looks at the path it was launched from. The install
        // stands without this: it then offers no update until Commander is quit by hand.
        if let Some((path, bundle_id)) = &retired_app_path
            && bundle_id == app_forwarder::COMMANDER_BUNDLE_ID
            && verifier.is_app_running(&[app_forwarder::COMMANDER_EXECUTABLE.to_owned()])
            && let Err(err) = app_forwarder::write(
                path,
                &post_order.source_commit,
                &post_order.release_version,
                |staged| user_owner.map_or(Ok(()), |(uid, gid)| lchown_tree(staged, uid, gid)),
            )
        {
            tracing::warn!(error = %err, "could not leave a forwarder for the running Commander");
        }

        // Step 7: Atomically persist local install record (0600) and return sanitized receipt.
        let receipt_path = post_env.receipt_path(post_order.app.clone());
        let record = InstalledAppRecord {
            app: post_order.app.clone(),
            remote_control_team: (post_order.app == ApprovedMacApp::RemoteControl)
                .then(|| post_order.expected_team_id.clone()),
            source_commit: post_order.source_commit.clone(),
            release_version: post_order.release_version.clone(),
            archive_sha256: post_order.expected_archive_sha256.clone(),
            install_path: live_app_path_str.clone(),
            install_scope: post_order.install_scope,
            installed_at: Utc::now(),
        };
        let record_bytes = serde_json::to_vec_pretty(&record).map_err(|_| {
            ActionError::coded(
                error_code::STATE_FAILED,
                "failed to serialize app install state record",
            )
        })?;
        orbit_atomic_file::publish_file(&receipt_path, &record_bytes, 0o600).map_err(|_| {
            ActionError::coded(
                error_code::STATE_FAILED,
                "failed to atomically persist app install state record",
            )
        })?;

        let running_names = if post_spec.team_anchor_mode {
            vec![verified_exec]
        } else {
            post_spec.running_executable_names.clone()
        };
        let running_relaunch_needed = !restarted && verifier.is_app_running(&running_names);
        Ok(AppInstallReceipt {
            app: post_order.app,
            outcome: AppInstallOutcome::Installed,
            source_commit: post_order.source_commit,
            release_version: post_order.release_version,
            archive_sha256: post_order.expected_archive_sha256,
            install_path: live_app_path_str,
            previous_commit,
            running_relaunch_needed,
        })
    })
    .await
    .map_err(|_| {
        ActionError::coded(
            error_code::STATE_FAILED,
            "macos.app_install execution task panicked",
        )
    });

    // Always clean up staging directory on a blocking thread before returning.
    staging.cleanup().await;
    install_result?
}

/// Returns whether the existing bundle at `app_path` passes deep signature verification and
/// carries exactly `bundle_id` and `team_id` (Developer ID, hardened runtime).
///
/// Version and commit are deliberately not compared: this identifies an older managed copy of the
/// same app, not the release being installed.
fn is_verified_app_identity(
    app_path: &Path,
    bundle_id: &str,
    team_id: &str,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> bool {
    if verifier.codesign_verify(app_path, true, controls).is_err() {
        return false;
    }
    let Ok(details) = verifier.codesign_details(app_path, controls) else {
        return false;
    };
    if verify_signature_details(&details, bundle_id, team_id).is_err() {
        return false;
    }
    verifier
        .read_info_plist_xml(app_path, controls)
        .ok()
        .and_then(|xml| parse_top_level_plist_values(&xml).ok())
        .is_some_and(|plist| {
            plist.strings.get("CFBundleIdentifier").map(String::as_str) == Some(bundle_id)
        })
}

/// The `(directory name, bundle ID)` pairs an app is approved under besides `primary_app_name`.
fn retired_apps<'a>(
    primary_app_name: &str,
    approved: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String)> {
    approved
        .filter(|(name, _)| *name != primary_app_name)
        .map(|(name, bundle_id)| (name.to_owned(), bundle_id.to_owned()))
        .collect()
}

/// Rename: returns the bundle beside the primary destination that this install replaces, when it
/// is a real directory this Technician installed (its install record names that exact path) and it
/// still verifies as the identity approved for that name, which may carry another bundle ID than
/// the order (`Commander.app` is `com.nckrtl.conn`, `Conn.app` is `dev.hardimpact.conn`). Such a
/// bundle is retired atomically by [`swap_with_rollback`]. Returns its path and bundle ID.
///
/// Anything else at such a path (symlink, unmanaged copy, or a foreign app) is left untouched.
fn managed_retired_app_path(
    env: &InstallEnv,
    dest_dir: &Path,
    order: &AppInstallOrder,
    spec: &ResolvedInstallSpec,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Option<(PathBuf, String)> {
    if spec.retired_apps.is_empty() {
        return None;
    }
    let record = read_installed_record(&env.receipt_path(order.app.clone()))?;
    if record.app != order.app || record.install_scope != order.install_scope {
        return None;
    }
    spec.retired_apps.iter().find_map(|(name, bundle_id)| {
        let path = dest_dir.join(name);
        (path.to_str() == Some(record.install_path.as_str())
            && is_real_directory(&path)
            && is_verified_app_identity(
                &path,
                bundle_id,
                &order.expected_team_id,
                verifier,
                controls,
            ))
        .then(|| (path, bundle_id.clone()))
    })
}

/// Refuses to put `Commander.app` where it is not the installed app while Conn runs.
///
/// Both keep drafts and session in the same files and save them whole, so one of them must be gone
/// before the other starts. Conn sees to that itself when it is opened; a Commander released before
/// the rename knows nothing of Conn. The rollback therefore waits, and a later attempt installs it.
fn refuse_rollback_while_conn_runs(
    env: &InstallEnv,
    order: &AppInstallOrder,
    live_app_path: &Path,
    verifier: &dyn BundleVerifier,
) -> Result<(), ActionError> {
    if order.expected_bundle_id != app_forwarder::COMMANDER_BUNDLE_ID {
        return Ok(());
    }
    let commander_installed = is_real_directory(live_app_path)
        && !app_forwarder::is_forwarder(live_app_path)
        && read_installed_record(&env.receipt_path(order.app.clone()))
            .is_some_and(|record| Path::new(&record.install_path) == live_app_path);
    if commander_installed || !verifier.is_app_running(&[CONN_EXECUTABLE.to_owned()]) {
        return Ok(());
    }
    Err(ActionError::coded(
        error_code::APP_RUNNING,
        "Conn is running; quit it so Commander.app can take its place",
    ))
}

/// Removes the forwarders earlier installs left ([`app_forwarder`]) once Commander no longer runs,
/// and the one at `live_app_path` always: this install puts the app itself there.
fn remove_spent_forwarders(
    dest_dir: &Path,
    live_app_path: &Path,
    spec: &ResolvedInstallSpec,
    verifier: &dyn BundleVerifier,
) {
    let forwarders: Vec<PathBuf> = spec
        .retired_apps
        .iter()
        .map(|(name, _)| dest_dir.join(name))
        .chain([live_app_path.to_path_buf()])
        .filter(|path| app_forwarder::is_forwarder(path))
        .collect();
    if forwarders.is_empty() {
        return;
    }
    let running = verifier.is_app_running(&[app_forwarder::COMMANDER_EXECUTABLE.to_owned()]);
    for path in forwarders {
        if path == live_app_path || !running {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Verifies a staged or live `.app` bundle against every policy requirement in `order` and `spec`:
/// 1. Deep `codesign --verify --deep --strict --verbose=2`
/// 2. `codesign -dvv` (exact `Identifier`, trusted `expected_team_id`, Developer ID Application
///    chain, hardened runtime, secure timestamp)
/// 3. `Contents/Info.plist` (`CFBundleIdentifier`, `CFBundleExecutable`,
///    `CFBundleShortVersionString`, configured commit key, icon, and `expected_cef_runtime`)
/// 4. Every bundled helper executable exists as a regular executable file and passes
///    `codesign --verify --strict --verbose=2` + `codesign -dvv` with exact helper identifier.
fn verify_bundle_against_order(
    app_path: &Path,
    order: &AppInstallOrder,
    spec: &ResolvedInstallSpec,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<String, ActionError> {
    check_not_fenced(controls)?;

    // 1. Deep bundle signature verification.
    verifier.codesign_verify(app_path, true, controls)?;

    // 2. Outer bundle codesign details verification.
    let details = verifier.codesign_details(app_path, controls)?;
    verify_signature_details(&details, &order.expected_bundle_id, &order.expected_team_id)
        .map_err(remap_verify_error)?;

    // 3. Info.plist metadata & optional CEF runtime binding verification.
    let plist_xml = verifier.read_info_plist_xml(app_path, controls)?;
    let plist = parse_top_level_plist_values(&plist_xml).map_err(remap_verify_error)?;
    let expect_str = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(_) => Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Info.plist {key} does not match expected order value"),
            )),
            None => Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Info.plist is missing required string key {key}"),
            )),
        }
    };
    expect_str("CFBundleIdentifier", &order.expected_bundle_id)?;
    expect_str("CFBundleShortVersionString", &order.release_version)?;

    if spec.team_anchor_mode {
        let executable = plist
            .strings
            .get("CFBundleExecutable")
            .map(String::as_str)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "Info.plist is missing required string key CFBundleExecutable",
                )
            })?;
        if !is_valid_bundle_executable_name(executable) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "Info.plist CFBundleExecutable is not a safe single filename",
            ));
        }
        let main_exec = app_path.join("Contents").join("MacOS").join(executable);
        verify_regular_executable(&main_exec, "main bundle executable")?;
        verify_team_anchor_bundle_tree(app_path, &order.expected_team_id, verifier, controls)?;
        return Ok(executable.to_owned());
    }

    let (resolved_executable, main_exec_rel, helpers) = if let Some(builtin) = spec.legacy_builtin {
        let roles =
            builtin.select_helper_layout(|rel| fs::symlink_metadata(app_path.join(rel)).is_ok());
        let name = app_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let executable = plist
            .strings
            .get("CFBundleExecutable")
            .map(String::as_str)
            .unwrap_or_default();
        let (identity, helpers) = builtin
            .installed_identity(name, &order.expected_bundle_id, executable, roles)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "bundle name, CFBundleExecutable or helper layout does not match the ordered identity",
                )
            })?;
        let resolved_helpers = helpers
            .into_iter()
            .map(|h| ResolvedInstallHelper {
                relative_path: h.relative_path.to_owned(),
                identifier: h.identifier.to_owned(),
                nested_bundle_path: h.nested_bundle_path.map(str::to_owned),
                containing_bundle_path: h.containing_bundle_path.map(str::to_owned),
                allow_relative_resource_symlinks: false,
            })
            .collect();
        (
            identity.executable_name().to_owned(),
            identity.main_executable_path().to_owned(),
            resolved_helpers,
        )
    } else {
        expect_str("CFBundleExecutable", &spec.executable_name)?;
        (
            spec.executable_name.clone(),
            spec.main_executable_path(),
            spec.select_helper_layout(app_path),
        )
    };
    // As at signing, the headless service ships LaunchAgent templates instead of a dock icon.
    // The verified archive digest binds its commit even when Info.plist omits OrbitSourceCommit.
    let remote_control = spec.legacy_builtin == Some(ApprovedMacApp::RemoteControl);
    if let Some(commit_key) = &spec.commit_plist_key
        && (!remote_control || plist.all_keys.contains(commit_key))
    {
        expect_str(commit_key, &order.source_commit)?;
    }
    if remote_control {
        use orbit_proto::macos_signing::RemoteControlLaunchAgent;
        for (role, path) in [
            (
                RemoteControlLaunchAgent::Service,
                "Contents/Resources/dev.hardimpact.orbit.remote-control.plist",
            ),
            (
                RemoteControlLaunchAgent::Helper,
                "Contents/Helpers/Orbit Remote Control Helper.app/Contents/Resources/dev.hardimpact.orbit.remote-control.helper.plist",
            ),
        ] {
            let resource = app_path.join(path);
            verify_regular_nonempty_file(&resource, path)?;
            if !fs::metadata(&resource)
                .is_ok_and(|m| m.len() <= RemoteControlLaunchAgent::MAX_BYTES)
                || !fs::read(&resource).is_ok_and(|bytes| role.accepts(&bytes))
            {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "Invalid Remote Control LaunchAgent template",
                ));
            }
        }
    }
    if spec.icon_name.is_some() {
        match plist.strings.get("CFBundleIconFile").map(String::as_str) {
            Some(actual) if spec.matches_icon_plist_value(actual) => {}
            Some(_) => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "Info.plist CFBundleIconFile does not match expected order value",
                ));
            }
            None => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "Info.plist is missing required string key CFBundleIconFile",
                ));
            }
        }
    }

    if let Some(expected_cef) = &order.expected_cef_runtime {
        if !spec.requires_cef_runtime {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "expected_cef_runtime is not permitted for this app",
            ));
        }
        verify_cef_plist_binding(&plist, COMMANDER_CEF_PLIST_KEYS, expected_cef)?;
    }

    // Main executable and optional app icon must exist as real regular files.
    let main_exec = app_path.join(&main_exec_rel);
    verify_regular_executable(&main_exec, "main bundle executable")?;
    if let Some(icon_rel) = spec.icon_relative_path() {
        let icon_path = app_path.join(&icon_rel);
        verify_regular_nonempty_file(&icon_path, &icon_rel)?;
    }

    // 4. Verify `Contents/MacOS`, `Contents/Helpers`, and nested bundle executables match the
    // resolved layout strictly.
    verify_macos_dir_entries(app_path, &resolved_executable, &helpers)?;

    // 5. Bundled helper signature verification.
    for helper in &helpers {
        check_not_fenced(controls)?;
        if let Some(nested_rel) = helper.nested_bundle_path.as_deref() {
            let nested_dir = app_path.join(nested_rel);
            match fs::symlink_metadata(&nested_dir) {
                Err(_) => {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        format!("failed to inspect nested helper bundle {nested_rel}"),
                    ));
                }
                Ok(meta) if !meta.file_type().is_dir() => {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!("nested helper bundle {nested_rel} must be a real directory"),
                    ));
                }
                Ok(_) => {}
            }
        }
        let helper_exec = app_path.join(&helper.relative_path);
        if helper
            .relative_path
            .to_ascii_lowercase()
            .ends_with(".dylib")
        {
            verify_regular_nonempty_file(&helper_exec, &helper.relative_path)?;
        } else {
            verify_regular_executable(&helper_exec, &helper.relative_path)?;
        }
        let sign_target = app_path.join(
            helper
                .nested_bundle_path
                .as_deref()
                .unwrap_or(helper.relative_path.as_str()),
        );
        verifier.codesign_verify(&sign_target, helper.nested_bundle_path.is_some(), controls)?;
        let helper_details = verifier.codesign_details(&sign_target, controls)?;
        verify_signature_details(&helper_details, &helper.identifier, &order.expected_team_id)
            .map_err(remap_verify_error)?;
    }

    Ok(resolved_executable)
}

/// Validates a `CFBundleExecutable` name discovered from `Contents/Info.plist` in Team-ID
/// trust-anchor mode: single safe path component, no `/`, `\`, `..`, dotfiles, or control chars.
fn is_valid_bundle_executable_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.trim() == name
        && !name.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

/// Returns whether a directory name represents a nested macOS bundle that must pass
/// `codesign --verify --deep --strict` and Team-ID authority verification.
fn is_nested_bundle_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.ends_with(".app") && name.len() > 4)
        || (lower.ends_with(".appex") && name.len() > 6)
        || (lower.ends_with(".xpc") && name.len() > 4)
        || (lower.ends_with(".framework") && name.len() > 10)
}

fn is_forbidden_bundle_contents_subdir(seg: &str) -> bool {
    seg.eq_ignore_ascii_case("MacOS")
        || seg.eq_ignore_ascii_case("Helpers")
        || seg.eq_ignore_ascii_case("PlugIns")
        || seg.eq_ignore_ascii_case("XPCServices")
}

fn is_nested_bundle_container_dir(seg: &str) -> bool {
    seg.eq_ignore_ascii_case("Helpers")
        || seg.eq_ignore_ascii_case("PlugIns")
        || seg.eq_ignore_ascii_case("XPCServices")
}

/// Returns the prefix length of the innermost containing bundle's `Contents/Resources` root
/// (`rel_segments[..root_len]` ending with `["Contents", "Resources"]`, matched ASCII
/// case-insensitively for APFS) when `rel_segments` sits strictly beneath a valid bundle's
/// `Contents/Resources/` directory and does not reside inside `Contents/MacOS` or a non-bundle
/// path under `Contents/{Helpers,PlugIns,XPCServices}`.
fn bundle_resources_root_len(rel_segments: &[String]) -> Option<usize> {
    let mut resources_root: Option<usize> = None;
    for (i, seg) in rel_segments.iter().enumerate() {
        if i + 1 < rel_segments.len() && is_nested_bundle_dir_name(seg) {
            // Entering a nested bundle leaves any enclosing bundle's `Contents/Resources/` scope.
            resources_root = None;
            continue;
        }
        if !seg.eq_ignore_ascii_case("Contents") {
            continue;
        }
        let is_bundle_contents = i == 0 || is_nested_bundle_dir_name(&rel_segments[i - 1]);
        // Symlink replaces a `Contents` directory itself when no child segment follows.
        let sub = rel_segments.get(i + 1)?;
        if sub.eq_ignore_ascii_case("MacOS") {
            // Never permit symlinks anywhere beneath `Contents/MacOS`.
            return None;
        }
        if is_nested_bundle_container_dir(sub) {
            // Under `Contents/{Helpers,PlugIns,XPCServices}`, symlinks are forbidden unless
            // descending directly into a nested bundle whose own `Contents/Resources/` is entered
            // later in the path.
            let next = rel_segments.get(i + 2)?;
            if !is_nested_bundle_dir_name(next) || rel_segments.len() <= i + 3 {
                return None;
            }
            resources_root = None;
            continue;
        }
        if sub.eq_ignore_ascii_case("Resources") {
            if is_bundle_contents {
                if i + 2 >= rel_segments.len() {
                    // Symlink replaces `Contents/Resources` itself.
                    return None;
                }
                resources_root = Some(i + 2);
            }
            continue;
        }
        if is_bundle_contents {
            // Entering another top-level bundle directory (e.g., Frameworks, Library,
            // _CodeSignature, Info.plist) leaves any enclosing `Contents/Resources/` scope.
            resources_root = None;
        }
    }
    resources_root
}

/// Returns whether a symlink at `rel_segments` sits in a forbidden location for Team-ID
/// trust-anchor mode: replacing `Contents` or `Contents/Resources`, or sitting inside (or
/// replacing) `Contents/MacOS`, `Contents/Helpers`, `Contents/PlugIns`, or `Contents/XPCServices`
/// of the outer app or any nested bundle (compared ASCII case-insensitively for APFS), except
/// strictly beneath a valid bundle's `Contents/Resources/` directory.
fn is_forbidden_team_anchor_symlink_location(rel_segments: &[String]) -> bool {
    if bundle_resources_root_len(rel_segments).is_some() {
        return false;
    }
    if rel_segments
        .last()
        .is_some_and(|seg| seg.eq_ignore_ascii_case("Contents"))
        && (rel_segments.len() == 1
            || is_nested_bundle_dir_name(&rel_segments[rel_segments.len() - 2]))
    {
        return true;
    }
    if rel_segments.len() >= 2
        && rel_segments[rel_segments.len() - 2].eq_ignore_ascii_case("Contents")
        && rel_segments[rel_segments.len() - 1].eq_ignore_ascii_case("Resources")
        && (rel_segments.len() == 2
            || is_nested_bundle_dir_name(&rel_segments[rel_segments.len() - 3]))
    {
        return true;
    }
    rel_segments.windows(2).any(|pair| {
        pair[0].eq_ignore_ascii_case("Contents") && is_forbidden_bundle_contents_subdir(&pair[1])
    })
}

/// Returns whether `name` is a safe direct leaf filename for a bounded
/// `<bundle>/Contents/MacOS/<leaf> -> ../Resources/<rel>` data symlink.
///
/// Rejects dotfiles, `..`, nested bundle extensions (`.app`/`.appex`/`.xpc`/`.framework`),
/// and reserved macOS bundle metadata/directory names (ASCII case-insensitively for APFS).
fn is_safe_bounded_macos_resource_symlink_leaf(name: &str) -> bool {
    if !is_safe_symlink_leaf_name(name)
        || name.len() > 255
        || name.starts_with('.')
        || name.contains("..")
        || is_nested_bundle_dir_name(name)
    {
        return false;
    }
    !(name.eq_ignore_ascii_case("Contents")
        || name.eq_ignore_ascii_case("MacOS")
        || name.eq_ignore_ascii_case("Resources")
        || name.eq_ignore_ascii_case("Frameworks")
        || name.eq_ignore_ascii_case("Helpers")
        || name.eq_ignore_ascii_case("PlugIns")
        || name.eq_ignore_ascii_case("XPCServices")
        || name.eq_ignore_ascii_case("Info.plist")
        || name.eq_ignore_ascii_case("PkgInfo")
        || name.eq_ignore_ascii_case("_CodeSignature")
        || name.eq_ignore_ascii_case("CodeResources"))
}

/// Returns the containing bundle path prefix (`&[]` for the outer `.app`, or
/// `&rel_segments[..bundle_len]` ending in a valid nested bundle `.app`/`.appex`/`.xpc`/`.framework`)
/// when `rel_segments` is a direct leaf `<bundle>/Contents/MacOS/<leaf>` with canonical casing
/// and safe ancestor segments (preventing APFS case-folding bypasses on `Contents`/`MacOS`/
/// `Resources`/`_CodeSignature`/`Info.plist` and disallowing fake bundles inside `Contents/MacOS`
/// or non-bundle subdirectories of `Contents/{Helpers,PlugIns,XPCServices}`).
fn bounded_macos_resource_symlink_bundle_prefix(rel_segments: &[String]) -> Option<&[String]> {
    if rel_segments.len() < 3 {
        return None;
    }
    let bundle_len = rel_segments.len() - 3;
    // Require exact canonical `Contents/MacOS/<leaf>` so APFS mixed-case paths like
    // `Contents/macos/<leaf>` or `contents/MacOS/<leaf>` are never accepted.
    if rel_segments[bundle_len] != "Contents" || rel_segments[bundle_len + 1] != "MacOS" {
        return None;
    }
    let bundle_prefix = &rel_segments[..bundle_len];
    if bundle_prefix.is_empty() {
        return Some(bundle_prefix);
    }
    // Nested bundle must live beneath the outer bundle's canonical `Contents/` and end in a valid
    // nested bundle directory (`.app`, `.appex`, `.xpc`, `.framework`).
    if bundle_prefix[0] != "Contents" || !is_nested_bundle_dir_name(&bundle_prefix[bundle_len - 1])
    {
        return None;
    }
    for (i, seg) in bundle_prefix.iter().enumerate() {
        if seg.eq_ignore_ascii_case("MacOS")
            || seg.eq_ignore_ascii_case("_CodeSignature")
            || seg.eq_ignore_ascii_case("Info.plist")
        {
            return None;
        }
        if seg.eq_ignore_ascii_case("Contents") {
            let is_bundle_contents = i == 0 || is_nested_bundle_dir_name(&bundle_prefix[i - 1]);
            if !is_bundle_contents || seg != "Contents" {
                return None;
            }
            let sub = bundle_prefix.get(i + 1)?;
            if sub.eq_ignore_ascii_case("MacOS")
                || sub.eq_ignore_ascii_case("_CodeSignature")
                || sub.eq_ignore_ascii_case("Info.plist")
            {
                return None;
            }
            if is_nested_bundle_container_dir(sub) {
                if !matches!(sub.as_str(), "Helpers" | "PlugIns" | "XPCServices") {
                    return None;
                }
                let next = bundle_prefix.get(i + 2)?;
                if !is_nested_bundle_dir_name(next) {
                    return None;
                }
            } else if (sub.eq_ignore_ascii_case("Resources") && sub != "Resources")
                || (sub.eq_ignore_ascii_case("Frameworks") && sub != "Frameworks")
                || (sub.eq_ignore_ascii_case("Library") && sub != "Library")
            {
                return None;
            }
        }
    }
    Some(bundle_prefix)
}

/// Recursively walks an extracted or live `.app` bundle without following symlinks in Team-ID
/// trust-anchor mode, rejecting disallowed or escaping symlinks and verifying every nested bundle
/// directory (`.app`, `.appex`, `.xpc`, `.framework`) and every regular Mach-O binary against
/// `expected_team_id` + Developer ID Application + hardened runtime + secure timestamp.
fn verify_team_anchor_bundle_tree(
    app_root: &Path,
    expected_team_id: &str,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<(), ActionError> {
    let mut rel_segments = Vec::new();
    let mut visited_entries: usize = 0;
    let mut bundle_exec_cache: BTreeMap<Vec<String>, String> = BTreeMap::new();
    walk_team_anchor_dir(
        app_root,
        app_root,
        &mut rel_segments,
        0,
        &mut visited_entries,
        &mut bundle_exec_cache,
        expected_team_id,
        verifier,
        controls,
    )
}

fn verify_team_anchor_bounded_macos_resource_symlink(
    app_root: &Path,
    entry_path: &Path,
    rel_segments: &[String],
    bundle_prefix: &[String],
    bundle_exec_cache: &mut BTreeMap<Vec<String>, String>,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<(), ActionError> {
    let Some(leaf) = rel_segments.last() else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "bounded resource symlink path is empty",
        ));
    };
    if !is_safe_bounded_macos_resource_symlink_leaf(leaf) {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "bounded resource symlink filename in Contents/MacOS is not permitted",
        ));
    }

    // Ensure the symlink cannot masquerade as the containing bundle's CFBundleExecutable
    // (including under APFS case-folding) and that the bundle has a real regular Info.plist
    // declaring a valid regular CFBundleExecutable.
    let bundle_key = bundle_prefix.to_vec();
    let cf_bundle_exec = if let Some(cached) = bundle_exec_cache.get(&bundle_key) {
        cached.clone()
    } else {
        let mut bundle_dir = app_root.to_path_buf();
        for seg in bundle_prefix {
            bundle_dir.push(seg);
        }
        let info_plist = bundle_dir.join("Contents").join("Info.plist");
        if !fs::symlink_metadata(&info_plist).is_ok_and(|m| m.file_type().is_file()) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "bundle containing Contents/MacOS resource symlink is missing regular Contents/Info.plist",
            ));
        }
        let xml = verifier.read_info_plist_xml(&bundle_dir, controls)?;
        let plist = parse_top_level_plist_values(&xml).map_err(remap_verify_error)?;
        let exec_name = plist
            .strings
            .get("CFBundleExecutable")
            .filter(|s| !s.is_empty())
            .cloned()
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "bundle containing Contents/MacOS resource symlink is missing CFBundleExecutable in Contents/Info.plist",
                )
            })?;
        if !is_valid_bundle_executable_name(&exec_name) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "containing bundle Info.plist CFBundleExecutable is not a safe single filename",
            ));
        }
        verify_regular_executable(
            &bundle_dir.join("Contents").join("MacOS").join(&exec_name),
            "containing bundle executable",
        )?;
        bundle_exec_cache.insert(bundle_key, exec_name.clone());
        exec_name
    };
    if leaf.eq_ignore_ascii_case(&cf_bundle_exec) {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "bounded resource symlink in Contents/MacOS must not replace CFBundleExecutable",
        ));
    }

    let target_path = fs::read_link(entry_path).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "failed to read Contents/MacOS symlink target",
        )
    })?;
    let target_str = target_path.to_str().ok_or_else(|| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/MacOS symlink target is not valid UTF-8",
        )
    })?;
    let Some(rel_resource) = parse_bounded_resource_symlink_target(target_str) else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/MacOS symlink target must stay strictly inside ../Resources/ (<= 256 bytes)",
        ));
    };
    verify_symlink_chain_contained(app_root, rel_segments).map_err(remap_verify_error)?;
    verify_bounded_resource_target(
        app_root,
        bundle_prefix,
        rel_resource,
        true,
        error_code::VERIFY_FAILED,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_team_anchor_dir(
    app_root: &Path,
    current_dir: &Path,
    rel_segments: &mut Vec<String>,
    depth: usize,
    visited_entries: &mut usize,
    bundle_exec_cache: &mut BTreeMap<Vec<String>, String>,
    expected_team_id: &str,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<(), ActionError> {
    if depth > MAX_TEAM_ANCHOR_WALK_DEPTH {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "bundle directory nesting exceeds maximum verification depth",
        ));
    }
    let mut entries = Vec::new();
    for item in fs::read_dir(current_dir).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "failed to inspect bundle directory during verification",
        )
    })? {
        let entry = item.map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "failed to read bundle directory entry during verification",
            )
        })?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        check_not_fenced(controls)?;
        *visited_entries = visited_entries.saturating_add(1);
        if *visited_entries > MAX_TEAM_ANCHOR_WALK_ENTRIES {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "bundle entry count exceeds maximum verification limit",
            ));
        }

        let name = entry.file_name().into_string().map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "bundle contains non-UTF-8 entry name",
            )
        })?;
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path).map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "failed to inspect bundle entry metadata",
            )
        })?;
        let ft = meta.file_type();
        rel_segments.push(name.clone());

        if ft.is_symlink() {
            if let Some(bundle_prefix) = bounded_macos_resource_symlink_bundle_prefix(rel_segments)
            {
                verify_team_anchor_bounded_macos_resource_symlink(
                    app_root,
                    &entry_path,
                    rel_segments,
                    bundle_prefix,
                    bundle_exec_cache,
                    verifier,
                    controls,
                )?;
            } else if is_forbidden_team_anchor_symlink_location(rel_segments) {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "symlink is not permitted under Contents/{MacOS,Helpers,PlugIns,XPCServices}",
                ));
            } else if let Some(resources_root_len) = bundle_resources_root_len(rel_segments) {
                verify_symlink_chain_contained_under(app_root, rel_segments, resources_root_len)
                    .map_err(remap_verify_error)?;
            } else {
                verify_symlink_chain_contained(app_root, rel_segments)
                    .map_err(remap_verify_error)?;
            }
        } else if ft.is_dir() {
            if is_nested_bundle_dir_name(&name) {
                if name.to_ascii_lowercase().ends_with(".framework") {
                    let versions_current = entry_path.join("Versions").join("Current");
                    if let Ok(curr_meta) = fs::symlink_metadata(&versions_current)
                        && curr_meta.file_type().is_symlink()
                    {
                        rel_segments.push("Versions".to_owned());
                        rel_segments.push("Current".to_owned());
                        let containment = verify_symlink_chain_contained(app_root, rel_segments)
                            .map_err(remap_verify_error);
                        rel_segments.pop();
                        rel_segments.pop();
                        containment?;
                    }
                }
                verifier.codesign_verify(&entry_path, true, controls)?;
                let details = verifier.codesign_details(&entry_path, controls)?;
                verify_team_signature_details(&details, expected_team_id)
                    .map_err(remap_verify_error)?;
            }
            walk_team_anchor_dir(
                app_root,
                &entry_path,
                rel_segments,
                depth + 1,
                visited_entries,
                bundle_exec_cache,
                expected_team_id,
                verifier,
                controls,
            )?;
        } else if ft.is_file() {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&entry_path)
                .map_err(|_| {
                    ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "failed to open bundle file for Mach-O inspection",
                    )
                })?;
            let mut head = [0u8; 8];
            let n = file.read(&mut head).map_err(|_| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "failed to read bundle file header for Mach-O inspection",
                )
            })?;
            if app_sign::is_macho_header(&head[..n]) {
                verifier.codesign_verify(&entry_path, false, controls)?;
                let details = verifier.codesign_details(&entry_path, controls)?;
                verify_team_signature_details(&details, expected_team_id)
                    .map_err(remap_verify_error)?;
            }
        } else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "bundle contains unsupported special file",
            ));
        }

        rel_segments.pop();
    }
    Ok(())
}

fn verify_macos_dir_entries(
    app_path: &Path,
    executable_name: &str,
    helpers: &[ResolvedInstallHelper],
) -> Result<(), ActionError> {
    fn exec_name(helper: &ResolvedInstallHelper) -> &str {
        helper.relative_path.rsplit('/').next().unwrap_or_default()
    }
    let mut expected: BTreeSet<&str> = BTreeSet::new();
    let mut expected_helpers_entries: BTreeSet<&str> = BTreeSet::new();
    expected.insert(executable_name);
    for helper in helpers {
        if helper.nested_bundle_path.is_some() || helper.containing_bundle_path.is_some() {
            continue;
        }
        if let Some(name) = helper.relative_path.strip_prefix("Contents/MacOS/") {
            if name.is_empty() || name.contains('/') {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "approved helper path is nested inside Contents/MacOS",
                ));
            }
            expected.insert(name);
            continue;
        }
        if let Some(name) = helper.relative_path.strip_prefix("Contents/Helpers/") {
            if !policy_config::is_valid_flat_helpers_leaf(name) {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "approved flat helper path under Contents/Helpers must be a single non-bundle filename",
                ));
            }
            expected_helpers_entries.insert(name);
            continue;
        }
        if helper
            .relative_path
            .strip_prefix("Contents/Resources/")
            .is_some_and(|rest| !rest.is_empty())
            || helper
                .relative_path
                .strip_prefix("Contents/Frameworks/")
                .is_some_and(|rest| !rest.is_empty())
        {
            // Declared flat helpers under `Contents/Resources/` or `Contents/Frameworks/`
            // (both Mach-O executables and `.dylib`s) are verified individually by path,
            // permissions, and `codesign`.
            continue;
        }
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "approved helper path is outside Contents/MacOS, Contents/Helpers, Contents/Resources, or Contents/Frameworks",
        ));
    }
    verify_exact_dir_entries(
        &app_path.join("Contents").join("MacOS"),
        &expected,
        "Contents/MacOS",
    )?;

    // A second host or undeclared binary must not ride alongside this layout.
    // A helper-free bundle may omit `Contents/Helpers` altogether.
    for helper in helpers {
        if let Some(nested) = helper.nested_bundle_path.as_deref()
            && let Some(name) = nested.strip_prefix("Contents/Helpers/")
        {
            expected_helpers_entries.insert(name);
        }
    }
    let helpers_dir = app_path.join("Contents/Helpers");
    match fs::symlink_metadata(&helpers_dir) {
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && expected_helpers_entries.is_empty() => {}
        Ok(meta) if meta.is_dir() => {
            verify_exact_dir_entries(&helpers_dir, &expected_helpers_entries, "Contents/Helpers")?;
        }
        _ => {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "invalid Contents/Helpers directory",
            ));
        }
    }

    // A nested helper bundle must contain exactly its main executable plus any hosted
    // `Contents/MacOS/` helpers, and (only when `allow_relative_resource_symlinks == true`)
    // bounded relative symlinks into `<nested>/Contents/Resources/`.
    for bundle_helper in helpers {
        let Some(nested) = bundle_helper.nested_bundle_path.as_deref() else {
            continue;
        };
        let hosted: Vec<&ResolvedInstallHelper> = helpers
            .iter()
            .filter(|helper| helper.containing_bundle_path.as_deref() == Some(nested))
            .collect();
        let mut nested_expected: BTreeSet<&str> = BTreeSet::new();
        nested_expected.insert(exec_name(bundle_helper));
        let macos_prefix = format!("{nested}/Contents/MacOS/");
        let resources_prefix = format!("{nested}/Contents/Resources/");
        let frameworks_prefix = format!("{nested}/Contents/Frameworks/");
        for helper in hosted {
            if let Some(name) = helper.relative_path.strip_prefix(&macos_prefix) {
                if name.is_empty() || name.contains('/') {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "approved contained helper path is nested inside Contents/MacOS",
                    ));
                }
                nested_expected.insert(name);
            } else if helper
                .relative_path
                .strip_prefix(&resources_prefix)
                .is_some_and(|rest| !rest.is_empty())
                || helper
                    .relative_path
                    .strip_prefix(&frameworks_prefix)
                    .is_some_and(|rest| !rest.is_empty())
            {
                continue;
            } else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "approved contained helper path is outside Contents/MacOS, Contents/Resources, or Contents/Frameworks",
                ));
            }
        }
        verify_nested_macos_dir_entries(
            app_path,
            nested,
            &nested_expected,
            bundle_helper.allow_relative_resource_symlinks,
        )?;
    }
    Ok(())
}

fn verify_nested_macos_dir_entries(
    app_path: &Path,
    nested_bundle_path: &str,
    expected: &BTreeSet<&str>,
    allow_relative_resource_symlinks: bool,
) -> Result<(), ActionError> {
    let label = format!("{nested_bundle_path}/Contents/MacOS");
    let dir = app_path.join(&label);
    let mut actual_expected: BTreeSet<String> = BTreeSet::new();
    for entry in fs::read_dir(&dir).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("failed to inspect {label} directory"),
        )
    })? {
        let entry = entry.map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("failed to read {label} entry"),
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{label} contains non-UTF-8 entry"),
            )
        })?;
        if expected.contains(name.as_str()) {
            actual_expected.insert(name);
            continue;
        }
        if !allow_relative_resource_symlinks {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "{label} contains unexpected entry {}",
                    bounded_label(&name, 64)
                ),
            ));
        }
        if !is_safe_symlink_leaf_name(&name) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "{label} contains disallowed symlink name {}",
                    bounded_label(&name, 64)
                ),
            ));
        }
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path).map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("failed to inspect {label} entry"),
            )
        })?;
        if !meta.file_type().is_symlink() {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "{label} contains unexpected non-symlink entry {}",
                    bounded_label(&name, 64)
                ),
            ));
        }
        let target_path = fs::read_link(&entry_path).map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("failed to read symlink target in {label}"),
            )
        })?;
        let target_str = target_path.to_str().ok_or_else(|| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("{label} contains non-UTF-8 symlink target"),
            )
        })?;
        let Some(rel_resource) = parse_bounded_resource_symlink_target(target_str) else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "{label} symlink {} target is outside ../Resources/",
                    bounded_label(&name, 64)
                ),
            ));
        };
        let bundle_prefix: Vec<String> = nested_bundle_path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        verify_bounded_resource_target(
            app_path,
            &bundle_prefix,
            rel_resource,
            false,
            error_code::POLICY_VIOLATION,
        )?;
    }
    if actual_expected.len() != expected.len() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("{label} is missing one or more required bundle executables"),
        ));
    }
    Ok(())
}

fn verify_exact_dir_entries(
    dir: &Path,
    expected: &BTreeSet<&str>,
    label: &str,
) -> Result<(), ActionError> {
    let mut actual: BTreeSet<String> = BTreeSet::new();
    for entry in fs::read_dir(dir).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("failed to inspect {label} directory"),
        )
    })? {
        let entry = entry.map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("failed to read {label} entry"),
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{label} contains non-UTF-8 entry"),
            )
        })?;
        if !expected.contains(name.as_str()) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "{label} contains unexpected entry {}",
                    bounded_label(&name, 64)
                ),
            ));
        }
        actual.insert(name);
    }
    if actual.len() != expected.len() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("{label} is missing one or more required bundle executables"),
        ));
    }
    Ok(())
}

fn verify_cef_plist_binding(
    plist: &app_sign::TopLevelPlistValues,
    keys: CefDistributionPlistKeys,
    expected: &SignedCefRuntimeBinding,
) -> Result<(), ActionError> {
    match plist.strings.get(keys.version).map(String::as_str) {
        Some(v) if v == expected.cef_version => {}
        _ => {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "Info.plist {} does not match expected_cef_runtime",
                    keys.version
                ),
            ));
        }
    }
    match plist.strings.get(keys.archive_sha256).map(String::as_str) {
        Some(s) if s == expected.archive_sha256.as_str() => {}
        _ => {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "Info.plist {} does not match expected_cef_runtime",
                    keys.archive_sha256
                ),
            ));
        }
    }
    let want_bytes = i64::try_from(expected.archive_bytes).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "expected_cef_runtime.archive_bytes exceeds plist integer range",
        )
    })?;
    match plist.integers.get(keys.archive_bytes).copied() {
        Some(actual) if actual == want_bytes => Ok(()),
        _ => Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "Info.plist {} does not match expected_cef_runtime",
                keys.archive_bytes
            ),
        )),
    }
}

fn verify_regular_executable(path: &Path, label: &str) -> Result<(), ActionError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} is missing"),
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} is not a regular file"),
        ));
    }
    if meta.permissions().mode() & 0o100 == 0 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} lacks executable permission"),
        ));
    }
    if meta.len() == 0 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} is empty"),
        ));
    }
    Ok(())
}

fn verify_regular_nonempty_file(path: &Path, label: &str) -> Result<(), ActionError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required bundle file {label} is missing"),
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required bundle file {label} is not a regular file"),
        ));
    }
    if meta.len() == 0 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required bundle file {label} is empty"),
        ));
    }
    Ok(())
}

/// Only aliases belonging to the ordered ID can be normalized to its primary name.
fn install_names(app: ApprovedMacApp, id: &str) -> Result<&'static [&'static str], ActionError> {
    app.bundle()
        .identities()
        .iter()
        .find(|identity| identity.bundle_id() == id)
        .map(|identity| identity.names())
        .ok_or_else(|| ActionError::coded(error_code::VALIDATION_FAILED, "unknown app identity"))
}

/// Returns the approved top-level directory the archive is rooted at: `primary_app_name`
/// or a `legacy_app_names` entry.
///
/// Only the first entry is peeked; [`validate_zip_entry_name`] then holds every entry to the
/// returned root. An unknown root falls back to the primary name so validation reports it.
fn resolve_payload_root<'a>(
    archive: &mut ZipArchive<File>,
    primary_app_name: &'a str,
    legacy_app_names: &[&'a str],
) -> &'a str {
    let first_name = archive
        .file_names()
        .next()
        .and_then(Result::ok)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_default();
    let first_root = first_name.split('/').next().unwrap_or_default();
    legacy_app_names
        .iter()
        .copied()
        .find(|legacy| *legacy == first_root)
        .unwrap_or(primary_app_name)
}

/// Hardened two-pass ZIP extractor for legacy [`ApprovedMacApp`] bundles.
#[cfg(test)]
pub(crate) fn extract_hardened_app_zip(
    archive_path: &Path,
    extract_root: &Path,
    app: impl Into<AppInstallTarget>,
    id: &str,
) -> Result<PathBuf, ActionError> {
    let target: AppInstallTarget = app.into();
    let builtin = target
        .as_builtin()
        .ok_or_else(|| ActionError::coded(error_code::VALIDATION_FAILED, "unknown app target"))?;
    let names = install_names(builtin, id)?;
    let exec_paths: Vec<String> = builtin
        .bundle()
        .identities()
        .iter()
        .filter(|identity| identity.bundle_id() == id)
        .map(|identity| identity.main_executable_path().to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let symlink_policy = InstallSymlinkPolicy {
        allowed_resource_symlink_bundles: BTreeSet::new(),
        allow_framework_bundle_symlinks: builtin.allows_cef_runtime(),
        allow_bundle_resources_symlinks: false,
        allow_team_anchor_macos_resource_symlinks: false,
    };
    extract_hardened_app_zip_spec(
        archive_path,
        extract_root,
        Some(names[0]),
        &names[1..],
        &exec_paths,
        (builtin != ApprovedMacApp::RemoteControl).then(|| builtin.icon_relative_path()),
        &symlink_policy,
    )
}

/// Discovers the single top-level `<Name>.app` directory inside an archive for Team-ID
/// trust-anchor mode. Pass 1 then validates that every entry sits strictly beneath this root.
fn discover_team_anchor_root(archive: &mut ZipArchive<File>) -> Result<String, ActionError> {
    let first_name = archive
        .file_names()
        .next()
        .ok_or_else(|| {
            ActionError::coded(error_code::ARCHIVE_INVALID, "archive contains no entries")
        })?
        .map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive entry name is not valid UTF-8",
            )
        })?
        .into_owned();
    if first_name.is_empty()
        || first_name.starts_with('/')
        || first_name.contains('\\')
        || first_name.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains illegal or absolute top-level entry path",
        ));
    }
    let root = first_name.split('/').next().unwrap_or_default();
    if !policy_config::is_valid_app_dir_name(root) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive top-level entry must be a single valid .app bundle directory",
        ));
    }
    Ok(root.to_owned())
}

enum DeferredSymlinkKind {
    Framework,
    BoundedResource {
        bundle_prefix: Vec<String>,
        rel_resource: String,
        allow_data_dir: bool,
    },
    BundleResource {
        root_len: usize,
    },
}

/// Hardened two-pass ZIP extractor for macOS `.app` bundles.
fn extract_hardened_app_zip_spec(
    archive_path: &Path,
    extract_root: &Path,
    expected_primary_app_name: Option<&str>,
    legacy_app_names: &[&str],
    allowed_main_executable_paths: &[String],
    icon_relative_path: Option<&str>,
    symlinks: &InstallSymlinkPolicy,
) -> Result<PathBuf, ActionError> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(extract_root)
        .map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to create staging extraction directory",
            )
        })?;

    let file = File::open(archive_path).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to open staged release archive",
        )
    })?;
    let mut archive = ZipArchive::with_config(
        ZipConfig {
            archive_offset: ArchiveOffset::Known(0),
        },
        file,
    )
    .map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "downloaded archive is not a valid plain ZIP file",
        )
    })?;

    let entry_count = archive.len();
    if entry_count == 0 || entry_count > MAX_APP_ARCHIVE_ENTRIES {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!(
                "archive entry count ({entry_count}) must be within 1..={MAX_APP_ARCHIVE_ENTRIES}"
            ),
        ));
    }

    let (primary_app_name, expected_root) = match expected_primary_app_name {
        Some(primary) => {
            let root = resolve_payload_root(&mut archive, primary, legacy_app_names).to_owned();
            (primary.to_owned(), root)
        }
        None => {
            let discovered = discover_team_anchor_root(&mut archive)?;
            (discovered.clone(), discovered)
        }
    };
    let app_root = extract_root.join(&primary_app_name);
    fs::DirBuilder::new()
        .mode(0o755)
        .create(&app_root)
        .map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to initialize extracted app root directory",
            )
        })?;
    // Explicitly apply 0755 so a restrictive root LaunchDaemon umask (e.g. 0o077) cannot produce
    // an unreadable 0700 root:wheel bundle directory.
    fs::set_permissions(&app_root, fs::Permissions::from_mode(0o755)).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to set extracted app root permissions",
        )
    })?;

    let mut seen_paths = BTreeSet::new();
    let mut seen_dirs_folded: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_non_dirs_folded = BTreeSet::new();
    let mut total_extracted_bytes: u64 = 0;
    let mut deferred_symlinks: Vec<(Vec<String>, String, DeferredSymlinkKind)> = Vec::new();

    // Pass 1: Validate every entry, extract directories & regular files, collect internal symlinks.
    for index in 0..entry_count {
        let mut entry = archive.by_index(index).map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to read ZIP archive entry",
            )
        })?;
        if entry.encrypted() {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "encrypted ZIP archive entries are refused",
            ));
        }

        let raw_name = entry
            .name()
            .map_err(|_| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive entry name is not valid UTF-8",
                )
            })?
            .into_owned();
        let (rel_segments, trailing_slash) = validate_zip_entry_name(&raw_name, &expected_root)?;
        let normalized_key = rel_segments.join("/");
        let folded_key = normalized_key.to_lowercase();
        if !seen_paths.insert(folded_key.clone()) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains duplicate or case-colliding entry path",
            ));
        }

        let unix_mode = entry.unix_mode().unwrap_or(0);
        let file_type = unix_mode & 0o170000;
        let is_dir_entry =
            file_type != 0o120000 && (file_type == 0o040000 || trailing_slash || entry.is_dir());

        // Reject case-insensitive ancestor directory collisions and file/directory collisions
        // (essential on case-insensitive APFS and consistent across Linux tests).
        let mut ancestor = String::new();
        for seg in &rel_segments[..rel_segments.len().saturating_sub(1)] {
            if !ancestor.is_empty() {
                ancestor.push('/');
            }
            ancestor.push_str(seg);
            let folded_ancestor = ancestor.to_lowercase();
            if seen_non_dirs_folded.contains(&folded_ancestor) {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive entry collides case-insensitively with an existing path",
                ));
            }
            match seen_dirs_folded.get(&folded_ancestor) {
                Some(existing) if existing == &ancestor => {}
                Some(_) => {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive entry collides case-insensitively with an existing directory",
                    ));
                }
                None => {
                    seen_dirs_folded.insert(folded_ancestor, ancestor.clone());
                }
            }
        }
        if !rel_segments.is_empty() {
            if is_dir_entry {
                if seen_non_dirs_folded.contains(&folded_key) {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive directory collides case-insensitively with an existing file",
                    ));
                }
                match seen_dirs_folded.get(&folded_key) {
                    Some(existing) if existing == &normalized_key => {}
                    Some(_) => {
                        return Err(ActionError::coded(
                            error_code::ARCHIVE_INVALID,
                            "archive directory collides case-insensitively with an existing directory",
                        ));
                    }
                    None => {
                        seen_dirs_folded.insert(folded_key, normalized_key);
                    }
                }
            } else {
                if seen_dirs_folded.contains_key(&folded_key) {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive file collides case-insensitively with an existing directory",
                    ));
                }
                seen_non_dirs_folded.insert(folded_key);
            }
        }

        if file_type == 0o120000 {
            // Symlink entry: never allowed as the top-level .app root itself.
            if rel_segments.is_empty() || trailing_slash {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive top-level bundle root must not be a symlink",
                ));
            }
            let target = read_bounded_symlink_target(&mut entry)?;
            let kind = classify_allowed_install_symlink(&rel_segments, &target, symlinks)?;
            validate_relative_symlink_containment(&rel_segments, &target)?;
            deferred_symlinks.push((rel_segments, target, kind));
        } else if file_type == 0o040000 || trailing_slash || entry.is_dir() {
            if !rel_segments.is_empty() {
                create_real_dir_chain(&app_root, &rel_segments)?;
            }
        } else if file_type == 0o100000 || file_type == 0 {
            if rel_segments.is_empty() {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive top-level bundle entry must be a directory",
                ));
            }
            let (parent_segments, file_name) = rel_segments.split_at(rel_segments.len() - 1);
            let parent_dir = create_real_dir_chain(&app_root, parent_segments)?;
            let dest_path = parent_dir.join(&file_name[0]);
            if fs::symlink_metadata(&dest_path).is_ok() {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive entry collides with an existing extracted path",
                ));
            }

            let remaining = MAX_APP_EXTRACTED_BYTES
                .checked_sub(total_extracted_bytes)
                .ok_or_else(|| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "extracted archive exceeded maximum uncompressed byte limit",
                    )
                })?;

            // Safe mode: strip SUID/SGID/sticky and group/other write bits while preserving
            // executable permission on binaries/scripts.
            let file_mode = if unix_mode & 0o100 != 0 { 0o755 } else { 0o644 };
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(file_mode)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&dest_path)
                .map_err(|_| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "failed to create extracted regular file",
                    )
                })?;

            let mut limited = entry.take(remaining.saturating_add(1));
            let written = io::copy(&mut limited, &mut out).map_err(|_| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "failed to decompress archive entry",
                )
            })?;
            if written > remaining {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "extracted archive exceeded maximum uncompressed byte limit",
                ));
            }
            total_extracted_bytes = total_extracted_bytes.saturating_add(written);
            out.set_permissions(fs::Permissions::from_mode(file_mode))
                .map_err(|_| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "failed to set extracted file permissions",
                    )
                })?;
        } else {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains unsupported special file type",
            ));
        }
    }

    // Pass 2: Materialize validated internal relative symlinks.
    for (rel_segments, target, _) in &deferred_symlinks {
        let (parent_segments, link_name) = rel_segments.split_at(rel_segments.len() - 1);
        let parent_dir = create_real_dir_chain(&app_root, parent_segments)?;
        let link_path = parent_dir.join(&link_name[0]);
        if fs::symlink_metadata(&link_path).is_ok() {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive symlink collides with an existing extracted entry",
            ));
        }
        symlink(target, &link_path).map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to create internal bundle symlink",
            )
        })?;
    }

    // Pass 3: Verify every symlink chain resolves strictly inside `app_root` without loops or
    // escape, and that bounded relative resource symlinks resolve to regular non-Mach-O files
    // (or stay strictly within their containing `Contents/Resources/` subtree in Team-ID mode).
    for (rel_segments, _, kind) in &deferred_symlinks {
        match kind {
            DeferredSymlinkKind::BundleResource { root_len } => {
                verify_symlink_chain_contained_under(&app_root, rel_segments, *root_len)?;
            }
            DeferredSymlinkKind::Framework => {
                verify_symlink_chain_contained(&app_root, rel_segments)?;
            }
            DeferredSymlinkKind::BoundedResource {
                bundle_prefix,
                rel_resource,
                allow_data_dir,
            } => {
                verify_symlink_chain_contained(&app_root, rel_segments)?;
                verify_bounded_resource_target(
                    &app_root,
                    bundle_prefix,
                    rel_resource,
                    *allow_data_dir,
                    error_code::ARCHIVE_INVALID,
                )?;
            }
        }
    }

    // Confirm `extract_root` contains strictly one top-level entry: the staged primary-name root.
    let mut top_entries = Vec::new();
    for item in fs::read_dir(extract_root).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to inspect extracted archive root",
        )
    })? {
        let entry = item.map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to read extracted archive root entry",
            )
        })?;
        top_entries.push(entry.file_name());
    }
    if top_entries.len() != 1 || top_entries[0] != OsStr::new(&primary_app_name) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive did not extract to exact single expected .app bundle",
        ));
    }

    // Verify required bundle skeleton files exist as regular files.
    let info_plist = app_root.join("Contents").join("Info.plist");
    if !fs::symlink_metadata(&info_plist).is_ok_and(|m| m.file_type().is_file()) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "extracted bundle is missing Contents/Info.plist",
        ));
    }
    if allowed_main_executable_paths.is_empty() {
        let macos_dir = app_root.join("Contents").join("MacOS");
        if !fs::symlink_metadata(&macos_dir).is_ok_and(|m| m.file_type().is_dir()) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "extracted bundle is missing Contents/MacOS directory",
            ));
        }
    } else if !allowed_main_executable_paths
        .iter()
        .any(|rel| fs::symlink_metadata(app_root.join(rel)).is_ok_and(|m| m.file_type().is_file()))
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "extracted bundle is missing main executable",
        ));
    }
    if let Some(icon_rel) = icon_relative_path {
        let icon_file = app_root.join(icon_rel);
        if !fs::symlink_metadata(&icon_file).is_ok_and(|m| m.file_type().is_file() && m.len() > 0) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("extracted bundle is missing non-empty app icon {icon_rel}"),
            ));
        }
    }

    Ok(app_root)
}

/// Validates one ZIP entry path and returns its segments strictly beneath `expected_root`.
fn validate_zip_entry_name(
    raw_name: &str,
    expected_root: &str,
) -> Result<(Vec<String>, bool), ActionError> {
    if raw_name.is_empty()
        || raw_name.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
        || raw_name.contains('\\')
        || raw_name.starts_with('/')
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains illegal or absolute entry path",
        ));
    }

    let trailing_slash = raw_name.ends_with('/');
    let trimmed = raw_name.strip_suffix('/').unwrap_or(raw_name);
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains malformed entry path",
        ));
    }

    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.is_empty() {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive entry path is empty",
        ));
    }

    for &seg in &segments {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains path traversal or empty path segment",
            ));
        }
        if seg == "__MACOSX" || seg.starts_with("._") || seg == ".DS_Store" {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains disallowed macOS metadata or AppleDouble entry",
            ));
        }
    }

    if segments[0] != expected_root {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("archive contains unexpected top-level entry outside {expected_root}"),
        ));
    }

    let rel = segments[1..].iter().map(|s| (*s).to_owned()).collect();
    Ok((rel, trailing_slash))
}

fn read_bounded_symlink_target(reader: &mut impl io::Read) -> Result<String, ActionError> {
    let mut buf = Vec::new();
    let mut limited = reader.take(MAX_SYMLINK_TARGET_BYTES + 1);
    limited.read_to_end(&mut buf).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to read symlink target from archive",
        )
    })?;
    if buf.is_empty() || u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_SYMLINK_TARGET_BYTES {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink target is empty or oversized",
        ));
    }
    let target = String::from_utf8(buf).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink target is not valid UTF-8",
        )
    })?;
    if target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) || target.contains('\\') {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink target contains illegal characters",
        ));
    }
    Ok(target)
}

fn is_safe_symlink_leaf_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_bounded_resource_symlink_target(target: &str) -> Option<&str> {
    if target.is_empty()
        || target.len() > MAX_BOUNDED_RESOURCE_SYMLINK_TARGET_BYTES
        || target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
        || target.contains('\\')
    {
        return None;
    }
    let rel = target.strip_prefix("../Resources/")?;
    if rel.is_empty() || rel.starts_with('/') || rel.ends_with('/') {
        return None;
    }
    if rel
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(rel)
}

fn is_relative_symlink_contained_under(
    rel_segments: &[String],
    root_len: usize,
    target: &str,
) -> bool {
    if rel_segments.len() <= root_len
        || target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return false;
    }
    let inner_parent = &rel_segments[root_len..rel_segments.len() - 1];
    let mut stack: Vec<&str> = inner_parent.iter().map(String::as_str).collect();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            Component::Normal(seg) => {
                let Some(seg_str) = seg.to_str() else {
                    return false;
                };
                stack.push(seg_str);
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    !stack.is_empty()
}

fn is_framework_bundle_symlink(rel_segments: &[String], target: &str) -> bool {
    if rel_segments.len() < 4
        || rel_segments[0] != "Contents"
        || rel_segments[1] != "Frameworks"
        || !rel_segments[2].ends_with(".framework")
        || rel_segments[2] == ".framework"
    {
        return false;
    }
    is_relative_symlink_contained_under(rel_segments, 3, target)
}

fn classify_allowed_install_symlink(
    rel_segments: &[String],
    target: &str,
    symlinks: &InstallSymlinkPolicy,
) -> Result<DeferredSymlinkKind, ActionError> {
    if symlinks.allow_bundle_resources_symlinks
        && let Some(root_len) = bundle_resources_root_len(rel_segments)
    {
        if is_relative_symlink_contained_under(rel_segments, root_len, target) {
            return Ok(DeferredSymlinkKind::BundleResource { root_len });
        }
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive resource symlink must stay strictly inside Contents/Resources/",
        ));
    }
    if symlinks.allow_team_anchor_macos_resource_symlinks
        && let Some(bundle_prefix) = bounded_macos_resource_symlink_bundle_prefix(rel_segments)
    {
        let Some(leaf) = rel_segments.last() else {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "bounded resource symlink path is empty",
            ));
        };
        if !is_safe_bounded_macos_resource_symlink_leaf(leaf) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "bounded resource symlink filename contains disallowed characters",
            ));
        }
        let Some(rel_resource) = parse_bounded_resource_symlink_target(target) else {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "bounded resource symlink target must stay strictly inside ../Resources/ (<= 256 bytes)",
            ));
        };
        return Ok(DeferredSymlinkKind::BoundedResource {
            bundle_prefix: bundle_prefix.to_vec(),
            rel_resource: rel_resource.to_owned(),
            allow_data_dir: true,
        });
    }
    if symlinks.allow_framework_bundle_symlinks
        && !is_forbidden_team_anchor_symlink_location(rel_segments)
        && is_framework_bundle_symlink(rel_segments, target)
    {
        return Ok(DeferredSymlinkKind::Framework);
    }
    let rel_path = rel_segments.join("/");
    for nested_bundle_path in &symlinks.allowed_resource_symlink_bundles {
        let prefix = format!("{nested_bundle_path}/Contents/MacOS/");
        if let Some(leaf) = rel_path.strip_prefix(&prefix)
            && !leaf.contains('/')
        {
            if !is_safe_symlink_leaf_name(leaf) {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "bounded resource symlink filename contains disallowed characters",
                ));
            }
            let Some(rel_resource) = parse_bounded_resource_symlink_target(target) else {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "bounded resource symlink target must stay strictly inside ../Resources/ (<= 256 bytes)",
                ));
            };
            let bundle_prefix: Vec<String> = nested_bundle_path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            return Ok(DeferredSymlinkKind::BoundedResource {
                bundle_prefix,
                rel_resource: rel_resource.to_owned(),
                allow_data_dir: false,
            });
        }
    }
    Err(ActionError::coded(
        error_code::ARCHIVE_INVALID,
        "archive symlink is not permitted by install policy",
    ))
}

fn verify_non_executable_non_macho_file(
    path: &Path,
    err_code: &'static str,
) -> Result<(), ActionError> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| {
            ActionError::coded(err_code, "failed to open bounded resource symlink target")
        })?;
    let fmeta = file.metadata().map_err(|_| {
        ActionError::coded(
            err_code,
            "failed to inspect bounded resource symlink target metadata",
        )
    })?;
    if !fmeta.file_type().is_file() {
        return Err(ActionError::coded(
            err_code,
            "bounded resource symlink target must be a regular non-symlink file",
        ));
    }
    if (fmeta.permissions().mode() & 0o111) != 0 {
        return Err(ActionError::coded(
            err_code,
            "bounded resource symlink target must not be executable",
        ));
    }
    let mut head = [0u8; 8];
    let n = file.read(&mut head).map_err(|_| {
        ActionError::coded(err_code, "failed to read bounded resource symlink target")
    })?;
    if app_sign::is_macho_header(&head[..n]) {
        return Err(ActionError::coded(
            err_code,
            "bounded resource symlink must not target a Mach-O binary",
        ));
    }
    Ok(())
}

fn verify_bounded_resource_data_dir(
    dir: &Path,
    depth: usize,
    visited_entries: &mut usize,
    err_code: &'static str,
) -> Result<(), ActionError> {
    if depth > MAX_BOUNDED_RESOURCE_DIR_DEPTH {
        return Err(ActionError::coded(
            err_code,
            "bounded resource symlink target directory exceeds maximum nesting depth",
        ));
    }
    let mut entries = Vec::new();
    for item in fs::read_dir(dir).map_err(|_| {
        ActionError::coded(
            err_code,
            "failed to inspect bounded resource symlink target directory",
        )
    })? {
        let entry = item.map_err(|_| {
            ActionError::coded(
                err_code,
                "failed to read bounded resource symlink target directory entry",
            )
        })?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        *visited_entries = visited_entries.saturating_add(1);
        if *visited_entries > MAX_BOUNDED_RESOURCE_DIR_ENTRIES {
            return Err(ActionError::coded(
                err_code,
                "bounded resource symlink target directory exceeds maximum entry count",
            ));
        }
        let name = entry.file_name().into_string().map_err(|_| {
            ActionError::coded(
                err_code,
                "bounded resource symlink target directory contains non-UTF-8 entry name",
            )
        })?;
        if is_nested_bundle_dir_name(&name) {
            return Err(ActionError::coded(
                err_code,
                "bounded resource symlink target directory must not contain a nested bundle",
            ));
        }
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path).map_err(|_| {
            ActionError::coded(
                err_code,
                "failed to inspect bounded resource symlink target descendant",
            )
        })?;
        let ft = meta.file_type();
        if ft.is_dir() {
            verify_bounded_resource_data_dir(&entry_path, depth + 1, visited_entries, err_code)?;
        } else if ft.is_file() {
            verify_non_executable_non_macho_file(&entry_path, err_code)?;
        } else {
            return Err(ActionError::coded(
                err_code,
                "bounded resource symlink target directory must contain only regular non-executable data files and directories",
            ));
        }
    }
    Ok(())
}

fn verify_bounded_resource_target(
    app_root: &Path,
    bundle_prefix: &[String],
    rel_resource: &str,
    allow_data_dir: bool,
    err_code: &'static str,
) -> Result<(), ActionError> {
    let mut current = app_root.to_path_buf();
    for seg in bundle_prefix
        .iter()
        .map(String::as_str)
        .chain(["Contents", "Resources"])
    {
        if seg.is_empty() || matches!(seg, "." | "..") {
            return Err(ActionError::coded(
                err_code,
                "bounded resource symlink ancestor path segment is invalid",
            ));
        }
        current.push(seg);
        let meta = fs::symlink_metadata(&current).map_err(|_| {
            ActionError::coded(
                err_code,
                "bounded resource symlink target directory missing",
            )
        })?;
        if !meta.file_type().is_dir() {
            return Err(ActionError::coded(
                err_code,
                "bounded resource symlink ancestor must be a real directory",
            ));
        }
    }
    let resource_segments: Vec<&str> = rel_resource.split('/').collect();
    if resource_segments.is_empty()
        || resource_segments
            .iter()
            .any(|seg| seg.is_empty() || matches!(*seg, "." | ".."))
    {
        return Err(ActionError::coded(
            err_code,
            "bounded resource symlink target path is invalid",
        ));
    }
    if resource_segments
        .iter()
        .any(|seg| is_nested_bundle_dir_name(seg))
    {
        return Err(ActionError::coded(
            err_code,
            "bounded resource symlink target must not reference a nested bundle",
        ));
    }
    for dir_seg in &resource_segments[..resource_segments.len() - 1] {
        current.push(dir_seg);
        let meta = fs::symlink_metadata(&current).map_err(|_| {
            ActionError::coded(
                err_code,
                "bounded resource symlink target subdirectory missing",
            )
        })?;
        if !meta.file_type().is_dir() {
            return Err(ActionError::coded(
                err_code,
                "bounded resource symlink target subdirectory must be a real directory",
            ));
        }
    }
    current.push(resource_segments[resource_segments.len() - 1]);
    let meta = fs::symlink_metadata(&current).map_err(|_| {
        ActionError::coded(
            err_code,
            "bounded resource symlink target does not exist inside Contents/Resources",
        )
    })?;
    let ft = meta.file_type();
    if ft.is_file() {
        verify_non_executable_non_macho_file(&current, err_code)
    } else if allow_data_dir && ft.is_dir() {
        let mut visited_entries: usize = 0;
        verify_bounded_resource_data_dir(&current, 0, &mut visited_entries, err_code)
    } else {
        Err(ActionError::coded(
            err_code,
            if allow_data_dir {
                "bounded resource symlink target must be a regular non-symlink file or pure-data directory"
            } else {
                "bounded resource symlink target must be a regular non-symlink file"
            },
        ))
    }
}

/// Lexically validates that `target` (interpreted relative to `link_rel_segments`'s parent inside
/// the app bundle) is relative and never escapes the app bundle root.
fn validate_relative_symlink_containment(
    link_rel_segments: &[String],
    target: &str,
) -> Result<(), ActionError> {
    if target.starts_with('/') {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains absolute symlink target",
        ));
    }
    let parent_len = link_rel_segments.len().saturating_sub(1);
    let mut stack: Vec<&str> = link_rel_segments[..parent_len]
        .iter()
        .map(String::as_str)
        .collect();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive symlink escapes app bundle root",
                    ));
                }
            }
            Component::Normal(seg) => {
                let seg_str = seg.to_str().ok_or_else(|| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive symlink contains non-UTF-8 segment",
                    )
                })?;
                stack.push(seg_str);
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive contains absolute symlink target",
                ));
            }
        }
    }
    if stack.is_empty() {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink must resolve inside the app bundle",
        ));
    }
    Ok(())
}

/// Resolves a created symlink inside `app_root` step-by-step (following intermediate symlinks up to
/// [`MAX_SYMLINK_DEPTH`]) to guarantee that chained symlinks cannot escape `app_root` or loop.
fn verify_symlink_chain_contained(
    app_root: &Path,
    initial_rel: &[String],
) -> Result<(), ActionError> {
    verify_symlink_chain_contained_under(app_root, initial_rel, 0)
}

/// Resolves a created symlink inside `app_root` step-by-step while enforcing that the resolution
/// never traverses above `initial_rel[..boundary_len]` (e.g. a bundle's `Contents/Resources/`
/// subtree) and resolves strictly beneath that boundary without loops or absolute targets.
fn verify_symlink_chain_contained_under(
    app_root: &Path,
    initial_rel: &[String],
    boundary_len: usize,
) -> Result<(), ActionError> {
    if initial_rel.len() <= boundary_len {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink chain must resolve strictly inside its permitted subtree",
        ));
    }
    let mut boundary_dir = app_root.to_path_buf();
    for part in &initial_rel[..boundary_len] {
        boundary_dir.push(part);
        if !fs::symlink_metadata(&boundary_dir).is_ok_and(|m| m.file_type().is_dir()) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive symlink subtree root must be a real directory",
            ));
        }
    }

    let mut resolved: Vec<String> = initial_rel[..boundary_len].to_vec();
    let mut pending: Vec<String> = initial_rel[boundary_len..].to_vec();
    let mut hops: usize = 0;

    while !pending.is_empty() {
        let seg = pending.remove(0);
        if seg == "." || seg.is_empty() {
            continue;
        }
        if seg == ".." {
            if resolved.len() <= boundary_len {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    if boundary_len == 0 {
                        "archive symlink chain escapes app bundle root"
                    } else {
                        "archive symlink chain escapes permitted Contents/Resources subtree"
                    },
                ));
            }
            resolved.pop();
            continue;
        }
        resolved.push(seg);
        let mut candidate = app_root.to_path_buf();
        for part in &resolved {
            candidate.push(part);
        }
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && meta.file_type().is_symlink()
        {
            hops += 1;
            if hops > MAX_SYMLINK_DEPTH {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive contains cyclic or overly deep symlink chain",
                ));
            }
            let target_path = fs::read_link(&candidate).map_err(|_| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "failed to inspect extracted symlink target",
                )
            })?;
            let target_str = target_path.to_str().ok_or_else(|| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "extracted symlink target is not UTF-8",
                )
            })?;
            if target_str.is_empty()
                || u64::try_from(target_str.len()).unwrap_or(u64::MAX) > MAX_SYMLINK_TARGET_BYTES
                || target_str.starts_with('/')
                || target_str.contains('\\')
                || target_str.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
            {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive symlink chain targets an absolute path",
                ));
            }
            // Pop the symlink itself; prepend target's segments ahead of remaining path segments.
            resolved.pop();
            let mut next_pending: Vec<String> = target_str
                .split('/')
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            next_pending.extend(pending);
            pending = next_pending;
        }
    }
    if resolved.len() <= boundary_len {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            if boundary_len == 0 {
                "archive symlink chain must resolve strictly inside the app bundle, not to its root"
            } else {
                "archive symlink chain must resolve strictly inside Contents/Resources, not to its root"
            },
        ));
    }
    Ok(())
}

/// Ensures every directory component beneath `app_root` exists as a real directory (never following
/// a symlink) with explicit `0o755` permissions independent of process `umask`.
fn create_real_dir_chain(app_root: &Path, segments: &[String]) -> Result<PathBuf, ActionError> {
    let mut current = app_root.to_path_buf();
    for seg in segments {
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive attempts to traverse non-directory or symlink parent",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .mode(0o755)
                    .create(&current)
                    .map_err(|_| {
                        ActionError::coded(
                            error_code::ARCHIVE_INVALID,
                            "failed to create extracted bundle directory",
                        )
                    })?;
                fs::set_permissions(&current, fs::Permissions::from_mode(0o755)).map_err(|_| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "failed to set extracted bundle directory permissions",
                    )
                })?;
            }
            Err(_) => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "failed to stat extracted bundle directory",
                ));
            }
        }
    }
    Ok(current)
}

/// RAII cleanup guard for a temporary sibling directory created inside `dest_dir` during
/// cross-mount pre-staging or swap rollback.
struct SiblingDirGuard {
    path: Option<PathBuf>,
}

impl SiblingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for SiblingDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Atomically swaps `staged_app_path` into `live_app_path`, retaining at most 1 prior rollback
/// copy under `<state_dir>/app-install-rollback/<app>/<prev_id>/`, and re-verifying the live
/// bundle with automatic rollback if post-swap verification fails.
///
/// Always ensures the replacement of `live_app_path` uses instantaneous same-mount `rename(2)`:
/// when `staged_app_path` or `rollback_app_root` is on a different filesystem (`dev()`) than
/// `dest_dir`, copies are completed **before** moving `live_app_path` so an `ENOSPC` or crash
/// never leaves `/Applications/Conn.app` missing.
///
/// When `retired_app_path` names a verified managed bundle under another approved name (see
/// [`managed_retired_app_path`]), its rollback copy is secured before it stops being installed: on
/// the rollback volume it moves straight into the slot, and on another volume it is copied there
/// before anything is touched. A failure leaves or puts it back where it was and withdraws the new
/// bundle.
#[allow(clippy::too_many_arguments)]
fn swap_with_rollback(
    env: &InstallEnv,
    dest_dir: &Path,
    staged_app_path: &Path,
    live_app_path: &Path,
    retired_app_path: Option<&Path>,
    order: &AppInstallOrder,
    spec: &ResolvedInstallSpec,
    user_owner: Option<(u32, u32)>,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<bool, ActionError> {
    let rollback_app_root = env.rollback_app_root(order.app.clone());
    let dest_dev = fs::symlink_metadata(dest_dir)
        .map_err(|_| {
            ActionError::coded(
                error_code::SWAP_FAILED,
                "failed to inspect target Applications directory",
            )
        })?
        .dev();
    let staged_dev = fs::symlink_metadata(staged_app_path)
        .map_err(|_| {
            ActionError::coded(
                error_code::SWAP_FAILED,
                "failed to inspect staged app bundle",
            )
        })?
        .dev();

    // 1. If staged bundle lives on a different mount than `dest_dir`, pre-stage into a same-mount
    //    sibling directory inside `dest_dir` BEFORE touching `live_app_path`.
    let mut sibling_stage: Option<SiblingDirGuard> = None;
    let swap_source: PathBuf = if staged_dev == dest_dev {
        staged_app_path.to_path_buf()
    } else {
        let stage_path = dest_dir.join(format!(".orbit-app-stage-{}", Uuid::new_v4().simple()));
        let guard = SiblingDirGuard::new(stage_path.clone());
        copy_dir_preserving_symlinks(staged_app_path, &stage_path).map_err(|err| {
            ActionError::coded(
                error_code::SWAP_FAILED,
                format!("failed to pre-stage verified bundle on target mount: {err}"),
            )
        })?;
        if let Some((uid, gid)) = user_owner {
            lchown_tree(&stage_path, uid, gid).map_err(|_| {
                ActionError::coded(
                    error_code::SWAP_FAILED,
                    "failed to assign primary_user ownership to pre-staged app bundle",
                )
            })?;
        }
        sibling_stage = Some(guard);
        stage_path
    };

    // 2. Prepare the rollback slot, and every copy it needs from another mount, while each
    //    installed app stays where it is.
    let device = |path: &Path| fs::symlink_metadata(path).ok().map(|meta| meta.dev());
    let live_dev = device(live_app_path);
    let mut rollback_slot_dir: Option<PathBuf> = None;
    let mut same_mount_backup: Option<PathBuf> = None;
    let mut sibling_old: Option<SiblingDirGuard> = None;
    let mut retired: Option<RetiredApp<'_>> = None;

    if live_dev.is_some() || retired_app_path.is_some() {
        let (slot_dir, rollback_dev) = create_rollback_slot(&rollback_app_root)?;
        let abandon = |err: String| {
            let _ = fs::remove_dir_all(&slot_dir);
            ActionError::coded(error_code::SWAP_FAILED, err)
        };
        if let Some(path) = retired_app_path {
            let name = path
                .file_name()
                .ok_or_else(|| abandon("retired app path has no name".into()))?;
            let slot_copy = slot_dir.join(name);
            let same_mount =
                device(path).is_some_and(|dev| env.shares_rollback_mount(dev, rollback_dev));
            if !same_mount {
                copy_dir_preserving_symlinks(path, &slot_copy).map_err(|err| {
                    abandon(format!(
                        "failed to copy the retired app into rollback slot: {err}"
                    ))
                })?;
            }
            // Where it goes once the new bundle has landed: the slot itself, or a sibling that is
            // deleted once the copy in the slot is the one that counts.
            let moved_to = if same_mount {
                slot_copy
            } else {
                dest_dir.join(format!(".orbit-app-legacy-{}", Uuid::new_v4().simple()))
            };
            retired = Some(RetiredApp {
                path,
                moved_to,
                in_slot: same_mount,
            });
        }
        if let Some(live_dev) = live_dev {
            let rollback_app = slot_dir.join(&spec.primary_app_name);
            if env.shares_rollback_mount(live_dev, rollback_dev) {
                // Instantaneous same-mount move directly into the rollback slot.
                fs::rename(live_app_path, &rollback_app).map_err(|err| {
                    abandon(format!(
                        "failed to move existing app into rollback slot: {err}"
                    ))
                })?;
                same_mount_backup = Some(rollback_app);
            } else {
                // Cross-mount rollback: copy live app into rollback slot FIRST while live app
                // stays intact, then instantaneously rename live app to a same-mount sibling.
                copy_dir_preserving_symlinks(live_app_path, &rollback_app).map_err(|err| {
                    abandon(format!(
                        "failed to copy existing app into rollback slot: {err}"
                    ))
                })?;
                let old_sibling_path =
                    dest_dir.join(format!(".orbit-app-old-{}", Uuid::new_v4().simple()));
                fs::rename(live_app_path, &old_sibling_path).map_err(|err| {
                    abandon(format!("failed to move existing app aside for swap: {err}"))
                })?;
                sibling_old = Some(SiblingDirGuard::new(old_sibling_path));
            }
        }
        rollback_slot_dir = Some(slot_dir);
    }

    // 3. Instantaneous same-mount rename of verified bundle into `live_app_path`.
    if let Err(err) = fs::rename(&swap_source, live_app_path) {
        let restored = restore_same_mount_backup(
            sibling_old.as_mut(),
            same_mount_backup.as_deref(),
            rollback_slot_dir.as_deref(),
            live_app_path,
        );
        return Err(ActionError::coded(
            error_code::SWAP_FAILED,
            format!(
                "failed to swap staged app into destination ({err}); {}",
                if restored {
                    "previous app restored cleanly"
                } else {
                    "rollback restoration failed"
                }
            ),
        ));
    }
    if let Some(guard) = sibling_stage.as_mut() {
        guard.disarm();
    }

    // Withdraws the new bundle and puts the previous one back.
    let mut withdraw = |rollback_slot_dir: Option<&Path>| {
        let failed_sibling =
            dest_dir.join(format!(".orbit-app-failed-{}", Uuid::new_v4().simple()));
        let _failed_guard = SiblingDirGuard::new(failed_sibling.clone());
        if fs::rename(live_app_path, &failed_sibling).is_err() {
            let _ = fs::remove_dir_all(live_app_path);
        }
        restore_same_mount_backup(
            sibling_old.as_mut(),
            same_mount_backup.as_deref(),
            rollback_slot_dir,
            live_app_path,
        )
    };

    // 3b. Rename transition: retire the verified managed bundle. On failure undo step 3, so it
    //     stays the only install.
    if let Some(retired) = &retired
        && let Err(err) = fs::rename(retired.path, &retired.moved_to)
    {
        let restored = withdraw(rollback_slot_dir.as_deref());
        return Err(ActionError::coded(
            error_code::SWAP_FAILED,
            format!(
                "failed to retire legacy app bundle ({err}); {}",
                if restored {
                    "new install withdrawn and legacy app left in place"
                } else {
                    "rollback restoration failed"
                }
            ),
        ));
    }

    // 4. Post-swap deep signature re-verification; restore previous app instantaneously on failure.
    let post_verify = verifier
        .codesign_verify(live_app_path, true, controls)
        .and_then(|()| {
            let details = verifier.codesign_details(live_app_path, controls)?;
            verify_signature_details(&details, &order.expected_bundle_id, &order.expected_team_id)
                .map_err(remap_verify_error)
        });

    if let Err(verify_err) = post_verify {
        // The retired app first: until it is back, the slot may hold its only copy and stays.
        let legacy_restored = retired
            .as_ref()
            .is_none_or(|retired| fs::rename(&retired.moved_to, retired.path).is_ok());
        let restored = withdraw(rollback_slot_dir.as_deref().filter(|_| legacy_restored));
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "post-swap signature verification failed ({}); {}",
                verify_err.message(),
                if restored && legacy_restored {
                    "previous app restored via automatic rollback"
                } else {
                    "no prior app to restore or rollback failed"
                }
            ),
        ));
    }

    // 4b. The slot holds the retired app now. A sibling left by a cross-mount copy is spent.
    if let Some(retired) = retired.filter(|retired| !retired.in_slot) {
        let _ = fs::remove_dir_all(&retired.moved_to);
    }

    // 4c. When requested and permitted by local policy, restart configured running LaunchAgents
    //     pointing into this bundle and confirm the replacement runs the new executable BEFORE
    //     pruning older rollback copies.
    let restarted =
        reload_launch_agents_if_running(env, live_app_path, order, spec, verifier, controls)?;

    // 5. Prune older rollback directories, keeping at most MAX_ROLLBACK_COPIES (1).
    //    `sibling_old` (if cross-mount) drops cleanly here while `rollback_app` remains retained.
    prune_rollback_dirs(&rollback_app_root, MAX_ROLLBACK_COPIES);
    Ok(restarted)
}

/// Parses top-level `state`, `pid`, and `program` lines from `launchctl print`
/// (skipping deeper-indented blocks such as endpoints and environment).
fn parse_launchctl_print(text: &str) -> LaunchdJobStatus {
    let mut status = LaunchdJobStatus::default();
    for line in text.lines() {
        let Some((key, value)) = line
            .strip_prefix('\t')
            .filter(|t| !t.starts_with(['\t', ' ']))
            .and_then(|t| t.split_once(" = "))
        else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "state" if !value.is_empty() => status.state = Some(value.to_owned()),
            "pid" => status.pid = value.parse().ok().filter(|pid| *pid > 0),
            "program" if !value.is_empty() => status.program = Some(PathBuf::from(value)),
            _ => {}
        }
    }
    status
}

/// Restarts any loaded, running LaunchAgents configured in `spec.reload_launch_agents` pointing
/// into `live_app_path` via `launchctl kickstart -k` (which sends `SIGTERM` and spawns its
/// replacement) and confirms the replacement runs the new binary (or, for non-required
/// socket-activated helpers without `KeepAlive`, that the old process exited cleanly).
fn reload_launch_agents_if_running(
    env: &InstallEnv,
    live_app_path: &Path,
    order: &AppInstallOrder,
    spec: &ResolvedInstallSpec,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<bool, ActionError> {
    let Some(uid) = env.primary_user_uid().filter(|_| {
        order.restart_if_running
            && spec.allow_restart_if_running
            && !spec.reload_launch_agents.is_empty()
    }) else {
        return Ok(false);
    };

    let (max_checks, poll_interval) = RESTART_POLL;
    let mut restarted_required = false;

    for (label, require_running) in &spec.reload_launch_agents {
        let require_running = *require_running;
        check_not_fenced(controls)?;
        let target = format!("gui/{uid}/{label}");
        let Some(print_out) = verifier.launchctl_print(&target, controls)? else {
            continue;
        };
        let job = parse_launchctl_print(&print_out);
        let Some(old_pid) = job.pid.filter(|_| job.state.as_deref() == Some("running")) else {
            continue;
        };
        let Some(program) = job
            .program
            .as_deref()
            .filter(|p| p.starts_with(live_app_path))
        else {
            continue;
        };
        let want_id = fs::metadata(program).ok().map(|m| (m.dev(), m.ino()));

        verifier.launchctl_kickstart(&target, controls)?;

        let mut confirmed = false;
        for attempt in 0..max_checks {
            check_not_fenced(controls)?;
            if let Some(after) = verifier
                .launchctl_print(&target, controls)?
                .map(|out| parse_launchctl_print(&out))
            {
                let running = after.state.as_deref() == Some("running");
                let on_new_binary = running
                    && after.pid.is_some_and(|p| p != old_pid)
                    && after
                        .pid
                        .and_then(|p| verifier.process_executable_path(p))
                        .and_then(|exe| fs::metadata(&exe).ok())
                        .map(|m| (m.dev(), m.ino()))
                        == want_id
                    && want_id.is_some();
                let stopped_cleanly = !require_running && !running && after.pid.is_none();
                if on_new_binary || stopped_cleanly {
                    confirmed = true;
                    break;
                }
            }
            if attempt + 1 < max_checks && !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
        }
        if !confirmed {
            return Err(ActionError::coded(
                error_code::SWAP_FAILED,
                format!("managed launchd job {target} did not come up on the new bundle"),
            ));
        }
        if require_running {
            restarted_required = true;
        }
    }

    Ok(restarted_required)
}

/// A verified managed bundle under another approved name, on its way out.
struct RetiredApp<'a> {
    /// Where it is installed.
    path: &'a Path,
    /// Where it moves once the new bundle has landed.
    moved_to: PathBuf,
    /// Whether that is the rollback slot itself. Otherwise the slot already holds a copy.
    in_slot: bool,
}

/// Creates an empty rollback slot and returns it with its device.
fn create_rollback_slot(rollback_app_root: &Path) -> Result<(PathBuf, u64), ActionError> {
    ensure_private_dir(rollback_app_root, error_code::SWAP_FAILED)?;
    let slot_dir = rollback_app_root.join(format!(
        "{:016}-{:.8}",
        Utc::now().timestamp_millis().max(0),
        Uuid::new_v4().simple()
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&slot_dir)
        .map_err(|_| {
            ActionError::coded(
                error_code::SWAP_FAILED,
                "failed to create local rollback directory",
            )
        })?;
    let device = fs::symlink_metadata(&slot_dir)
        .map_err(|_| {
            let _ = fs::remove_dir_all(&slot_dir);
            ActionError::coded(
                error_code::SWAP_FAILED,
                "failed to inspect local rollback directory",
            )
        })?
        .dev();
    Ok((slot_dir, device))
}

/// Puts the app a swap displaced back at `live_app_path` and deletes the now empty slot. Without
/// a displaced app only the slot goes.
fn restore_same_mount_backup(
    sibling_old: Option<&mut SiblingDirGuard>,
    same_mount_backup: Option<&Path>,
    rollback_slot_dir: Option<&Path>,
    live_app_path: &Path,
) -> bool {
    if let Some(guard) = sibling_old {
        if fs::rename(guard.path(), live_app_path).is_ok() {
            guard.disarm();
            if let Some(slot) = rollback_slot_dir {
                let _ = fs::remove_dir_all(slot);
            }
            return true;
        }
        return false;
    }
    if let Some(backup) = same_mount_backup {
        if fs::rename(backup, live_app_path).is_ok() {
            if let Some(slot) = rollback_slot_dir {
                let _ = fs::remove_dir_all(slot);
            }
            return true;
        }
        return false;
    }
    if let Some(slot) = rollback_slot_dir {
        let _ = fs::remove_dir_all(slot);
    }
    true
}

/// Retains at most `keep` newest rollback subdirectories (sorted lexicographically by timestamped
/// name) under `rollback_app_root`.
fn prune_rollback_dirs(rollback_app_root: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(rollback_app_root) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            let path = e.path();
            fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.file_type().is_dir())
                .map(|_| (name, path))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    while dirs.len() > keep {
        let (_, old_path) = dirs.remove(0);
        let _ = fs::remove_dir_all(old_path);
    }
}

/// Recursively copies `src` to `dst` preserving symlinks (without following them) and exact Unix
/// permissions. Directories are created writable (`0o700`) first and restored to their preserved
/// mode after copying children so read-only (`0o555`) source directories copy cleanly without
/// `EACCES`.
fn copy_dir_preserving_symlinks(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let preserved_mode = meta.permissions().mode() & 0o777;
    fs::DirBuilder::new().mode(0o700).create(dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        let child_meta = fs::symlink_metadata(&child_src)?;
        let ft = child_meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&child_src)?;
            symlink(&target, &child_dst)?;
        } else if ft.is_dir() {
            copy_dir_preserving_symlinks(&child_src, &child_dst)?;
        } else if ft.is_file() {
            fs::copy(&child_src, &child_dst)?;
            let child_mode = child_meta.permissions().mode() & 0o777;
            fs::set_permissions(&child_dst, fs::Permissions::from_mode(child_mode))?;
        }
    }
    fs::set_permissions(dst, fs::Permissions::from_mode(preserved_mode))?;
    Ok(())
}

/// Sets `(uid, gid)` ownership on `path` without following symlinks (`libc::lchown`).
fn lchown_path(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated C string; `libc::lchown` changes ownership of
    // the directory entry itself without following symlinks.
    let rc = unsafe { libc::lchown(c_path.as_ptr(), uid, gid) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Recursively assigns `(uid, gid)` ownership across `root` using `libc::lchown` (never following
/// symlinks).
fn lchown_tree(root: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(root)?;
    if meta.file_type().is_dir() {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            lchown_tree(&entry.path(), uid, gid)?;
        }
    }
    lchown_path(root, uid, gid)
}

fn ensure_target_applications_dir(
    dest_dir: &Path,
    scope: MacAppInstallScope,
    user_owner: Option<(u32, u32)>,
) -> Result<(), ActionError> {
    match fs::symlink_metadata(dest_dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "target Applications path is not a directory",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => match scope {
            MacAppInstallScope::UserApplications => {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o755)
                    .create(dest_dir)
                    .map_err(|_| {
                        ActionError::coded(
                            error_code::SWAP_FAILED,
                            "failed to create user ~/Applications directory",
                        )
                    })?;
                fs::set_permissions(dest_dir, fs::Permissions::from_mode(0o755)).map_err(|_| {
                    ActionError::coded(
                        error_code::SWAP_FAILED,
                        "failed to set user ~/Applications directory permissions",
                    )
                })?;
                if let Some((uid, gid)) = user_owner {
                    lchown_path(dest_dir, uid, gid).map_err(|_| {
                        ActionError::coded(
                            error_code::SWAP_FAILED,
                            "failed to set user ~/Applications directory ownership",
                        )
                    })?;
                }
                Ok(())
            }
            MacAppInstallScope::Applications => Err(ActionError::coded(
                error_code::HOST_REFUSED,
                "system Applications directory does not exist",
            )),
        },
        Err(_) => Err(ActionError::coded(
            error_code::SWAP_FAILED,
            "failed to inspect target Applications directory",
        )),
    }
}

fn ensure_private_dir(path: &Path, err_code: &'static str) -> Result<(), ActionError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(ActionError::coded(
            err_code,
            "expected private state directory, found non-directory",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| ActionError::coded(err_code, "failed to create private state directory")),
        Err(_) => Err(ActionError::coded(
            err_code,
            "failed to inspect private state directory",
        )),
    }
}

fn read_installed_record(path: &Path) -> Option<InstalledAppRecord> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn path_str<'a>(path: &'a Path, code: &'static str) -> Result<&'a str, ActionError> {
    path.to_str()
        .ok_or_else(|| ActionError::coded(code, "filesystem path is not valid UTF-8"))
}

fn remap_verify_error(err: ActionError) -> ActionError {
    ActionError::coded(error_code::VERIFY_FAILED, err.message().to_owned())
}

/// Replaces any `http://...` or `https://...` URL token in `text` with [`redact_download_url`] so
/// presigned query parameters (`X-Amz-Signature`, `X-Amz-Security-Token`, etc.) and embedded
/// credentials can never survive into error messages or logs.
fn redact_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let next_https = rest.find("https://");
        let next_http = rest.find("http://");
        let start = match (next_https, next_http) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ',' | ';' | '`')
            })
            .unwrap_or(after.len());
        out.push_str(&redact_download_url(&after[..end]));
        rest = &after[end..];
    }
    out
}

fn sanitize_install_error(err: ActionError) -> ActionError {
    let code = err.code().to_owned();
    let urls_redacted = redact_urls_in_text(err.message());
    let redacted = orbit_redact::redact_credentials(&urls_redacted);
    let bounded = bounded_label(&redacted, MAX_ERROR_BYTES);
    ActionError::coded(code, bounded)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse as _;
    use axum::routing::get;
    use orbit_proto::macos_signing::{
        ApprovedHelper, BundleIdentity, CEF_PLATFORM, CEF_VERSION, COMMANDER_CEF_PLIST_KEYS,
        COMMANDER_FLAT_CEF_HELPERS, COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
        COMMANDER_NESTED_CEF_HOST_HELPERS, COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
        MIN_CEF_SIGNED_ZIP_BYTES, Sha256Hex,
    };

    const TRUSTED_TEAM_ID: &str = "TEAMID1234";
    use serde_json::json;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    const COMMIT_V1: &str = "1111111111111111111111111111111111111111";
    const COMMIT_V2: &str = "2222222222222222222222222222222222222222";
    const COMMIT_V3: &str = "3333333333333333333333333333333333333333";
    const CEF_SHA: &str = "11223344556677889900aabbccddeeff00112233445566778899aabbccddeeff";
    const PRESIGNED_SECRET: &str = "AWS_PRESIGNED_SECRET_TOKEN_DO_NOT_LEAK_42";

    fn sample_cef_binding() -> SignedCefRuntimeBinding {
        SignedCefRuntimeBinding::new(
            CEF_VERSION,
            CEF_PLATFORM,
            Sha256Hex::parse(CEF_SHA).expect("cef sha"),
            MIN_CEF_SIGNED_ZIP_BYTES,
        )
        .expect("cef binding")
    }

    fn build_info_plist(
        bundle_id: &str,
        version: &str,
        commit: &str,
        cef: Option<&SignedCefRuntimeBinding>,
    ) -> String {
        let cef_block = match cef {
            Some(b) => format!(
                "  <key>{}</key>\n  <string>{}</string>\n  <key>{}</key>\n  <string>{}</string>\n  <key>{}</key>\n  <integer>{}</integer>\n",
                COMMANDER_CEF_PLIST_KEYS.version,
                b.cef_version,
                COMMANDER_CEF_PLIST_KEYS.archive_sha256,
                b.archive_sha256,
                COMMANDER_CEF_PLIST_KEYS.archive_bytes,
                b.archive_bytes,
            ),
            None => String::new(),
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleExecutable</key>
  <string>conn</string>
  <key>CFBundleIconFile</key>
  <string>Conn</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>OrbitSourceCommit</key>
  <string>{commit}</string>
{cef_block}</dict>
</plist>
"#
        )
    }

    fn valid_codesign_details(identifier: &str) -> String {
        format!(
            "Executable=/Applications/Conn.app/Contents/MacOS/conn\n\
             Identifier={identifier}\n\
             Format=app bundle with Mach-O thin (arm64)\n\
             CodeDirectory v=20500 size=1024 flags=0x10000(runtime) hashes=10+7 location=embedded\n\
             Authority=Developer ID Application: Hard Impact B.V. ({TRUSTED_TEAM_ID})\n\
             Authority=Developer ID Certification Authority\n\
             Authority=Apple Root CA\n\
             Timestamp=17 Dec 2026 at 12:00:00\n\
             TeamIdentifier={TRUSTED_TEAM_ID}\n"
        )
    }

    fn build_commander_zip(
        version: &str,
        commit: &str,
        cef: Option<&SignedCefRuntimeBinding>,
        include_framework_symlink: bool,
    ) -> (Vec<u8>, String) {
        build_commander_zip_rooted(
            ApprovedMacApp::Commander.app_name(),
            version,
            commit,
            cef,
            include_framework_symlink,
            COMMANDER_FLAT_CEF_HELPERS,
        )
    }

    /// The approved desktop identity whose archive root is `root`; `Conn.app`'s for any other.
    fn desktop_identity(root: &str) -> BundleIdentity {
        let identities = ApprovedMacApp::Commander.bundle().identities();
        *identities
            .iter()
            .find(|identity| identity.names().contains(&root))
            .unwrap_or(&identities[0])
    }

    /// Builds a desktop release ZIP under top-level `root`: `Conn.app`, or a name of the retained
    /// `Commander.app` identity.
    fn build_commander_zip_rooted(
        root: &str,
        version: &str,
        commit: &str,
        cef: Option<&SignedCefRuntimeBinding>,
        include_framework_symlink: bool,
        helpers: &[ApprovedHelper],
    ) -> (Vec<u8>, String) {
        build_commander_zip_with_extra(
            root,
            version,
            commit,
            cef,
            include_framework_symlink,
            helpers,
            &[],
        )
    }

    /// [`build_commander_zip_rooted`] plus extra bundle-relative executable `(path, bytes)`
    /// members (for empty or misplaced helper fixtures).
    fn build_commander_zip_with_extra(
        root: &str,
        version: &str,
        commit: &str,
        cef: Option<&SignedCefRuntimeBinding>,
        include_framework_symlink: bool,
        helpers: &[ApprovedHelper],
        extra: &[(&str, &[u8])],
    ) -> (Vec<u8>, String) {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            zip.add_directory(format!("{root}/"), dir_opts).unwrap();
            zip.add_directory(format!("{root}/Contents/"), dir_opts)
                .unwrap();
            zip.add_directory(format!("{root}/Contents/MacOS/"), dir_opts)
                .unwrap();
            zip.add_directory(format!("{root}/Contents/Resources/"), dir_opts)
                .unwrap();
            zip.start_file(format!("{root}/Contents/Info.plist"), file_opts)
                .unwrap();
            let identity = desktop_identity(root);
            let exe = identity.executable_name();
            zip.write_all(
                build_info_plist(identity.bundle_id(), version, commit, cef)
                    .replace("<string>conn</string>", &format!("<string>{exe}</string>"))
                    .as_bytes(),
            )
            .unwrap();
            zip.start_file(format!("{root}/Contents/Resources/Conn.icns"), file_opts)
                .unwrap();
            zip.write_all(b"icns-conn-fixture").unwrap();

            zip.start_file(format!("{root}/Contents/MacOS/{exe}"), exec_opts)
                .unwrap();
            zip.write_all(format!("#!/bin/sh\necho {commit}\n").as_bytes())
                .unwrap();

            for helper in helpers {
                let helper = identity.helper(*helper).unwrap();
                zip.start_file(format!("{root}/{}", helper.relative_path), exec_opts)
                    .unwrap();
                zip.write_all(format!("helper-{}-{commit}", helper.identifier).as_bytes())
                    .unwrap();
            }
            for &(rel, data) in extra {
                zip.start_file(format!("{root}/{rel}"), exec_opts).unwrap();
                zip.write_all(data).unwrap();
            }

            if include_framework_symlink {
                zip.add_directory(format!("{root}/Contents/Frameworks/"), dir_opts)
                    .unwrap();
                zip.add_directory(
                    format!("{root}/Contents/Frameworks/Sample.framework/"),
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    format!("{root}/Contents/Frameworks/Sample.framework/Versions/"),
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    format!("{root}/Contents/Frameworks/Sample.framework/Versions/A/"),
                    dir_opts,
                )
                .unwrap();
                zip.start_file(
                    format!("{root}/Contents/Frameworks/Sample.framework/Versions/A/Sample"),
                    exec_opts,
                )
                .unwrap();
                zip.write_all(b"sample-framework-binary").unwrap();
                zip.add_symlink(
                    format!("{root}/Contents/Frameworks/Sample.framework/Versions/Current"),
                    "A",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.add_symlink(
                    format!("{root}/Contents/Frameworks/Sample.framework/Sample"),
                    "Versions/Current/Sample",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }
            zip.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&bytes));
        (bytes, sha)
    }

    fn make_order(
        version: &str,
        commit: &str,
        archive_bytes: u64,
        archive_sha: &str,
        cef: Option<SignedCefRuntimeBinding>,
        path_suffix: &str,
    ) -> AppInstallOrder {
        AppInstallOrder {
            app: ApprovedMacApp::Commander.into(),
            source_commit: commit.into(),
            release_version: version.into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/{path_suffix}?X-Amz-Signature={PRESIGNED_SECRET}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: archive_sha.into(),
            expected_archive_bytes: archive_bytes,
            expected_bundle_id: "dev.hardimpact.conn".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: cef,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        }
    }

    /// Rewrites validated production HTTPS URLs onto a local `axum` test HTTP server so tests
    /// exercise the exact real `download_archive_streaming` + `orbit_http::hardened_client` path
    /// without relaxing `AppInstallOrder::validate()`.
    struct LocalHttpTestFetcher {
        base_url: String,
        requests: Arc<AtomicUsize>,
    }

    impl ArchiveFetcher for LocalHttpTestFetcher {
        fn fetch<'a>(
            &'a self,
            download_url: &'a str,
            dest: &'a Path,
            expected_bytes: u64,
            expected_sha256: &'a str,
            controls: &'a RunControls,
        ) -> FetchFuture<'a> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            let after_scheme = download_url
                .strip_prefix("https://")
                .expect("validated https url");
            let path_and_query = after_scheme
                .find('/')
                .map_or("/", |idx| &after_scheme[idx..]);
            let local_url = format!("{}{}", self.base_url, path_and_query);
            Box::pin(async move {
                download_archive_streaming(
                    &local_url,
                    download_url,
                    dest,
                    expected_bytes,
                    expected_sha256,
                    controls,
                )
                .await
            })
        }
    }

    /// Fetches like the fetcher it wraps, while the app under test is opened.
    struct OpensAppDuringFetch<'t>(&'t LocalHttpTestFetcher, Arc<FakeVerifier>);

    impl ArchiveFetcher for OpensAppDuringFetch<'_> {
        fn fetch<'a>(
            &'a self,
            download_url: &'a str,
            dest: &'a Path,
            expected_bytes: u64,
            expected_sha256: &'a str,
            controls: &'a RunControls,
        ) -> FetchFuture<'a> {
            self.1.running.store(true, Ordering::SeqCst);
            self.0.fetch(
                download_url,
                dest,
                expected_bytes,
                expected_sha256,
                controls,
            )
        }
    }

    #[derive(Clone)]
    struct FakeLaunchdJob {
        print_before: String,
        print_after: Option<String>,
        replacement_pid: Option<(u32, PathBuf)>,
    }

    struct FakeVerifier {
        fail_staged_verify: AtomicBool,
        fail_live_verify_after_swap: AtomicBool,
        live_app_path: PathBuf,
        running: AtomicBool,
        /// With `running`, the only process name that runs; any name when unset.
        running_only: Mutex<Option<&'static str>>,
        bad_team_id: AtomicBool,
        bundle_id_override: Mutex<Option<String>>,
        custom_identifiers: Mutex<BTreeMap<String, String>>,
        /// Bundles that report a foreign signing identity (an unrelated app at that path).
        foreign_paths: Mutex<Vec<PathBuf>>,
        /// Target file names whose `codesign_verify` fails (simulating unsigned nested binaries).
        fail_verify_names: Mutex<BTreeSet<String>>,
        /// Target file names whose `codesign_details` reports a foreign Team ID.
        bad_team_names: Mutex<BTreeSet<String>>,
        /// Specific full paths whose `codesign_details` reports a foreign Team ID.
        bad_team_paths: Mutex<Vec<PathBuf>>,
        verify_calls: Mutex<Vec<(PathBuf, bool)>>,
        launchd_jobs: Mutex<BTreeMap<String, FakeLaunchdJob>>,
        restarted_targets: Mutex<BTreeSet<String>>,
        kickstart_calls: Mutex<Vec<String>>,
        pid_paths: Mutex<BTreeMap<u32, PathBuf>>,
    }

    impl FakeVerifier {
        fn new(live_app_path: PathBuf) -> Self {
            Self {
                fail_staged_verify: AtomicBool::new(false),
                fail_live_verify_after_swap: AtomicBool::new(false),
                live_app_path,
                running: AtomicBool::new(false),
                running_only: Mutex::new(None),
                bad_team_id: AtomicBool::new(false),
                bundle_id_override: Mutex::new(None),
                custom_identifiers: Mutex::new(BTreeMap::new()),
                foreign_paths: Mutex::new(Vec::new()),
                fail_verify_names: Mutex::new(BTreeSet::new()),
                bad_team_names: Mutex::new(BTreeSet::new()),
                bad_team_paths: Mutex::new(Vec::new()),
                verify_calls: Mutex::new(Vec::new()),
                launchd_jobs: Mutex::new(BTreeMap::new()),
                restarted_targets: Mutex::new(BTreeSet::new()),
                kickstart_calls: Mutex::new(Vec::new()),
                pid_paths: Mutex::new(BTreeMap::new()),
            }
        }

        fn set_launchd_job(&self, target: impl Into<String>, job: FakeLaunchdJob) {
            let target = target.into();
            self.restarted_targets.lock().unwrap().remove(&target);
            self.launchd_jobs.lock().unwrap().insert(target, job);
        }
    }

    impl BundleVerifier for FakeVerifier {
        fn read_info_plist_xml(
            &self,
            app_path: &Path,
            _controls: &RunControls,
        ) -> Result<String, ActionError> {
            fs::read_to_string(app_path.join("Contents").join("Info.plist")).map_err(|_| {
                ActionError::coded(error_code::VERIFY_FAILED, "missing Info.plist in fake")
            })
        }

        fn codesign_verify(
            &self,
            target: &Path,
            deep: bool,
            _controls: &RunControls,
        ) -> Result<(), ActionError> {
            self.verify_calls
                .lock()
                .unwrap()
                .push((target.to_path_buf(), deep));
            if self.fail_staged_verify.load(Ordering::SeqCst) {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "codesign verify failed (injected)",
                ));
            }
            if let Some(name) = target.file_name().and_then(|n| n.to_str())
                && self.fail_verify_names.lock().unwrap().contains(name)
            {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("codesign verify failed for {name} (injected)"),
                ));
            }
            if target == self.live_app_path
                && self.fail_live_verify_after_swap.load(Ordering::SeqCst)
            {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "post-swap codesign verify failed (injected)",
                ));
            }
            Ok(())
        }

        fn codesign_details(
            &self,
            target: &Path,
            _controls: &RunControls,
        ) -> Result<String, ActionError> {
            let name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let override_id = self.bundle_id_override.lock().unwrap().clone();
            let custom_id = self.custom_identifiers.lock().unwrap().get(name).cloned();
            let desktop_root = target
                .ancestors()
                .filter_map(|path| path.file_name()?.to_str())
                .find(|root| ApprovedMacApp::Commander.bundle().accepts_bundle_name(root));
            let id_owned: String = if let Some(id) = custom_id {
                id
            } else if let Some(root) = desktop_root {
                let app_id = desktop_identity(root).bundle_id();
                if name == root {
                    override_id
                        .filter(|id| !id.ends_with(".cef-host"))
                        .unwrap_or_else(|| app_id.to_owned())
                } else if name.ends_with(" CEF Host.app") {
                    override_id
                        .filter(|id| id.ends_with(".cef-host"))
                        .unwrap_or_else(|| format!("{app_id}.cef-host"))
                } else {
                    format!("{app_id}.{}", name.strip_prefix("conn-").unwrap())
                }
            } else {
                match name {
                    "Factory Portal.app" => ApprovedHelper::FactoryPortal.identifier().to_owned(),
                    "Conn Server.app" => override_id
                        .unwrap_or_else(|| ApprovedMacApp::Station.bundle_id().to_owned()),
                    "Orbit.app" => {
                        override_id.unwrap_or_else(|| ApprovedMacApp::Orbit.bundle_id().to_owned())
                    }
                    _ => override_id
                        .unwrap_or_else(|| ApprovedMacApp::Commander.bundle_id().to_owned()),
                }
            };
            let id_owned = if self
                .foreign_paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == target)
            {
                "com.example.unrelated".to_owned()
            } else {
                id_owned
            };
            let mut details = valid_codesign_details(&id_owned);
            let name_bad_team = self.bad_team_names.lock().unwrap().contains(name);
            let path_bad_team = self
                .bad_team_paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == target);
            if self.bad_team_id.load(Ordering::SeqCst) || name_bad_team || path_bad_team {
                details = details.replace(TRUSTED_TEAM_ID, "BADTEAM999");
            }
            Ok(details)
        }

        fn is_app_running(&self, executable_names: &[String]) -> bool {
            self.running.load(Ordering::SeqCst)
                && self
                    .running_only
                    .lock()
                    .unwrap()
                    .is_none_or(|only| executable_names.iter().any(|name| name == only))
        }

        fn launchctl_print(
            &self,
            target: &str,
            _controls: &RunControls,
        ) -> Result<Option<String>, ActionError> {
            let jobs = self.launchd_jobs.lock().unwrap();
            let Some(job) = jobs.get(target) else {
                return Ok(None);
            };
            if self.restarted_targets.lock().unwrap().contains(target) {
                Ok(job.print_after.clone())
            } else {
                Ok(Some(job.print_before.clone()))
            }
        }

        fn launchctl_kickstart(
            &self,
            target: &str,
            _controls: &RunControls,
        ) -> Result<(), ActionError> {
            self.kickstart_calls.lock().unwrap().push(target.to_owned());
            self.restarted_targets
                .lock()
                .unwrap()
                .insert(target.to_owned());
            if let Some((pid, path)) = self
                .launchd_jobs
                .lock()
                .unwrap()
                .get(target)
                .and_then(|job| job.replacement_pid.clone())
            {
                self.pid_paths.lock().unwrap().insert(pid, path);
            }
            Ok(())
        }

        fn process_executable_path(&self, pid: u32) -> Option<PathBuf> {
            self.pid_paths.lock().unwrap().get(&pid).cloned()
        }
    }

    async fn spawn_archive_server(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    fn test_env(tmp: &tempfile::TempDir) -> InstallEnv {
        let apps_dir = tmp.path().join("Applications");
        fs::create_dir_all(&apps_dir).unwrap();
        let state_dir = tmp.path().join("state");
        // The policy loader rejects group-writable state even when the runner uses umask 0007.
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&state_dir)
            .unwrap();
        let user_home = tmp.path().join("home");
        fs::create_dir_all(&user_home).unwrap();
        // SAFETY: `geteuid` and `getegid` are always safe to call.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        InstallEnv {
            state_dir,
            system_applications_dir: apps_dir,
            user_home_dir: Some(user_home),
            primary_user_ids: Some((uid, gid)),
            trusted_team_ids_override: Some(vec![TRUSTED_TEAM_ID.to_owned()]),
            require_root_policy: false,
            rollback_on_other_mount: false,
        }
    }

    #[tokio::test]
    async fn full_install_preserves_framework_symlinks_and_short_circuits_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let cef = sample_cef_binding();
        let (zip_bytes, sha) = build_commander_zip("0.5.0", COMMIT_V1, Some(&cef), true);
        let zip_len = zip_bytes.len() as u64;
        let payload = Arc::new(zip_bytes);

        let router = Router::new().route(
            "/release.zip",
            get({
                let payload = Arc::clone(&payload);
                move || {
                    let body = (*payload).clone();
                    async move { (StatusCode::OK, body) }
                }
            }),
        );
        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::clone(&requests),
        };

        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        verifier.running.store(true, Ordering::SeqCst);

        // Seed an orphaned staging directory from a simulated prior crash; must be swept under lock.
        let orphan_dir = env.staging_root().join("stale-orphan-run");
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::write(orphan_dir.join("partial.zip"), b"stale").unwrap();

        let order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, Some(cef), "release.zip");
        let params = serde_json::to_value(&order).unwrap();

        // 1. Fresh install succeeds.
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &params,
            &RunControls::default(),
        )
        .await
        .expect("first install should succeed");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.source_commit, COMMIT_V1);
        assert_eq!(receipt.archive_sha256, sha);
        assert_eq!(receipt.previous_commit, None);
        assert!(receipt.running_relaunch_needed);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Verify bundle directories explicitly hold 0755 permissions (not weakened by umask).
        assert_eq!(
            fs::metadata(&live_app).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(live_app.join("Contents"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // Verify executable bit and legitimate internal relative .framework symlinks survived!
        let main_exec = live_app.join("Contents/MacOS/conn");
        assert_eq!(
            fs::metadata(&main_exec).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let current_link = live_app.join("Contents/Frameworks/Sample.framework/Versions/Current");
        assert!(
            fs::symlink_metadata(&current_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&current_link).unwrap(), PathBuf::from("A"));
        let fw_binary_link = live_app.join("Contents/Frameworks/Sample.framework/Sample");
        assert_eq!(
            fs::read(&fw_binary_link).unwrap(),
            b"sample-framework-binary"
        );

        // Staging dir must be empty (both current staging and prior orphan swept!).
        assert!(!orphan_dir.exists());
        assert_eq!(fs::read_dir(env.staging_root()).unwrap().count(), 0);

        // Receipt file persisted with 0600 permissions.
        let rec_path = env.receipt_path(ApprovedMacApp::Commander);
        assert_eq!(
            fs::metadata(&rec_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 2. Identical replay short-circuits with outcome = "unchanged" and ZERO HTTP requests!
        let out2 = run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
            .await
            .expect("idempotent replay should succeed");
        let receipt2: AppInstallReceipt = serde_json::from_value(out2).unwrap();
        assert_eq!(receipt2.outcome, AppInstallOutcome::Unchanged);
        assert_eq!(receipt2.previous_commit.as_deref(), Some(COMMIT_V1));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "unchanged replay must make zero HTTP requests"
        );

        server.abort();
    }

    #[tokio::test]
    async fn download_rejects_redirect_byte_cap_overrun_sha_mismatch_and_redacts_url() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let (zip_bytes, sha) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let zip_len = zip_bytes.len() as u64;
        let payload = Arc::new(zip_bytes);

        let router = Router::new()
            .route(
                "/redirect.zip",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "https://evil.example.com/payload.zip")],
                    )
                        .into_response()
                }),
            )
            .route(
                "/oversized.zip",
                get(|| async {
                    // Chunked stream without Content-Length exceeding expected_archive_bytes.
                    let stream = futures::stream::iter(vec![
                        Ok::<_, io::Error>(vec![b'A'; 1024]),
                        Ok::<_, io::Error>(vec![b'B'; 1024]),
                    ]);
                    axum::body::Body::from_stream(stream)
                }),
            )
            .route(
                "/corrupted.zip",
                get({
                    let payload = Arc::clone(&payload);
                    move || {
                        let mut bad = (*payload).clone();
                        bad[0] ^= 0xFF;
                        async move { (StatusCode::OK, bad) }
                    }
                }),
            );

        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher { base_url, requests };
        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app));

        // 1. Redirect refused & secret query param never leaked in error.
        let redirect_order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, None, "redirect.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&redirect_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("redirect must fail");
        assert_eq!(err.code(), error_code::DOWNLOAD_FAILED);
        assert!(
            !err.message().contains(PRESIGNED_SECRET),
            "error leaked presigned query secret: {}",
            err.message()
        );

        // 2. Chunked stream exceeding expected_archive_bytes aborts immediately.
        let over_order = make_order("0.5.0", COMMIT_V1, 512, &sha, None, "oversized.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&over_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("oversized stream must abort");
        assert_eq!(err.code(), error_code::DOWNLOAD_MISMATCH);
        assert!(!err.message().contains(PRESIGNED_SECRET));

        // 3. Exact byte length with tampered byte fails SHA-256 verification.
        let corrupt_order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, None, "corrupted.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&corrupt_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("SHA mismatch must fail");
        assert_eq!(err.code(), error_code::DOWNLOAD_MISMATCH);
        assert!(!err.message().contains(PRESIGNED_SECRET));

        // Staging dir cleaned up after every failure.
        assert_eq!(fs::read_dir(env.staging_root()).unwrap().count(), 0);
        server.abort();
    }

    #[test]
    fn hardened_zip_rejects_traversal_escaping_symlink_and_appledouble_entries() {
        type ZipBuilder = fn(&mut ZipWriter<Cursor<Vec<u8>>>);
        let cases: &[(&str, ZipBuilder)] = &[
            ("path_traversal", |zip| {
                zip.start_file(
                    "Conn.app/Contents/../../escape.txt",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"evil").unwrap();
            }),
            ("escaping_relative_symlink", |zip| {
                zip.add_symlink(
                    "Conn.app/Contents/evil_link",
                    "../../etc/passwd",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("absolute_symlink", |zip| {
                zip.add_symlink(
                    "Conn.app/Contents/abs_link",
                    "/etc/passwd",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("chained_escaping_symlink", |zip| {
                zip.add_symlink(
                    "Conn.app/Contents/link_a",
                    "sub/link_b",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.add_symlink(
                    "Conn.app/Contents/sub/link_b",
                    "../../../outside",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("chained_symlink_to_app_root", |zip| {
                // Each individual symlink stays lexically inside the bundle, but resolving
                // `link_a -> sub/link_b/..` follows `sub/link_b -> ..` (Contents) then `..` (app_root).
                zip.start_file("Conn.app/Contents/Info.plist", SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(b"<plist/>").unwrap();
                zip.start_file(
                    "Conn.app/Contents/MacOS/conn",
                    SimpleFileOptions::default().unix_permissions(0o755),
                )
                .unwrap();
                zip.write_all(b"bin").unwrap();
                zip.add_symlink(
                    "Conn.app/Contents/sub/link_b",
                    "..",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.add_symlink(
                    "Conn.app/Contents/link_a",
                    "sub/link_b/..",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("appledouble_macosx", |zip| {
                zip.start_file(
                    "__MACOSX/Conn.app/._Info.plist",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"junk").unwrap();
            }),
            ("unexpected_top_level", |zip| {
                zip.start_file(
                    "Other.app/Contents/Info.plist",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"other").unwrap();
            }),
        ];

        for (label, builder) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let zip_path = tmp.path().join("bad.zip");
            let cursor = Cursor::new(Vec::new());
            let mut zip = ZipWriter::new(cursor);
            builder(&mut zip);
            let bytes = zip.finish().unwrap().into_inner();
            fs::write(&zip_path, bytes).unwrap();

            let err = extract_hardened_app_zip(
                &zip_path,
                &tmp.path().join("out"),
                ApprovedMacApp::Commander,
                ApprovedMacApp::Commander.bundle_id(),
            )
            .expect_err(&format!("case {label} must be rejected"));
            assert_eq!(err.code(), error_code::ARCHIVE_INVALID, "case {label}");
        }
    }

    #[tokio::test]
    async fn signature_failure_leaves_destination_untouched_and_cleans_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let (zip_v1, sha_v1) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let (zip_v2, sha_v2) = build_commander_zip("0.6.0", COMMIT_V2, None, false);
        let p1 = Arc::new(zip_v1);
        let p2 = Arc::new(zip_v2);

        let router = Router::new()
            .route(
                "/v1.zip",
                get({
                    let p1 = Arc::clone(&p1);
                    move || {
                        let b = (*p1).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/v2.zip",
                get({
                    let p2 = Arc::clone(&p2);
                    move || {
                        let b = (*p2).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));

        // Install v1 cleanly.
        let order_v1 = make_order("0.5.0", COMMIT_V1, p1.len() as u64, &sha_v1, None, "v1.zip");
        run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("v1 install");

        // Now inject Team ID mismatch during v2 staged verification.
        verifier.bad_team_id.store(true, Ordering::SeqCst);
        let order_v2 = make_order("0.6.0", COMMIT_V2, p2.len() as u64, &sha_v2, None, "v2.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&order_v2).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("v2 with bad team id must fail");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // Live destination still holds v1 untouched, and staging is completely cleaned up!
        let live_exec = fs::read_to_string(live_app.join("Contents/MacOS/conn")).unwrap();
        assert!(live_exec.contains(COMMIT_V1), "v1 must stay untouched");
        assert_eq!(fs::read_dir(env.staging_root()).unwrap().count(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn post_swap_verify_failure_rolls_back_atomically_and_rollback_prunes_to_max_one() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let (zip_v1, sha_v1) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let (zip_v2, sha_v2) = build_commander_zip("0.6.0", COMMIT_V2, None, false);
        let (zip_v3, sha_v3) = build_commander_zip("0.7.0", COMMIT_V3, None, false);
        let p1 = Arc::new(zip_v1);
        let p2 = Arc::new(zip_v2);
        let p3 = Arc::new(zip_v3);

        let router = Router::new()
            .route(
                "/v1.zip",
                get({
                    let p = Arc::clone(&p1);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/v2.zip",
                get({
                    let p = Arc::clone(&p2);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/v3.zip",
                get({
                    let p = Arc::clone(&p3);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));

        // 1. Install v1 cleanly.
        let order_v1 = make_order("0.5.0", COMMIT_V1, p1.len() as u64, &sha_v1, None, "v1.zip");
        run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("v1 install");

        // 2. Fail post-swap verification on v2 -> automatic rollback restores v1 cleanly!
        verifier
            .fail_live_verify_after_swap
            .store(true, Ordering::SeqCst);
        let order_v2 = make_order("0.6.0", COMMIT_V2, p2.len() as u64, &sha_v2, None, "v2.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v2).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("post-swap verify failure must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(err.message().contains("automatic rollback"));
        let restored_exec = fs::read_to_string(live_app.join("Contents/MacOS/conn")).unwrap();
        assert!(
            restored_exec.contains(COMMIT_V1),
            "v1 must be atomically restored after post-swap verify failure"
        );
        // Persisted receipt must still reflect v1.
        let rec = read_installed_record(&env.receipt_path(ApprovedMacApp::Commander)).unwrap();
        assert_eq!(rec.source_commit, COMMIT_V1);

        // 3. Re-enable verification: install v2, then install v3 -> rollback dir retains AT MOST 1 copy (v2)!
        verifier
            .fail_live_verify_after_swap
            .store(false, Ordering::SeqCst);
        let out_v2: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order_v2).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("v2 install"),
        )
        .unwrap();
        assert_eq!(out_v2.previous_commit.as_deref(), Some(COMMIT_V1));

        // Sleep 2ms so rollback timestamped directory name for v3 strictly sorts after v2's rollback slot.
        tokio::time::sleep(Duration::from_millis(2)).await;

        let order_v3 = make_order("0.7.0", COMMIT_V3, p3.len() as u64, &sha_v3, None, "v3.zip");
        let out_v3: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier,
                &serde_json::to_value(&order_v3).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("v3 install"),
        )
        .unwrap();
        assert_eq!(out_v3.previous_commit.as_deref(), Some(COMMIT_V2));

        let rollback_root = env.rollback_app_root(ApprovedMacApp::Commander);
        let rollback_slots: Vec<PathBuf> = fs::read_dir(&rollback_root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            rollback_slots.len(),
            1,
            "rollback retention must keep at most 1 prior copy"
        );
        let retained_exec =
            fs::read_to_string(rollback_slots[0].join("Conn.app/Contents/MacOS/conn")).unwrap();
        assert!(
            retained_exec.contains(COMMIT_V2),
            "retained rollback copy must be immediately prior version v2"
        );

        server.abort();
    }

    #[tokio::test]
    async fn nested_cef_host_layout_installs_upgrades_from_legacy_rolls_back_and_rejects_mixed_or_incomplete()
     {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let root = ApprovedMacApp::Commander.app_name();
        let mixed: Vec<ApprovedHelper> = [
            COMMANDER_FLAT_CEF_HELPERS,
            &[
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
        ]
        .concat();
        let missing_host: Vec<ApprovedHelper> = COMMANDER_NESTED_CEF_HOST_HELPERS
            .iter()
            .copied()
            .filter(|helper| *helper != ApprovedHelper::ConnCefHost)
            .collect();
        let variants: Vec<(&str, &str, &str, &[ApprovedHelper])> = vec![
            ("legacy-v1", "0.5.0", COMMIT_V1, COMMANDER_FLAT_CEF_HELPERS),
            (
                "nested-v2",
                "0.6.0",
                COMMIT_V2,
                COMMANDER_NESTED_CEF_HOST_HELPERS,
            ),
            ("legacy-v3", "0.7.0", COMMIT_V3, COMMANDER_FLAT_CEF_HELPERS),
            ("mixed", "0.7.0", COMMIT_V3, &mixed),
            ("missing-host", "0.7.0", COMMIT_V3, &missing_host),
        ];
        let mut router = Router::new();
        let mut zips: HashMap<&str, (u64, String)> = HashMap::new();
        for (name, version, commit, helpers) in &variants {
            let (bytes, sha) =
                build_commander_zip_rooted(root, version, commit, None, false, helpers);
            zips.insert(name, (bytes.len() as u64, sha));
            let payload = Arc::new(bytes);
            router = router.route(
                &format!("/{name}.zip"),
                get(move || {
                    let b = (*payload).clone();
                    async move { (StatusCode::OK, b) }
                }),
            );
        }
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };
        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        let order_for = |name: &str, version: &str, commit: &str| {
            let (len, sha) = &zips[name];
            make_order(version, commit, *len, sha, None, &format!("{name}.zip"))
        };
        let install = |order: AppInstallOrder| {
            let verifier = verifier.clone();
            let env = &env;
            let fetcher = &fetcher;
            async move {
                run_with_deps(
                    env,
                    fetcher,
                    verifier,
                    &serde_json::to_value(&order).unwrap(),
                    &RunControls::default(),
                )
                .await
            }
        };
        let host_dir = live_app.join("Contents/Helpers/Conn CEF Host.app");

        // 1. Legacy flat-CEF layout installs unchanged.
        install(order_for("legacy-v1", "0.5.0", COMMIT_V1))
            .await
            .expect("legacy install");
        assert!(live_app.join("Contents/MacOS/conn-cef-renderer").is_file());
        assert!(!host_dir.exists());

        // 2. Upgrade to the nested CEF host layout; the host bundle is verified as a bundle and its
        // inner helpers as flat executables.
        verifier.verify_calls.lock().unwrap().clear();
        let out: AppInstallReceipt = serde_json::from_value(
            install(order_for("nested-v2", "0.6.0", COMMIT_V2))
                .await
                .expect("nested install"),
        )
        .unwrap();
        assert_eq!(out.previous_commit.as_deref(), Some(COMMIT_V1));
        assert!(host_dir.join("Contents/MacOS/conn-cef-host").is_file());
        assert!(host_dir.join("Contents/MacOS/conn-cef-renderer").is_file());
        assert!(!live_app.join("Contents/MacOS/conn-cef-helper").exists());
        {
            let calls = verifier.verify_calls.lock().unwrap();
            assert!(calls.iter().any(|(target, deep)| {
                *deep && target.ends_with("Contents/Helpers/Conn CEF Host.app")
            }));
            assert!(calls.iter().any(|(target, deep)| {
                !*deep
                    && target.ends_with(
                        "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-renderer",
                    )
            }));
        }

        // 3. A failed post-swap verify of a legacy build rolls back to the nested layout intact.
        verifier
            .fail_live_verify_after_swap
            .store(true, Ordering::SeqCst);
        let err = install(order_for("legacy-v3", "0.7.0", COMMIT_V3))
            .await
            .expect_err("post-swap verify failure must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(err.message().contains("automatic rollback"));
        verifier
            .fail_live_verify_after_swap
            .store(false, Ordering::SeqCst);
        assert!(host_dir.join("Contents/MacOS/conn-cef-host").is_file());
        assert!(
            fs::read_to_string(live_app.join("Contents/MacOS/conn"))
                .unwrap()
                .contains(COMMIT_V2)
        );

        // 4. Mixed and incomplete nested layouts are refused before the swap.
        for name in ["mixed", "missing-host"] {
            let err = install(order_for(name, "0.7.0", COMMIT_V3))
                .await
                .expect_err("malformed layout must be refused");
            assert!(
                err.message().contains("Contents/MacOS"),
                "{name}: unexpected error {err:?}"
            );
            assert!(
                fs::read_to_string(live_app.join("Contents/MacOS/conn"))
                    .unwrap()
                    .contains(COMMIT_V2),
                "{name}: live nested install must stay untouched"
            );
        }
        let rec = read_installed_record(&env.receipt_path(ApprovedMacApp::Commander)).unwrap();
        assert_eq!(rec.source_commit, COMMIT_V2);

        server.abort();
    }

    #[tokio::test]
    async fn optional_panel_service_installs_upgrades_rolls_back_and_rejects_empty_misplaced_or_mixed()
     {
        const COMMIT_V4: &str = "4444444444444444444444444444444444444444";
        const COMMIT_V5: &str = "5555555555555555555555555555555555555555";
        const PANEL: &str = "Contents/MacOS/conn-panel-service";
        const MISPLACED: &str =
            "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-panel-service";
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let root = ApprovedMacApp::Commander.app_name();
        let mixed: Vec<ApprovedHelper> = [
            COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
            &[
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
        ]
        .concat();
        let without_panel = |layout: &[ApprovedHelper]| -> Vec<ApprovedHelper> {
            layout
                .iter()
                .copied()
                .filter(|helper| *helper != ApprovedHelper::ConnPanelService)
                .collect()
        };
        let flat_no_panel = without_panel(COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS);
        let nested_no_panel = without_panel(COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS);
        let fake_panel: &[u8] = b"panel-service-binary";
        type Variant<'a> = (
            &'a str,
            &'a str,
            &'a str,
            &'a [ApprovedHelper],
            Vec<(&'a str, &'a [u8])>,
        );
        let variants: Vec<Variant<'_>> = vec![
            (
                "flat-v1",
                "0.5.0",
                COMMIT_V1,
                COMMANDER_FLAT_CEF_HELPERS,
                vec![],
            ),
            (
                "flat-panel-v2",
                "0.6.0",
                COMMIT_V2,
                COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                vec![],
            ),
            (
                "nested-panel-v3",
                "0.7.0",
                COMMIT_V3,
                COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
                vec![],
            ),
            (
                "nested-v4",
                "0.8.0",
                COMMIT_V4,
                COMMANDER_NESTED_CEF_HOST_HELPERS,
                vec![],
            ),
            (
                "flat-empty-panel",
                "0.9.0",
                COMMIT_V5,
                &flat_no_panel,
                vec![(PANEL, &[][..])],
            ),
            (
                "nested-empty-panel",
                "0.9.0",
                COMMIT_V5,
                &nested_no_panel,
                vec![(PANEL, &[][..])],
            ),
            (
                "nested-misplaced-panel",
                "0.9.0",
                COMMIT_V5,
                &nested_no_panel,
                vec![(MISPLACED, fake_panel)],
            ),
            (
                "nested-panel-and-misplaced",
                "0.9.0",
                COMMIT_V5,
                COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
                vec![(MISPLACED, fake_panel)],
            ),
            ("mixed-panel", "0.9.0", COMMIT_V5, &mixed, vec![]),
            (
                "flat-panel-extra",
                "0.9.0",
                COMMIT_V5,
                COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                vec![("Contents/MacOS/conn-unexpected", fake_panel)],
            ),
        ];
        let mut router = Router::new();
        let mut zips: HashMap<&str, (u64, String)> = HashMap::new();
        for (name, version, commit, helpers, extra) in &variants {
            let (bytes, sha) =
                build_commander_zip_with_extra(root, version, commit, None, false, helpers, extra);
            zips.insert(name, (bytes.len() as u64, sha));
            let payload = Arc::new(bytes);
            router = router.route(
                &format!("/{name}.zip"),
                get(move || {
                    let b = (*payload).clone();
                    async move { (StatusCode::OK, b) }
                }),
            );
        }
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };
        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        let order_for = |name: &str, version: &str, commit: &str| {
            let (len, sha) = &zips[name];
            make_order(version, commit, *len, sha, None, &format!("{name}.zip"))
        };
        let install = |order: AppInstallOrder| {
            let verifier = verifier.clone();
            let env = &env;
            let fetcher = &fetcher;
            async move {
                run_with_deps(
                    env,
                    fetcher,
                    verifier,
                    &serde_json::to_value(&order).unwrap(),
                    &RunControls::default(),
                )
                .await
            }
        };
        let host_dir = live_app.join("Contents/Helpers/Conn CEF Host.app");
        let live_panel = live_app.join(PANEL);
        let panel_verified = |verifier: &FakeVerifier| {
            verifier
                .verify_calls
                .lock()
                .unwrap()
                .iter()
                .any(|(target, deep)| !*deep && target.ends_with(PANEL))
        };
        let live_commit = || fs::read_to_string(live_app.join("Contents/MacOS/conn")).unwrap();

        // 1. An older flat bundle without conn-panel-service installs unchanged.
        install(order_for("flat-v1", "0.5.0", COMMIT_V1))
            .await
            .expect("flat install without panel service");
        assert!(!live_panel.exists());
        assert!(!panel_verified(&verifier));

        // 2. Upgrade to flat + conn-panel-service: the daemon is verified as a flat helper.
        verifier.verify_calls.lock().unwrap().clear();
        let out: AppInstallReceipt = serde_json::from_value(
            install(order_for("flat-panel-v2", "0.6.0", COMMIT_V2))
                .await
                .expect("flat install with panel service"),
        )
        .unwrap();
        assert_eq!(out.previous_commit.as_deref(), Some(COMMIT_V1));
        assert!(live_panel.is_file());
        assert!(!host_dir.exists());
        assert!(panel_verified(&verifier));

        // 3. Upgrade to nested + conn-panel-service.
        verifier.verify_calls.lock().unwrap().clear();
        let out: AppInstallReceipt = serde_json::from_value(
            install(order_for("nested-panel-v3", "0.7.0", COMMIT_V3))
                .await
                .expect("nested install with panel service"),
        )
        .unwrap();
        assert_eq!(out.previous_commit.as_deref(), Some(COMMIT_V2));
        assert!(live_panel.is_file());
        assert!(host_dir.join("Contents/MacOS/conn-cef-host").is_file());
        assert!(!host_dir.join("Contents/MacOS/conn-panel-service").exists());
        assert!(!live_app.join("Contents/MacOS/conn-cef-helper").exists());
        assert!(panel_verified(&verifier));

        // 4. A failed post-swap verify of a nested build without the panel service rolls back to
        // the nested + conn-panel-service install intact.
        verifier
            .fail_live_verify_after_swap
            .store(true, Ordering::SeqCst);
        let err = install(order_for("nested-v4", "0.8.0", COMMIT_V4))
            .await
            .expect_err("post-swap verify failure must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(err.message().contains("automatic rollback"));
        verifier
            .fail_live_verify_after_swap
            .store(false, Ordering::SeqCst);
        assert!(live_panel.is_file());
        assert!(host_dir.join("Contents/MacOS/conn-cef-host").is_file());
        assert!(live_commit().contains(COMMIT_V3));

        // 5. Upgrading to a nested build without conn-panel-service drops it cleanly.
        verifier.verify_calls.lock().unwrap().clear();
        install(order_for("nested-v4", "0.8.0", COMMIT_V4))
            .await
            .expect("nested install without panel service");
        assert!(!live_panel.exists());
        assert!(host_dir.join("Contents/MacOS/conn-cef-host").is_file());
        assert!(!panel_verified(&verifier));

        // 6. Empty, misplaced, mixed, or extra layouts are refused before the swap.
        for name in [
            "flat-empty-panel",
            "nested-empty-panel",
            "nested-misplaced-panel",
            "nested-panel-and-misplaced",
            "mixed-panel",
            "flat-panel-extra",
        ] {
            let err = install(order_for(name, "0.9.0", COMMIT_V5))
                .await
                .expect_err("malformed panel service layout must be refused");
            assert!(
                err.message().contains("Contents/MacOS")
                    || err.message().contains("conn-panel-service"),
                "{name}: unexpected error {err:?}"
            );
            assert!(
                live_commit().contains(COMMIT_V4),
                "{name}: live install must stay untouched"
            );
            assert!(
                !live_panel.exists(),
                "{name}: live install must stay untouched"
            );
        }
        let rec = read_installed_record(&env.receipt_path(ApprovedMacApp::Commander)).unwrap();
        assert_eq!(rec.source_commit, COMMIT_V4);

        server.abort();
    }

    #[tokio::test]
    async fn invalid_order_params_fail_validation_before_network_or_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: "http://127.0.0.1:1".into(),
            requests: Arc::clone(&requests),
        };
        let verifier = Arc::new(FakeVerifier::new(
            env.system_applications_dir.join("Conn.app"),
        ));

        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &json!({"app": "commander", "unknown_field": true}),
            &RunControls::default(),
        )
        .await
        .expect_err("invalid order must fail");
        assert_eq!(err.code(), error_code::VALIDATION_FAILED);
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        // Malformed JSON carrying a presigned URL in a wrong-typed field must never leak the query string!
        let leaked_input = json!({
            "app": "commander",
            "expected_archive_bytes": format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/app.zip?X-Amz-Signature={PRESIGNED_SECRET}"
            )
        });
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &leaked_input,
            &RunControls::default(),
        )
        .await
        .expect_err("malformed json must fail");
        assert_eq!(err.code(), error_code::VALIDATION_FAILED);
        assert!(
            !err.message().contains(PRESIGNED_SECRET),
            "serde error leaked presigned secret: {}",
            err.message()
        );
        assert!(!err.message().contains("X-Amz-Signature"));
    }

    #[test]
    fn sanitize_install_error_strips_query_params_from_embedded_urls() {
        let msg = format!(
            "failed fetching https://bucket.example.com/a.zip?X-Amz-Signature={PRESIGNED_SECRET}&X-Amz-Credential=foo and http://user:pw@mirror.example.com/b.zip?token=bar"
        );
        let urls_only = redact_urls_in_text(&msg);
        assert!(urls_only.contains("https://bucket.example.com/a.zip?<redacted>"));
        assert!(urls_only.contains("http://<redacted>@mirror.example.com/b.zip?<redacted>"));

        let raw = ActionError::coded(error_code::DOWNLOAD_FAILED, msg);
        let sanitized = sanitize_install_error(raw);
        assert!(!sanitized.message().contains(PRESIGNED_SECRET));
        assert!(!sanitized.message().contains("X-Amz-Signature"));
        assert!(!sanitized.message().contains("X-Amz-Credential"));
        assert!(!sanitized.message().contains("token=bar"));
        assert!(!sanitized.message().contains("user:pw"));
        assert!(
            sanitized
                .message()
                .contains("https://bucket.example.com/a.zip?<redacted>"),
            "unexpected sanitized message: {}",
            sanitized.message()
        );
        assert!(
            sanitized
                .message()
                .contains("mirror.example.com/b.zip?<redacted>"),
            "unexpected sanitized message: {}",
            sanitized.message()
        );
    }

    #[test]
    fn copy_dir_preserving_symlinks_handles_read_only_dirs_and_lchown_tree_does_not_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let ro_dir = src.join("readonly_dir");
        fs::create_dir_all(&ro_dir).unwrap();
        fs::write(ro_dir.join("data.txt"), b"hello").unwrap();
        symlink("data.txt", ro_dir.join("link.txt")).unwrap();
        // Make source subdir read-only (0o555) to verify copy creates writable first, then restores 0o555.
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let dst = tmp.path().join("dst");
        let copy_res = copy_dir_preserving_symlinks(&src, &dst);

        // Always restore write permissions before assertions/drop so tempdir cleanup succeeds.
        let dst_ro = dst.join("readonly_dir");
        let dst_ro_mode = fs::metadata(&dst_ro)
            .ok()
            .map(|m| m.permissions().mode() & 0o777);
        let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(&dst_ro, fs::Permissions::from_mode(0o755));

        copy_res.expect("copying a read-only 0555 directory must not fail with EACCES");
        assert_eq!(dst_ro_mode, Some(0o555));
        assert_eq!(fs::read(dst_ro.join("data.txt")).unwrap(), b"hello");
        assert!(
            fs::symlink_metadata(dst_ro.join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Verify lchown_tree succeeds on directories, regular files, and dangling symlinks (never follows links).
        symlink("nonexistent-target", dst.join("dangling_link")).unwrap();
        // SAFETY: `geteuid` and `getegid` are always safe to call.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        lchown_tree(&dst, uid, gid).expect("lchown_tree must succeed without following symlinks");
    }

    #[tokio::test]
    async fn user_applications_scope_creates_dir_and_rejects_mismatched_cef_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let cef = sample_cef_binding();
        let (zip_without_cef, sha_no_cef) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let (zip_with_cef, sha_with_cef) =
            build_commander_zip("0.5.0", COMMIT_V1, Some(&cef), false);
        let p_no_cef = Arc::new(zip_without_cef);
        let p_with_cef = Arc::new(zip_with_cef);

        let router = Router::new()
            .route(
                "/no-cef.zip",
                get({
                    let p = Arc::clone(&p_no_cef);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/with-cef.zip",
                get({
                    let p = Arc::clone(&p_with_cef);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let user_apps_app = env
            .user_home_dir
            .as_ref()
            .unwrap()
            .join("Applications/Conn.app");
        let verifier = Arc::new(FakeVerifier::new(user_apps_app.clone()));

        // Order expects CEF binding, archive lacks CEF plist keys -> VERIFY_FAILED.
        let mut bad_order = make_order(
            "0.5.0",
            COMMIT_V1,
            p_no_cef.len() as u64,
            &sha_no_cef,
            Some(cef.clone()),
            "no-cef.zip",
        );
        bad_order.install_scope = MacAppInstallScope::UserApplications;
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&bad_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("missing CEF plist keys must fail verification");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(!user_apps_app.exists());

        // Matching CEF binding succeeds and creates ~/Applications automatically with 0755 permissions.
        let mut ok_order = make_order(
            "0.5.0",
            COMMIT_V1,
            p_with_cef.len() as u64,
            &sha_with_cef,
            Some(cef),
            "with-cef.zip",
        );
        ok_order.install_scope = MacAppInstallScope::UserApplications;
        let receipt: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier,
                &serde_json::to_value(&ok_order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("user_applications install should succeed"),
        )
        .unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.install_path, user_apps_app.display().to_string());
        assert!(user_apps_app.is_dir());
        assert_eq!(
            fs::metadata(user_apps_app.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        server.abort();
    }

    #[tokio::test]
    async fn rejects_missing_or_mismatched_commander_icon_before_swap() {
        let build_variant = |icon_key: Option<&str>,
                             icon_bytes: Option<&[u8]>|
         -> (Vec<u8>, String) {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                let file_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o644);
                let exec_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o755);

                zip.add_directory("Conn.app/", dir_opts).unwrap();
                zip.add_directory("Conn.app/Contents/", dir_opts).unwrap();
                zip.add_directory("Conn.app/Contents/MacOS/", dir_opts)
                    .unwrap();
                zip.add_directory("Conn.app/Contents/Resources/", dir_opts)
                    .unwrap();

                let mut plist = build_info_plist("dev.hardimpact.conn", "0.5.0", COMMIT_V1, None);
                match icon_key {
                    Some(v) => {
                        plist = plist.replace(
                            "<key>CFBundleIconFile</key>\n  <string>Conn</string>",
                            &format!("<key>CFBundleIconFile</key>\n  <string>{v}</string>"),
                        );
                    }
                    None => {
                        plist = plist.replace(
                            "  <key>CFBundleIconFile</key>\n  <string>Conn</string>\n",
                            "",
                        );
                    }
                }
                zip.start_file("Conn.app/Contents/Info.plist", file_opts)
                    .unwrap();
                zip.write_all(plist.as_bytes()).unwrap();
                zip.start_file("Conn.app/Contents/MacOS/conn", exec_opts)
                    .unwrap();
                zip.write_all(b"#!/bin/sh\necho v1\n").unwrap();
                for helper in COMMANDER_FLAT_CEF_HELPERS {
                    zip.start_file(format!("Conn.app/{}", helper.relative_path()), exec_opts)
                        .unwrap();
                    zip.write_all(b"helper").unwrap();
                }
                if let Some(bytes) = icon_bytes {
                    zip.start_file("Conn.app/Contents/Resources/Conn.icns", file_opts)
                        .unwrap();
                    zip.write_all(bytes).unwrap();
                }
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        };

        let (missing_key_zip, missing_key_sha) = build_variant(None, Some(b"icns-data"));
        let (wrong_key_zip, wrong_key_sha) = build_variant(Some("AppIcon"), Some(b"icns-data"));
        let (missing_icns_zip, missing_icns_sha) = build_variant(Some("Conn"), None);
        let (empty_icns_zip, empty_icns_sha) = build_variant(Some("Conn"), Some(b""));
        let (suffix_ok_zip, suffix_ok_sha) = build_variant(Some("Conn.icns"), Some(b"icns-data"));

        let p_missing_key = Arc::new(missing_key_zip);
        let p_wrong_key = Arc::new(wrong_key_zip);
        let p_missing_icns = Arc::new(missing_icns_zip);
        let p_empty_icns = Arc::new(empty_icns_zip);
        let p_suffix_ok = Arc::new(suffix_ok_zip);

        let router = Router::new()
            .route(
                "/missing-key.zip",
                get({
                    let p = Arc::clone(&p_missing_key);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/wrong-key.zip",
                get({
                    let p = Arc::clone(&p_wrong_key);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/missing-icns.zip",
                get({
                    let p = Arc::clone(&p_missing_icns);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/empty-icns.zip",
                get({
                    let p = Arc::clone(&p_empty_icns);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/suffix-ok.zip",
                get({
                    let p = Arc::clone(&p_suffix_ok);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let dir = tempfile::tempdir().unwrap();
        let env = test_env(&dir);
        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));

        for (label, file, bytes, sha, expected_code) in [
            (
                "missing CFBundleIconFile",
                "missing-key.zip",
                p_missing_key.len() as u64,
                missing_key_sha,
                error_code::VERIFY_FAILED,
            ),
            (
                "wrong CFBundleIconFile",
                "wrong-key.zip",
                p_wrong_key.len() as u64,
                wrong_key_sha,
                error_code::VERIFY_FAILED,
            ),
            (
                "missing Conn.icns",
                "missing-icns.zip",
                p_missing_icns.len() as u64,
                missing_icns_sha,
                error_code::ARCHIVE_INVALID,
            ),
            (
                "empty Conn.icns",
                "empty-icns.zip",
                p_empty_icns.len() as u64,
                empty_icns_sha,
                error_code::ARCHIVE_INVALID,
            ),
        ] {
            let order = make_order("0.5.0", COMMIT_V1, bytes, &sha, None, file);
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err(label);
            assert_eq!(err.code(), expected_code, "{label}: {err}");
            assert!(!live_app.exists(), "{label} must not install");
        }

        // `CFBundleIconFile = Conn.icns` with non-empty `Contents/Resources/Conn.icns` installs cleanly.
        let ok_order = make_order(
            "0.5.0",
            COMMIT_V1,
            p_suffix_ok.len() as u64,
            &suffix_ok_sha,
            None,
            "suffix-ok.zip",
        );
        let receipt: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier,
                &serde_json::to_value(&ok_order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("Conn.icns suffix should install cleanly"),
        )
        .unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert!(live_app.join("Contents/Resources/Conn.icns").is_file());

        server.abort();
    }

    fn build_station_info_plist(
        bundle_id: &str,
        version: &str,
        commit: &str,
        icon_value: Option<&str>,
    ) -> String {
        let icon_block = match icon_value {
            Some(v) => format!("  <key>CFBundleIconFile</key>\n  <string>{v}</string>\n"),
            None => String::new(),
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleExecutable</key>
  <string>conn-server</string>
{icon_block}  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>ConnServerCommit</key>
  <string>{commit}</string>
  <key>LSUIElement</key>
  <true/>
</dict>
</plist>
"#
        )
    }

    fn build_station_zip(
        bundle_id: &str,
        version: &str,
        commit: &str,
        icon_plist: Option<&str>,
        icon_bytes: Option<&[u8]>,
        extra_macos_binary: Option<&str>,
    ) -> (Vec<u8>, String) {
        build_station_zip_with_portal(
            bundle_id,
            version,
            commit,
            icon_plist,
            icon_bytes,
            extra_macos_binary,
            false,
        )
    }

    fn build_station_zip_with_portal(
        bundle_id: &str,
        version: &str,
        commit: &str,
        icon_plist: Option<&str>,
        icon_bytes: Option<&[u8]>,
        extra_macos_binary: Option<&str>,
        include_portal: bool,
    ) -> (Vec<u8>, String) {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            zip.add_directory("Conn Server.app/", dir_opts).unwrap();
            zip.add_directory("Conn Server.app/Contents/", dir_opts)
                .unwrap();
            zip.add_directory("Conn Server.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.add_directory("Conn Server.app/Contents/Resources/", dir_opts)
                .unwrap();
            zip.add_directory("Conn Server.app/Contents/Resources/sdk-host/", dir_opts)
                .unwrap();

            zip.start_file("Conn Server.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(
                build_station_info_plist(bundle_id, version, commit, icon_plist).as_bytes(),
            )
            .unwrap();

            zip.start_file("Conn Server.app/Contents/MacOS/conn-server", exec_opts)
                .unwrap();
            zip.write_all(format!("#!/bin/sh\necho station-{commit}\n").as_bytes())
                .unwrap();

            if let Some(extra) = extra_macos_binary {
                zip.start_file(format!("Conn Server.app/Contents/MacOS/{extra}"), exec_opts)
                    .unwrap();
                zip.write_all(b"unexpected-binary").unwrap();
            }

            if let Some(bytes) = icon_bytes {
                zip.start_file("Conn Server.app/Contents/Resources/AppIcon.icns", file_opts)
                    .unwrap();
                zip.write_all(bytes).unwrap();
            }

            zip.start_file(
                "Conn Server.app/Contents/Resources/sdk-host/index.mjs",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"export const ok = true;\n").unwrap();

            if include_portal {
                zip.add_directory("Conn Server.app/Contents/Helpers/", dir_opts)
                    .unwrap();
                zip.add_directory(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Resources/",
                    dir_opts,
                )
                .unwrap();
                zip.start_file(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Info.plist",
                    file_opts,
                )
                .unwrap();
                zip.write_all(
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn-screen</string>
  <key>CFBundleExecutable</key><string>ConnScreen</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>"#
                    )
                    .as_bytes(),
                )
                .unwrap();
                zip.start_file(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
                    exec_opts,
                )
                .unwrap();
                zip.write_all(format!("#!/bin/sh\necho portal-{commit}\n").as_bytes())
                    .unwrap();
                zip.start_file(
                    "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Resources/com.nckrtl.conn-screen.plist",
                    file_opts,
                )
                .unwrap();
                zip.write_all(b"<plist><dict/></plist>\n").unwrap();
            }

            zip.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&bytes));
        (bytes, sha)
    }

    fn make_station_order(
        version: &str,
        commit: &str,
        archive_bytes: u64,
        archive_sha: &str,
        path_suffix: &str,
    ) -> AppInstallOrder {
        AppInstallOrder {
            app: ApprovedMacApp::Station.into(),
            source_commit: commit.into(),
            release_version: version.into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/{path_suffix}?X-Amz-Signature={PRESIGNED_SECRET}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: archive_sha.into(),
            expected_archive_bytes: archive_bytes,
            expected_bundle_id: "dev.hardimpact.conn.server".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: true,
        }
    }

    #[test]
    fn verifies_helper_free_conn_server_and_rejects_mixed_conn_host_signatures() {
        let controls = RunControls::default();
        for id in ["com.nckrtl.conn-server", "dev.hardimpact.conn.server"] {
            let tmp = tempfile::tempdir().unwrap();
            let (zip, sha) =
                build_station_zip(id, "1.0.0", COMMIT_V1, Some("AppIcon"), Some(b"icns"), None);
            let mut order =
                make_station_order("1.0.0", COMMIT_V1, zip.len() as u64, &sha, "server.zip");
            order.expected_bundle_id = id.into();
            let archive = tmp.path().join("server.zip");
            fs::write(&archive, zip).unwrap();
            let path = extract_hardened_app_zip(
                &archive,
                &tmp.path().join("stage"),
                order.app.clone(),
                id,
            )
            .unwrap();
            let verifier = FakeVerifier::new(path.clone());
            *verifier.bundle_id_override.lock().unwrap() = Some(id.into());
            let env = test_env(&tmp);
            let spec = resolve_install_spec(&env, &order).unwrap();
            verify_bundle_against_order(&path, &order, &spec, &verifier, &controls).unwrap();
            assert_eq!(verifier.verify_calls.lock().unwrap().len(), 1);
        }

        let tmp = tempfile::tempdir().unwrap();
        let (zip, sha) = build_commander_zip_rooted(
            "Conn.app",
            "1.0.0",
            COMMIT_V1,
            None,
            false,
            COMMANDER_NESTED_CEF_HOST_HELPERS,
        );
        let mut order = make_order("1.0.0", COMMIT_V1, zip.len() as u64, &sha, None, "conn.zip");
        order.expected_bundle_id = "dev.hardimpact.conn".into();
        let archive = tmp.path().join("conn.zip");
        fs::write(&archive, zip).unwrap();
        let path = extract_hardened_app_zip(
            &archive,
            &tmp.path().join("stage"),
            order.app.clone(),
            &order.expected_bundle_id,
        )
        .unwrap();
        assert!(path.ends_with("Conn.app"));
        let verifier = FakeVerifier::new(path.clone());
        let env = test_env(&tmp);
        let spec = resolve_install_spec(&env, &order).unwrap();
        verify_bundle_against_order(&path, &order, &spec, &verifier, &controls).unwrap();
        *verifier.bundle_id_override.lock().unwrap() = Some("com.nckrtl.conn.cef-host".into());
        assert!(verify_bundle_against_order(&path, &order, &spec, &verifier, &controls).is_err());
    }

    fn fake_launchctl_print(target: &str, state: &str, pid: Option<u32>, program: &Path) -> String {
        let pid_line = pid.map_or_else(String::new, |p| format!("\tpid = {p}\n"));
        format!(
            "{target} = {{\n\
             \tstate = {state}\n\
             \tprogram = {}\n\
             {pid_line}\
             \t\tstate = active\n\
             }}\n",
            program.display(),
        )
    }

    async fn spawn_station_archives(
        specs: &[(&str, &str, &str)],
    ) -> (
        LocalHttpTestFetcher,
        tokio::task::JoinHandle<()>,
        Vec<AppInstallOrder>,
    ) {
        let mut router = Router::new();
        let mut orders = Vec::with_capacity(specs.len());
        for &(version, commit, path) in specs {
            let (zip, sha) = build_station_zip(
                "dev.hardimpact.conn.server",
                version,
                commit,
                Some("AppIcon"),
                Some(format!("icns-{version}").as_bytes()),
                None,
            );
            let len = zip.len() as u64;
            let payload = Arc::new(zip);
            router = router.route(
                &format!("/{path}"),
                get({
                    let p = Arc::clone(&payload);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
            orders.push(make_station_order(version, commit, len, &sha, path));
        }
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };
        (fetcher, server, orders)
    }

    #[tokio::test]
    async fn station_valid_bundle_installs_short_circuits_and_upgrades_with_rollback() {
        // Upgrade from a signed release with the earlier bundle ID and the retired helper to a
        // helper-free Station with the current ID.
        let (v1_zip, v1_sha) = build_station_zip_with_portal(
            "com.nckrtl.conn-server",
            "0.8.1",
            COMMIT_V1,
            Some("AppIcon"),
            Some(b"icns-station-v1"),
            None,
            true,
        );
        let (v2_zip, v2_sha) = build_station_zip(
            "dev.hardimpact.conn.server",
            "0.8.2",
            COMMIT_V2,
            Some("AppIcon.icns"),
            Some(b"icns-station-v2"),
            None,
        );
        let p_v1 = Arc::new(v1_zip);
        let p_v2 = Arc::new(v2_zip);

        let router = Router::new()
            .route(
                "/station-v1.zip",
                get({
                    let p = Arc::clone(&p_v1);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/station-v2.zip",
                get({
                    let p = Arc::clone(&p_v2);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::clone(&requests),
        };

        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let uid = env.primary_user_uid().unwrap();
        let live_app = env.system_applications_dir.join("Conn Server.app");
        let live_exec_path = live_app.join("Contents/MacOS/conn-server");
        let target = format!("gui/{uid}/com.nckrtl.conn-server");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        verifier.running.store(true, Ordering::SeqCst);
        verifier.set_launchd_job(
            &target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(&target, "running", Some(1001), &live_exec_path),
                print_after: Some(fake_launchctl_print(
                    &target,
                    "running",
                    Some(1002),
                    &live_exec_path,
                )),
                replacement_pid: Some((1002, live_exec_path.clone())),
            },
        );

        // A running legacy job must be left alone even when the bundle contains its binary.
        let retired_target = format!("gui/{uid}/com.nckrtl.conn-screen");
        let retired_exec = live_app.join(ApprovedHelper::FactoryPortal.relative_path());
        verifier.set_launchd_job(
            &retired_target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(
                    &retired_target,
                    "running",
                    Some(5001),
                    &retired_exec,
                ),
                print_after: None,
                replacement_pid: None,
            },
        );

        // Initial install of Conn Server.app v1 with restart_if_running = true kickstarts the
        // loaded running LaunchAgent onto the new bundle and clears running_relaunch_needed.
        let mut order_v1 = make_station_order(
            "0.8.1",
            COMMIT_V1,
            p_v1.len() as u64,
            &v1_sha,
            "station-v1.zip",
        );
        order_v1.expected_bundle_id = "com.nckrtl.conn-server".into();
        *verifier.bundle_id_override.lock().unwrap() = Some(order_v1.expected_bundle_id.clone());
        let receipt_v1: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order_v1).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("station v1 install should succeed"),
        )
        .unwrap();
        assert_eq!(receipt_v1.app, ApprovedMacApp::Station);
        assert_eq!(receipt_v1.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt_v1.install_path, live_app.display().to_string());
        assert!(receipt_v1.previous_commit.is_none());
        assert!(!receipt_v1.running_relaunch_needed);
        assert_eq!(
            *verifier.kickstart_calls.lock().unwrap(),
            vec![target.clone()]
        );
        assert!(live_app.join("Contents/MacOS/conn-server").is_file());
        assert!(live_app.join("Contents/Resources/AppIcon.icns").is_file());
        assert!(
            live_app
                .join("Contents/Resources/sdk-host/index.mjs")
                .is_file()
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Re-running identical order short-circuits with zero extra HTTP fetches.
        let receipt_same: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order_v1).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("station idempotent re-run"),
        )
        .unwrap();
        assert_eq!(receipt_same.outcome, AppInstallOutcome::Unchanged);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Upgrading to v2 (with CFBundleIconFile = AppIcon.icns) swaps atomically, kickstarts the
        // LaunchAgent onto PID 1003, and retains v1 rollback copy.
        verifier.set_launchd_job(
            &target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(&target, "running", Some(1002), &live_exec_path),
                print_after: Some(fake_launchctl_print(
                    &target,
                    "running",
                    Some(1003),
                    &live_exec_path,
                )),
                replacement_pid: Some((1003, live_exec_path.clone())),
            },
        );
        *verifier.bundle_id_override.lock().unwrap() = None;
        let order_v2 = make_station_order(
            "0.8.2",
            COMMIT_V2,
            p_v2.len() as u64,
            &v2_sha,
            "station-v2.zip",
        );
        let receipt_v2: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order_v2).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("station v2 upgrade"),
        )
        .unwrap();
        assert_eq!(receipt_v2.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt_v2.previous_commit.as_deref(), Some(COMMIT_V1));
        assert!(!receipt_v2.running_relaunch_needed);
        assert_eq!(verifier.kickstart_calls.lock().unwrap().len(), 2);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let live_exec = fs::read_to_string(live_app.join("Contents/MacOS/conn-server")).unwrap();
        assert!(live_exec.contains(COMMIT_V2));
        assert!(!live_app.join("Contents/Helpers").exists());

        let rollback_root = env.rollback_app_root(ApprovedMacApp::Station);
        let rollback_slots: Vec<PathBuf> = fs::read_dir(&rollback_root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(rollback_slots.len(), 1);
        let prev_exec = fs::read_to_string(
            rollback_slots[0].join("Conn Server.app/Contents/MacOS/conn-server"),
        )
        .unwrap();
        assert!(prev_exec.contains(COMMIT_V1));

        let previous = rollback_slots[0].join("Conn Server.app");
        assert!(
            previous
                .join(ApprovedHelper::FactoryPortal.relative_path())
                .is_file()
        );
        *verifier.bundle_id_override.lock().unwrap() = Some(order_v1.expected_bundle_id.clone());
        let spec = resolve_install_spec(&env, &order_v1).unwrap();
        verify_bundle_against_order(
            &previous,
            &order_v1,
            &spec,
            verifier.as_ref(),
            &RunControls::default(),
        )
        .expect("legacy rollback copy still verifies");
        assert_eq!(
            *verifier.kickstart_calls.lock().unwrap(),
            [target.clone(), target]
        );

        server.abort();
    }

    #[tokio::test]
    async fn station_restart_requested_and_done_kickstarts_running_job() {
        for label in [
            "dev.hardimpact.conn.server",
            "com.nckrtl.conn-server",
            "com.t3tools.t3code.service",
        ] {
            let (fetcher, server, orders) =
                spawn_station_archives(&[("0.8.1", COMMIT_V1, "v1.zip")]).await;
            let tmp = tempfile::tempdir().unwrap();
            let env = test_env(&tmp);
            let uid = env.primary_user_uid().unwrap();
            let live_app = env.system_applications_dir.join("Conn Server.app");
            let live_exec = live_app.join("Contents/MacOS/conn-server");
            let target = format!("gui/{uid}/{label}");

            let verifier = Arc::new(FakeVerifier::new(live_app));
            verifier.running.store(true, Ordering::SeqCst);
            verifier.set_launchd_job(
                &target,
                FakeLaunchdJob {
                    print_before: fake_launchctl_print(&target, "running", Some(2001), &live_exec),
                    print_after: Some(fake_launchctl_print(
                        &target,
                        "running",
                        Some(2002),
                        &live_exec,
                    )),
                    replacement_pid: Some((2002, live_exec)),
                },
            );

            let receipt: AppInstallReceipt = serde_json::from_value(
                run_with_deps(
                    &env,
                    &fetcher,
                    verifier.clone(),
                    &serde_json::to_value(&orders[0]).unwrap(),
                    &RunControls::default(),
                )
                .await
                .expect("restart requested and done should succeed"),
            )
            .unwrap();
            assert!(!receipt.running_relaunch_needed);
            assert_eq!(*verifier.kickstart_calls.lock().unwrap(), vec![target]);

            server.abort();
        }
    }

    #[tokio::test]
    async fn station_restart_leaves_unloaded_stopped_or_foreign_jobs_alone() {
        let (fetcher, server, orders) = spawn_station_archives(&[
            ("0.8.1", COMMIT_V1, "v1.zip"),
            ("0.8.2", COMMIT_V2, "v2.zip"),
            ("0.8.3", COMMIT_V3, "v3.zip"),
        ])
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let uid = env.primary_user_uid().unwrap();
        let live_app = env.system_applications_dir.join("Conn Server.app");
        let live_exec = live_app.join("Contents/MacOS/conn-server");
        let target = format!("gui/{uid}/com.nckrtl.conn-server");
        let verifier = Arc::new(FakeVerifier::new(live_app));

        // 1. No launchd job loaded: installs cleanly without kickstarting.
        let r1: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&orders[0]).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("install with no loaded launchd job should succeed"),
        )
        .unwrap();
        assert!(!r1.running_relaunch_needed);
        assert!(verifier.kickstart_calls.lock().unwrap().is_empty());

        // 2. Loaded job pointing into the bundle, but NOT running (no PID): left alone.
        verifier.set_launchd_job(
            &target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(&target, "not running", None, &live_exec),
                print_after: None,
                replacement_pid: None,
            },
        );
        let r2: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&orders[1]).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("install with stopped launchd job should leave it alone"),
        )
        .unwrap();
        assert!(!r2.running_relaunch_needed);
        assert!(verifier.kickstart_calls.lock().unwrap().is_empty());

        // 3. Running job whose program points OUTSIDE the destination bundle: left alone.
        verifier.set_launchd_job(
            &target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(
                    &target,
                    "running",
                    Some(3001),
                    Path::new("/usr/local/bin/conn-server"),
                ),
                print_after: None,
                replacement_pid: None,
            },
        );
        run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&orders[2]).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("install with job pointing outside destination bundle should leave it alone");
        assert!(verifier.kickstart_calls.lock().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn station_restart_fails_without_pruning_rollback_when_replacement_never_comes_up() {
        let (fetcher, server, orders) = spawn_station_archives(&[
            ("0.8.1", COMMIT_V1, "v1.zip"),
            ("0.8.2", COMMIT_V2, "v2.zip"),
            ("0.8.3", COMMIT_V3, "v3.zip"),
        ])
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let uid = env.primary_user_uid().unwrap();
        let live_app = env.system_applications_dir.join("Conn Server.app");
        let live_exec = live_app.join("Contents/MacOS/conn-server");
        let target = format!("gui/{uid}/com.t3tools.t3code.service");
        let verifier = Arc::new(FakeVerifier::new(live_app));

        // Seed v1 then upgrade to v2 (no job loaded yet) so 1 rollback copy (v1) exists on disk.
        for order in &orders[..2] {
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("seed install");
        }
        let rollback_root = env.rollback_app_root(ApprovedMacApp::Station);
        assert_eq!(fs::read_dir(&rollback_root).unwrap().count(), 1);

        // Upgrade to v3 while running, but replacement never comes up (`not running`).
        verifier.set_launchd_job(
            &target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(&target, "running", Some(4001), &live_exec),
                print_after: Some(fake_launchctl_print(
                    &target,
                    "not running",
                    None,
                    &live_exec,
                )),
                replacement_pid: None,
            },
        );
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&orders[2]).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("install must fail when replacement never comes up");
        assert_eq!(err.code(), error_code::SWAP_FAILED);
        assert_eq!(
            *verifier.kickstart_calls.lock().unwrap(),
            vec![target.clone()]
        );

        // Older rollback copies MUST NOT be pruned on handover failure (both v1 and v2 stay),
        // and persisted local receipt must still record v2.
        assert_eq!(
            fs::read_dir(&rollback_root).unwrap().count(),
            2,
            "older rollback copy must not be pruned when restart handover fails"
        );
        let persisted = read_installed_record(&env.receipt_path(ApprovedMacApp::Station))
            .expect("v2 receipt remains");
        assert_eq!(persisted.source_commit, COMMIT_V2);

        // Replacement PID still pointing at a rollback copy's inode must also fail handover.
        let stale_rollback_exec = fs::read_dir(&rollback_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("Conn Server.app/Contents/MacOS/conn-server");
        verifier.set_launchd_job(
            &target,
            FakeLaunchdJob {
                print_before: fake_launchctl_print(&target, "running", Some(4001), &live_exec),
                print_after: Some(fake_launchctl_print(
                    &target,
                    "running",
                    Some(4002),
                    &live_exec,
                )),
                replacement_pid: Some((4002, stale_rollback_exec)),
            },
        );
        let stale_err = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&orders[2]).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("replacement still executing from rollback copy must fail handover");
        assert_eq!(stale_err.code(), error_code::SWAP_FAILED);

        server.abort();
    }

    #[tokio::test]
    async fn station_rejects_missing_icon_wrong_bundle_id_extra_helper_and_cef_runtime() {
        let (missing_icns, sha_missing_icns) = build_station_zip(
            "dev.hardimpact.conn.server",
            "0.8.1",
            COMMIT_V1,
            Some("AppIcon"),
            None,
            None,
        );
        let (empty_icns, sha_empty_icns) = build_station_zip(
            "dev.hardimpact.conn.server",
            "0.8.1",
            COMMIT_V1,
            Some("AppIcon"),
            Some(b""),
            None,
        );
        let (wrong_icon_key, sha_wrong_icon_key) = build_station_zip(
            "dev.hardimpact.conn.server",
            "0.8.1",
            COMMIT_V1,
            Some("Conn"),
            Some(b"icns-station"),
            None,
        );
        let (wrong_bundle_plist, sha_wrong_bundle_plist) = build_station_zip(
            "dev.hardimpact.conn",
            "0.8.1",
            COMMIT_V1,
            Some("AppIcon"),
            Some(b"icns-station"),
            None,
        );
        let (extra_helper_zip, sha_extra_helper) = build_station_zip(
            "dev.hardimpact.conn.server",
            "0.8.1",
            COMMIT_V1,
            Some("AppIcon"),
            Some(b"icns-station"),
            Some("conn-cef-helper"),
        );
        let (valid_zip, sha_valid) = build_station_zip(
            "dev.hardimpact.conn.server",
            "0.8.1",
            COMMIT_V1,
            Some("AppIcon"),
            Some(b"icns-station"),
            None,
        );

        let p_missing_icns = Arc::new(missing_icns);
        let p_empty_icns = Arc::new(empty_icns);
        let p_wrong_icon_key = Arc::new(wrong_icon_key);
        let p_wrong_bundle = Arc::new(wrong_bundle_plist);
        let p_extra_helper = Arc::new(extra_helper_zip);
        let p_valid = Arc::new(valid_zip);

        let router = Router::new()
            .route(
                "/missing-icns.zip",
                get({
                    let p = Arc::clone(&p_missing_icns);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/empty-icns.zip",
                get({
                    let p = Arc::clone(&p_empty_icns);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/wrong-icon-key.zip",
                get({
                    let p = Arc::clone(&p_wrong_icon_key);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/wrong-bundle.zip",
                get({
                    let p = Arc::clone(&p_wrong_bundle);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/extra-helper.zip",
                get({
                    let p = Arc::clone(&p_extra_helper);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/valid.zip",
                get({
                    let p = Arc::clone(&p_valid);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::clone(&requests),
        };

        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let live_app = env.system_applications_dir.join("Conn Server.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));

        // 1. Unexpected expected_cef_runtime rejected BEFORE any network or disk access.
        let mut cef_order = make_station_order(
            "0.8.1",
            COMMIT_V1,
            p_valid.len() as u64,
            &sha_valid,
            "valid.zip",
        );
        cef_order.expected_cef_runtime = Some(sample_cef_binding());
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&cef_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("Station order with expected_cef_runtime must fail validation");
        assert_eq!(err.code(), error_code::VALIDATION_FAILED);
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        // 2. Archive & bundle verification failures never install anything.
        for (label, file, len, sha, expected_code) in [
            (
                "missing AppIcon.icns",
                "missing-icns.zip",
                p_missing_icns.len() as u64,
                sha_missing_icns,
                error_code::ARCHIVE_INVALID,
            ),
            (
                "empty AppIcon.icns",
                "empty-icns.zip",
                p_empty_icns.len() as u64,
                sha_empty_icns,
                error_code::ARCHIVE_INVALID,
            ),
            (
                "wrong CFBundleIconFile",
                "wrong-icon-key.zip",
                p_wrong_icon_key.len() as u64,
                sha_wrong_icon_key,
                error_code::VERIFY_FAILED,
            ),
            (
                "wrong CFBundleIdentifier in Info.plist",
                "wrong-bundle.zip",
                p_wrong_bundle.len() as u64,
                sha_wrong_bundle_plist,
                error_code::VERIFY_FAILED,
            ),
            (
                "unexpected binary in Contents/MacOS",
                "extra-helper.zip",
                p_extra_helper.len() as u64,
                sha_extra_helper,
                error_code::VERIFY_FAILED,
            ),
        ] {
            let order = make_station_order("0.8.1", COMMIT_V1, len, &sha, file);
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err(label);
            assert_eq!(err.code(), expected_code, "{label}: {err}");
            assert!(!live_app.exists(), "{label} must not install");
        }

        // 3. Wrong signed CodeDirectory Identifier rejected even when Info.plist matches.
        *verifier.bundle_id_override.lock().unwrap() = Some("dev.hardimpact.conn".to_owned());
        let order = make_station_order(
            "0.8.1",
            COMMIT_V1,
            p_valid.len() as u64,
            &sha_valid,
            "valid.zip",
        );
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("wrong signed bundle ID must fail verification");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(!live_app.exists());

        server.abort();
    }

    #[test]
    fn remote_control_install_verifies_team_bundle_and_nested_helper_without_policy_files() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let app = ApprovedMacApp::RemoteControl;
        let helper = ApprovedHelper::RemoteControlHelper;
        let mut order =
            make_orbit_order("1.0", COMMIT_V1, 123, &"a".repeat(64), "remote-control.zip");
        order.app = app.into();
        order.expected_bundle_id = app.bundle_id().into();
        order.validate().unwrap();
        let spec = resolve_install_spec(&env, &order).unwrap();
        assert!(spec.icon_relative_path().is_none());
        let root = tmp.path().join(app.app_name());
        let nested = root.join(helper.nested_bundle_path().unwrap());
        for exe in [app.main_executable_path(), helper.relative_path()] {
            let path = root.join(exe);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"executable").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let info = r#"<plist version="1.0"><dict>
            <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit.remote-control</string>
            <key>CFBundleExecutable</key><string>orbit-remote-control</string>
            <key>CFBundleShortVersionString</key><string>1.0</string>
        </dict></plist>"#;
        fs::write(root.join("Contents/Info.plist"), info).unwrap();
        let verifier = FakeVerifier::new(root.clone());
        for (bundle, id, xml) in [
            (
                &root,
                app.bundle_id(),
                include_str!(
                    "../../../../apps/remote-control/resources/dev.hardimpact.orbit.remote-control.plist"
                ),
            ),
            (
                &nested,
                helper.identifier(),
                include_str!(
                    "../../../../apps/remote-control/macos/Resources/dev.hardimpact.orbit.remote-control.helper.plist"
                ),
            ),
        ] {
            let resources = bundle.join("Contents/Resources");
            fs::create_dir_all(&resources).unwrap();
            fs::write(resources.join(format!("{id}.plist")), xml).unwrap();
            verifier.custom_identifiers.lock().unwrap().insert(
                bundle.file_name().unwrap().to_str().unwrap().into(),
                id.into(),
            );
        }
        let verify = || {
            verify_bundle_against_order(&root, &order, &spec, &verifier, &RunControls::default())
        };
        verify().unwrap();
        assert_eq!(
            *verifier.verify_calls.lock().unwrap(),
            [(root.clone(), true), (nested.clone(), true)]
        );
        verifier.bad_team_id.store(true, Ordering::SeqCst);
        assert!(verify().is_err());
        verifier.bad_team_id.store(false, Ordering::SeqCst);
        verifier.foreign_paths.lock().unwrap().push(nested);
        assert!(verify().is_err());
        order.expected_bundle_id = ApprovedMacApp::Orbit.bundle_id().into();
        assert!(order.validate().is_err());
    }

    fn build_orbit_info_plist(
        bundle_id: &str,
        version: &str,
        commit: &str,
        icon_plist: Option<&str>,
    ) -> String {
        let icon_block = icon_plist.map_or_else(String::new, |icon| {
            format!("  <key>CFBundleIconFile</key>\n  <string>{icon}</string>\n")
        });
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleName</key>
  <string>Orbit</string>
  <key>CFBundleDisplayName</key>
  <string>Orbit</string>
  <key>CFBundleExecutable</key>
  <string>OrbitApp</string>
{icon_block}  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>CFBundleVersion</key>
  <string>{version}</string>
  <key>OrbitAppCommit</key>
  <string>{commit}</string>
  <key>LSUIElement</key>
  <true/>
  <key>LSMultipleInstancesProhibited</key>
  <true/>
</dict>
</plist>
"#
        )
    }

    fn build_orbit_zip(
        bundle_id: &str,
        version: &str,
        commit: &str,
        icon_plist: Option<&str>,
        icon_bytes: Option<&[u8]>,
    ) -> (Vec<u8>, String) {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            zip.add_directory("Orbit.app/", dir_opts).unwrap();
            zip.add_directory("Orbit.app/Contents/", dir_opts).unwrap();
            zip.add_directory("Orbit.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.add_directory("Orbit.app/Contents/Resources/", dir_opts)
                .unwrap();

            zip.start_file("Orbit.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(
                build_orbit_info_plist(bundle_id, version, commit, icon_plist).as_bytes(),
            )
            .unwrap();

            zip.start_file("Orbit.app/Contents/MacOS/OrbitApp", exec_opts)
                .unwrap();
            zip.write_all(format!("#!/bin/sh\necho orbit-{commit}\n").as_bytes())
                .unwrap();

            if let Some(bytes) = icon_bytes {
                zip.start_file("Orbit.app/Contents/Resources/Orbit.icns", file_opts)
                    .unwrap();
                zip.write_all(bytes).unwrap();
            }

            zip.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&bytes));
        (bytes, sha)
    }

    fn make_orbit_order(
        version: &str,
        commit: &str,
        archive_bytes: u64,
        archive_sha: &str,
        path_suffix: &str,
    ) -> AppInstallOrder {
        AppInstallOrder {
            app: ApprovedMacApp::Orbit.into(),
            source_commit: commit.into(),
            release_version: version.into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/{path_suffix}?X-Amz-Signature={PRESIGNED_SECRET}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: archive_sha.into(),
            expected_archive_bytes: archive_bytes,
            expected_bundle_id: "dev.hardimpact.orbit".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        }
    }

    #[tokio::test]
    async fn orbit_valid_bundle_installs_swaps_with_rollback_and_reports_running_relaunch() {
        let (v1_zip, v1_sha) = build_orbit_zip(
            "dev.hardimpact.orbit",
            "0.1.0",
            COMMIT_V1,
            Some("Orbit"),
            Some(b"icns-orbit-v1"),
        );
        let (v2_zip, v2_sha) = build_orbit_zip(
            "dev.hardimpact.orbit",
            "0.1.1",
            COMMIT_V2,
            Some("Orbit.icns"),
            Some(b"icns-orbit-v2"),
        );

        let p_v1 = Arc::new(v1_zip);
        let p_v2 = Arc::new(v2_zip);
        let router = Router::new()
            .route(
                "/orbit-v1.zip",
                get({
                    let p = Arc::clone(&p_v1);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/orbit-v2.zip",
                get({
                    let p = Arc::clone(&p_v2);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::clone(&requests),
        };

        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let live_app = env.system_applications_dir.join("Orbit.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        verifier.running.store(true, Ordering::SeqCst);

        // 1. Fresh install of Orbit.app (v1) reports running_relaunch_needed (pgrep -x OrbitApp).
        assert_eq!(ApprovedMacApp::Orbit.executable_name(), "OrbitApp");
        let order_v1 = make_orbit_order(
            "0.1.0",
            COMMIT_V1,
            p_v1.len() as u64,
            &v1_sha,
            "orbit-v1.zip",
        );
        let out_v1 = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("Orbit v1 install must succeed");
        let receipt_v1: AppInstallReceipt = serde_json::from_value(out_v1).unwrap();
        assert_eq!(receipt_v1.app, ApprovedMacApp::Orbit);
        assert_eq!(receipt_v1.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt_v1.source_commit, COMMIT_V1);
        assert_eq!(receipt_v1.previous_commit, None);
        assert!(receipt_v1.running_relaunch_needed);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        assert!(live_app.join("Contents/MacOS/OrbitApp").is_file());
        assert_eq!(
            fs::read(live_app.join("Contents/Resources/Orbit.icns")).unwrap(),
            b"icns-orbit-v1"
        );
        let live_plist = fs::read_to_string(live_app.join("Contents/Info.plist")).unwrap();
        assert!(live_plist.contains(COMMIT_V1));

        // 2. Same revision short-circuits as Unchanged without re-downloading.
        let out_same = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("Orbit v1 idempotent check must succeed");
        let receipt_same: AppInstallReceipt = serde_json::from_value(out_same).unwrap();
        assert_eq!(receipt_same.outcome, AppInstallOutcome::Unchanged);
        assert!(receipt_same.running_relaunch_needed);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // 3. Upgrade to v2 atomically swaps Orbit.app and saves v1 in 1-version rollback slot.
        verifier.running.store(false, Ordering::SeqCst);
        let order_v2 = make_orbit_order(
            "0.1.1",
            COMMIT_V2,
            p_v2.len() as u64,
            &v2_sha,
            "orbit-v2.zip",
        );
        let out_v2 = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v2).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("Orbit v2 upgrade must succeed");
        let receipt_v2: AppInstallReceipt = serde_json::from_value(out_v2).unwrap();
        assert_eq!(receipt_v2.app, ApprovedMacApp::Orbit);
        assert_eq!(receipt_v2.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt_v2.source_commit, COMMIT_V2);
        assert_eq!(receipt_v2.previous_commit.as_deref(), Some(COMMIT_V1));
        assert!(!receipt_v2.running_relaunch_needed);

        assert_eq!(
            fs::read(live_app.join("Contents/Resources/Orbit.icns")).unwrap(),
            b"icns-orbit-v2"
        );
        let rollback_root = env.rollback_app_root(ApprovedMacApp::Orbit);
        let rollback_slots: Vec<PathBuf> = fs::read_dir(&rollback_root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(rollback_slots.len(), 1);
        assert_eq!(
            fs::read(rollback_slots[0].join("Orbit.app/Contents/Resources/Orbit.icns")).unwrap(),
            b"icns-orbit-v1"
        );

        server.abort();
    }

    // ---- Rename: `Commander.app` (`com.nckrtl.conn`) -> `Conn.app` (`dev.hardimpact.conn`) ----

    const LEGACY_APP: &str = "Commander.app";
    const OLDEST_APP: &str = orbit_proto::macos_signing::LEGACY_CONN_GPUI_BUNDLE_NAME;

    async fn serve_release_zips(
        zips: Vec<(&'static str, Vec<u8>)>,
    ) -> (
        LocalHttpTestFetcher,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut router = Router::new();
        for (route, bytes) in zips {
            let payload = Arc::new(bytes);
            router = router.route(
                route,
                get(move || {
                    let body = (*payload).clone();
                    async move { (StatusCode::OK, body) }
                }),
            );
        }
        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::clone(&requests),
        };
        (fetcher, requests, server)
    }

    /// Simulates a host managed before the rename: a verified `Commander.app` beside the primary
    /// destination plus an install record naming that exact path.
    fn seed_managed_legacy_install(env: &InstallEnv, commit: &str) -> PathBuf {
        seed_managed_install(env, LEGACY_APP, commit)
    }

    fn seed_managed_install(env: &InstallEnv, name: &str, commit: &str) -> PathBuf {
        let legacy_app = env.system_applications_dir.join(name);
        seed_bundle_at(&legacy_app, name, commit);
        let record = InstalledAppRecord {
            app: ApprovedMacApp::Commander.into(),
            remote_control_team: None,
            source_commit: commit.into(),
            release_version: "0.4.0".into(),
            archive_sha256: "0".repeat(64),
            install_path: legacy_app.to_str().unwrap().to_owned(),
            install_scope: MacAppInstallScope::Applications,
            installed_at: Utc::now(),
        };
        orbit_atomic_file::publish_file(
            &env.receipt_path(ApprovedMacApp::Commander),
            &serde_json::to_vec_pretty(&record).unwrap(),
            0o600,
        )
        .unwrap();
        legacy_app
    }

    /// Materializes a Commander bundle (from a `root`-rooted release ZIP) at `dest`.
    fn seed_bundle_at(dest: &Path, root: &str, commit: &str) {
        let scratch = tempfile::tempdir().unwrap();
        let (zip, _) = build_commander_zip_rooted(
            root,
            "0.4.0",
            commit,
            None,
            false,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let archive = scratch.path().join("seed.zip");
        fs::write(&archive, zip).unwrap();
        let staged = extract_hardened_app_zip(
            &archive,
            &scratch.path().join("x"),
            ApprovedMacApp::Commander,
            desktop_identity(root).bundle_id(),
        )
        .unwrap();
        fs::rename(staged, dest).unwrap();
    }

    fn main_exec_text(app: &Path) -> String {
        let identity = desktop_identity(app.file_name().unwrap().to_str().unwrap());
        fs::read_to_string(app.join(identity.main_executable_path())).unwrap()
    }

    fn rollback_slots(env: &InstallEnv) -> Vec<PathBuf> {
        fs::read_dir(env.rollback_app_root(ApprovedMacApp::Commander))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    fn hidden_siblings(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter(|name| name.starts_with(".orbit-app-"))
            .collect()
    }

    fn read_record(env: &InstallEnv) -> InstalledAppRecord {
        read_installed_record(&env.receipt_path(ApprovedMacApp::Commander)).expect("record")
    }

    /// An order for the retained identity (a Hub rolled back past the rename) installs (a) its
    /// `Commander.app` payload and (b) the older `Conn GPUI.app` alias at `Commander.app`; roots of
    /// another identity are refused.
    #[tokio::test]
    async fn retained_commander_identity_installs_both_its_payload_names_at_commander_app() {
        let cef = sample_cef_binding();
        let (new_zip, new_sha) = build_commander_zip_rooted(
            "Commander.app",
            "0.5.0",
            COMMIT_V1,
            Some(&cef),
            true,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let (legacy_zip, legacy_sha) = build_commander_zip_rooted(
            OLDEST_APP,
            "0.5.1",
            COMMIT_V2,
            Some(&cef),
            true,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let new_len = new_zip.len() as u64;
        let legacy_len = legacy_zip.len() as u64;
        let (fetcher, _requests, server) =
            serve_release_zips(vec![("/new.zip", new_zip), ("/legacy.zip", legacy_zip)]).await;

        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let live_app = env.system_applications_dir.join("Commander.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));

        let mut order = make_order(
            "0.5.0",
            COMMIT_V1,
            new_len,
            &new_sha,
            Some(cef.clone()),
            "new.zip",
        );
        order.expected_bundle_id = "com.nckrtl.conn".into();
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("Commander.app payload installs");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.install_path, live_app.to_str().unwrap());
        assert!(main_exec_text(&live_app).contains(COMMIT_V1));

        // (b) Installed as Commander.app, never as `Conn GPUI.app`, replacing the managed
        // Commander.app with rollback.
        let mut order = make_order(
            "0.5.1",
            COMMIT_V2,
            legacy_len,
            &legacy_sha,
            Some(cef),
            "legacy.zip",
        );
        order.expected_bundle_id = "com.nckrtl.conn".into();
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("Conn GPUI.app payload installs at Commander.app");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.install_path, live_app.to_str().unwrap());
        assert_eq!(receipt.previous_commit.as_deref(), Some(COMMIT_V1));
        assert!(main_exec_text(&live_app).contains(COMMIT_V2));
        assert!(!env.system_applications_dir.join(OLDEST_APP).exists());
        assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        server.abort();

        // Every other root, and archives mixing roots, are refused at extraction.
        for bad_root in [
            "Conn Dev.app",
            "commander.app",
            "Conn.app",
            "Conn Server.app",
        ] {
            let scratch = tempfile::tempdir().unwrap();
            let (zip, _) = build_commander_zip_rooted(
                bad_root,
                "0.5.0",
                COMMIT_V1,
                None,
                false,
                COMMANDER_FLAT_CEF_HELPERS,
            );
            let archive = scratch.path().join("a.zip");
            fs::write(&archive, zip).unwrap();
            let err = extract_hardened_app_zip(
                &archive,
                &scratch.path().join("x"),
                ApprovedMacApp::Commander,
                "com.nckrtl.conn",
            )
            .expect_err(bad_root);
            assert_eq!(err.code(), error_code::ARCHIVE_INVALID, "{bad_root}");
        }
        let scratch = tempfile::tempdir().unwrap();
        let (mut mixed, _) = build_commander_zip_rooted(
            OLDEST_APP,
            "0.5.0",
            COMMIT_V1,
            None,
            false,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        {
            let mut writer = ZipWriter::new_append(Cursor::new(&mut mixed)).unwrap();
            writer
                .start_file(
                    "Commander.app/Contents/extra.txt",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            writer.write_all(b"x").unwrap();
            writer.finish().unwrap();
        }
        let archive = scratch.path().join("mixed.zip");
        fs::write(&archive, mixed).unwrap();
        let err = extract_hardened_app_zip(
            &archive,
            &scratch.path().join("x"),
            ApprovedMacApp::Commander,
            "com.nckrtl.conn",
        )
        .expect_err("mixed roots");
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    }

    /// A verified managed `/Applications/Commander.app` (`com.nckrtl.conn`) upgrades to
    /// `/Applications/Conn.app` (`dev.hardimpact.conn`): one bundle remains, the record moves, the
    /// old bundle becomes the rollback copy, and a post-swap failure restores it untouched.
    #[tokio::test]
    async fn upgrades_verified_managed_commander_app_to_conn_app_with_rollback() {
        let cef = sample_cef_binding();
        let (zip, sha) = build_commander_zip_rooted(
            "Conn.app",
            "0.5.0",
            COMMIT_V2,
            Some(&cef),
            false,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let zip_len = zip.len() as u64;
        let (fetcher, _requests, server) = serve_release_zips(vec![("/v2.zip", zip)]).await;
        let order = make_order("0.5.0", COMMIT_V2, zip_len, &sha, Some(cef), "v2.zip");
        let params = serde_json::to_value(&order).unwrap();

        // Rollback: post-swap verification fails -> Commander.app restored, no Conn.app,
        // record still names the legacy path.
        {
            let tmp = tempfile::tempdir().unwrap();
            let env = test_env(&tmp);
            let legacy_app = seed_managed_legacy_install(&env, COMMIT_V1);
            let live_app = env.system_applications_dir.join("Conn.app");
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            verifier
                .fail_live_verify_after_swap
                .store(true, Ordering::SeqCst);
            let err = run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
                .await
                .expect_err("post-swap verify failure must roll back");
            assert_eq!(err.code(), error_code::VERIFY_FAILED);
            assert!(!live_app.exists(), "new Conn.app must be withdrawn");
            assert!(main_exec_text(&legacy_app).contains(COMMIT_V1));
            assert_eq!(read_record(&env).install_path, legacy_app.to_str().unwrap());
            assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        }

        // Upgrade succeeds.
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let legacy_app = seed_managed_legacy_install(&env, COMMIT_V1);
        let live_app = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &params,
            &RunControls::default(),
        )
        .await
        .expect("managed Commander.app upgrades to Conn.app");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.install_path, live_app.to_str().unwrap());
        assert_eq!(receipt.previous_commit.as_deref(), Some(COMMIT_V1));
        assert!(main_exec_text(&live_app).contains(COMMIT_V2));
        assert!(!legacy_app.exists(), "Commander.app must be retired");
        assert_eq!(read_record(&env).install_path, live_app.to_str().unwrap());
        assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        // The legacy bundle was identity-verified before it was retired.
        assert!(
            verifier
                .verify_calls
                .lock()
                .unwrap()
                .iter()
                .any(|(path, deep)| path == &legacy_app && *deep)
        );
        // Retained as the single rollback copy under its legacy name.
        let slots = rollback_slots(&env);
        assert_eq!(slots.len(), 1);
        assert!(main_exec_text(&slots[0].join(LEGACY_APP)).contains(COMMIT_V1));

        // Replay is unchanged and leaves the host alone.
        let out = run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
            .await
            .expect("replay");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Unchanged);

        // An unmanaged but verified Conn.app already beside the managed Commander.app: both are
        // replaced and both copies are retained in the one rollback slot.
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let legacy_app = seed_managed_legacy_install(&env, COMMIT_V1);
        let live_app = env.system_applications_dir.join("Conn.app");
        seed_bundle_at(&live_app, "Conn.app", COMMIT_V3);
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
            .await
            .expect("replaces both copies");
        assert!(main_exec_text(&live_app).contains(COMMIT_V2));
        assert!(!legacy_app.exists());
        let slots = rollback_slots(&env);
        assert_eq!(slots.len(), 1);
        assert!(main_exec_text(&slots[0].join(LEGACY_APP)).contains(COMMIT_V1));
        assert!(main_exec_text(&slots[0].join("Conn.app")).contains(COMMIT_V3));
        assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        server.abort();
    }

    /// Rolling back past the rename retires the managed `Conn.app` the same way, so the two
    /// desktop apps never stay installed side by side. While Conn runs, before the order or from
    /// some moment during its download, nothing changes; once it quit the same order installs.
    #[tokio::test]
    async fn rolling_back_to_commander_app_waits_for_conn_to_quit_then_retires_it() {
        let cef = sample_cef_binding();
        let (zip, sha) = build_commander_zip_rooted(
            LEGACY_APP,
            "0.5.0",
            COMMIT_V1,
            Some(&cef),
            false,
            COMMANDER_NESTED_CEF_HOST_HELPERS,
        );
        let zip_len = zip.len() as u64;
        let (fetcher, requests, server) = serve_release_zips(vec![("/v1.zip", zip)]).await;
        let mut order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, Some(cef), "v1.zip");
        order.expected_bundle_id = "com.nckrtl.conn".into();
        let params = serde_json::to_value(&order).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let conn_app = seed_managed_install(&env, "Conn.app", COMMIT_V2);
        let live_app = env.system_applications_dir.join(LEGACY_APP);
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        *verifier.running_only.lock().unwrap() = Some("conn");
        let untouched = |case: &str| {
            assert!(main_exec_text(&conn_app).contains(COMMIT_V2), "{case}");
            assert!(!live_app.exists(), "{case}: Commander.app cannot be opened");
            assert_eq!(read_record(&env).install_path, conn_app.to_str().unwrap());
            let slots = env.rollback_app_root(ApprovedMacApp::Commander);
            assert!(!slots.exists(), "{case}: nothing was retired");
            assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        };
        verifier.running.store(true, Ordering::SeqCst);
        let controls = RunControls::default();
        let err = run_with_deps(&env, &fetcher, verifier.clone(), &params, &controls)
            .await
            .expect_err("Conn runs");
        assert_eq!(err.code(), error_code::APP_RUNNING);
        assert_eq!(requests.load(Ordering::SeqCst), 0, "before the download");
        untouched("running");

        verifier.running.store(false, Ordering::SeqCst);
        let opens_conn = OpensAppDuringFetch(&fetcher, Arc::clone(&verifier));
        let err = run_with_deps(&env, &opens_conn, verifier.clone(), &params, &controls)
            .await
            .expect_err("Conn was opened meanwhile");
        assert_eq!(err.code(), error_code::APP_RUNNING);
        untouched("opened during the download");

        verifier.running.store(false, Ordering::SeqCst);
        run_with_deps(&env, &fetcher, verifier.clone(), &params, &controls)
            .await
            .expect("rolls back to Commander.app");
        assert!(main_exec_text(&live_app).contains(COMMIT_V1));
        assert!(!conn_app.exists(), "the managed Conn.app must be retired");
        assert_eq!(read_record(&env).install_path, live_app.to_str().unwrap());
        let slots = rollback_slots(&env);
        assert_eq!(slots.len(), 1);
        assert!(main_exec_text(&slots[0].join("Conn.app")).contains(COMMIT_V2));

        // Commander is the installed app again: a process named `conn` no longer matters to it.
        verifier.running.store(true, Ordering::SeqCst);
        run_with_deps(&env, &fetcher, verifier, &params, &controls)
            .await
            .expect("the same order again");
        server.abort();
    }

    /// Without a secured rollback copy Commander is never retired, whichever way securing it fails;
    /// and with the rollback directory on another volume it is copied there.
    #[tokio::test]
    async fn commander_is_retired_only_once_its_rollback_copy_is_secured() {
        let cef = sample_cef_binding();
        let (zip, sha) = build_commander_zip_rooted(
            "Conn.app",
            "0.5.0",
            COMMIT_V2,
            Some(&cef),
            false,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let zip_len = zip.len() as u64;
        let (fetcher, _requests, server) = serve_release_zips(vec![("/v2.zip", zip)]).await;
        let order = make_order("0.5.0", COMMIT_V2, zip_len, &sha, Some(cef), "v2.zip");
        let params = serde_json::to_value(&order).unwrap();

        // The slot cannot be created; the copy to another volume fails half way; or the copy is
        // fine and the new bundle fails its check.
        for case in ["no slot", "copy fails", "verify fails"] {
            let tmp = tempfile::tempdir().unwrap();
            let mut env = test_env(&tmp);
            let commander = seed_managed_legacy_install(&env, COMMIT_V1);
            let conn = env.system_applications_dir.join("Conn.app");
            let verifier = Arc::new(FakeVerifier::new(conn.clone()));
            let rollback_root = env.rollback_app_root(ApprovedMacApp::Commander);
            fs::create_dir_all(&rollback_root).unwrap();
            let locked = match case {
                "no slot" => Some(rollback_root.clone()),
                "copy fails" => Some(commander.join("Contents/Resources")),
                _ => None,
            };
            env.rollback_on_other_mount = case != "no slot";
            verifier
                .fail_live_verify_after_swap
                .store(case == "verify fails", Ordering::SeqCst);
            if let Some(dir) = &locked {
                let mode = if case == "no slot" { 0o500 } else { 0o000 };
                fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            }
            let result =
                run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default()).await;
            if let Some(dir) = &locked {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let err = result.expect_err(case);
            let code = if case == "verify fails" {
                error_code::VERIFY_FAILED
            } else {
                error_code::SWAP_FAILED
            };
            assert_eq!(err.code(), code, "{case}: {err:?}");
            assert!(main_exec_text(&commander).contains(COMMIT_V1), "{case}");
            assert!(commander.join("Contents/Resources/Conn.icns").is_file());
            assert!(!conn.exists(), "{case}: the new app is withdrawn");
            assert_eq!(
                read_record(&env).install_path,
                commander.to_str().unwrap(),
                "{case}"
            );
            assert!(rollback_slots(&env).is_empty(), "{case}");
            assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        }

        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.rollback_on_other_mount = true;
        let commander = seed_managed_legacy_install(&env, COMMIT_V1);
        let conn = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(conn.clone()));
        run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
            .await
            .expect("installs across volumes");
        assert!(main_exec_text(&conn).contains(COMMIT_V2));
        assert!(!commander.exists());
        let slots = rollback_slots(&env);
        assert_eq!(slots.len(), 1);
        assert!(main_exec_text(&slots[0].join(LEGACY_APP)).contains(COMMIT_V1));
        assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        server.abort();
    }

    /// The same upgrade with the state directory on a volume of its own, named by
    /// `ORBIT_TEST_ROLLBACK_VOLUME`: `rename(2)` really refuses to cross it.
    #[tokio::test]
    async fn retires_commander_across_a_real_volume() {
        let Some(volume) = std::env::var_os("ORBIT_TEST_ROLLBACK_VOLUME") else {
            return;
        };
        let cef = sample_cef_binding();
        let (zip, sha) = build_commander_zip_rooted(
            "Conn.app",
            "0.5.0",
            COMMIT_V2,
            Some(&cef),
            false,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let zip_len = zip.len() as u64;
        let (fetcher, _requests, server) = serve_release_zips(vec![("/v2.zip", zip)]).await;
        let order = make_order("0.5.0", COMMIT_V2, zip_len, &sha, Some(cef), "v2.zip");
        let tmp = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir_in(volume).unwrap();
        let mut env = test_env(&tmp);
        env.state_dir = state.path().to_path_buf();
        fs::set_permissions(&env.state_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(
            fs::metadata(&env.state_dir).unwrap().dev(),
            fs::metadata(&env.system_applications_dir).unwrap().dev()
        );
        let commander = seed_managed_legacy_install(&env, COMMIT_V1);
        let conn = env.system_applications_dir.join("Conn.app");
        run_with_deps(
            &env,
            &fetcher,
            Arc::new(FakeVerifier::new(conn.clone())),
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("installs across volumes");
        assert!(!commander.exists() && main_exec_text(&conn).contains(COMMIT_V2));
        let slots = rollback_slots(&env);
        assert_eq!(slots.len(), 1);
        assert!(main_exec_text(&slots[0].join(LEGACY_APP)).contains(COMMIT_V1));
        server.abort();
    }

    /// A running Commander gets a forwarder at the path it watches. The next install drops it once
    /// Commander is gone, and a rollback puts the real app back over it.
    #[tokio::test]
    async fn a_running_commander_gets_a_forwarder_until_it_is_gone() {
        let cef = sample_cef_binding();
        let zip = |root: &str, version: &str, commit: &str| {
            build_commander_zip_rooted(
                root,
                version,
                commit,
                Some(&cef),
                false,
                COMMANDER_FLAT_CEF_HELPERS,
            )
        };
        let (v2, v2_sha) = zip("Conn.app", "0.5.0", COMMIT_V2);
        let (v3, v3_sha) = zip("Conn.app", "0.6.0", COMMIT_V3);
        let (old, old_sha) = zip(LEGACY_APP, "0.4.0", COMMIT_V1);
        let order = |version, commit, bytes: &Vec<u8>, sha: &str, file| {
            let len = bytes.len() as u64;
            make_order(version, commit, len, sha, Some(cef.clone()), file)
        };
        let to_v2 = order("0.5.0", COMMIT_V2, &v2, &v2_sha, "v2.zip");
        let to_v3 = order("0.6.0", COMMIT_V3, &v3, &v3_sha, "v3.zip");
        let mut back = order("0.4.0", COMMIT_V1, &old, &old_sha, "old.zip");
        back.expected_bundle_id = "com.nckrtl.conn".into();
        let (fetcher, _requests, server) =
            serve_release_zips(vec![("/v2.zip", v2), ("/v3.zip", v3), ("/old.zip", old)]).await;

        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let commander = seed_managed_legacy_install(&env, COMMIT_V1);
        let conn = env.system_applications_dir.join("Conn.app");
        let verifier = Arc::new(FakeVerifier::new(conn.clone()));
        *verifier.running_only.lock().unwrap() = Some(app_forwarder::COMMANDER_EXECUTABLE);
        let install = async |order: &AppInstallOrder, running: bool| {
            verifier.running.store(running, Ordering::SeqCst);
            run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(order).unwrap(),
                &RunControls::default(),
            )
            .await
            .unwrap_or_else(|err| panic!("{}: {err:?}", order.release_version));
        };
        let forwarded = || app_forwarder::is_forwarder(&commander);
        let commit = || fs::read_to_string(commander.join("Contents/Info.plist")).unwrap();

        install(&to_v2, true).await;
        assert!(forwarded() && commit().contains(COMMIT_V2));
        assert!(main_exec_text(&rollback_slots(&env)[0].join(LEGACY_APP)).contains(COMMIT_V1));
        install(&to_v3, true).await;
        assert!(forwarded(), "Commander still runs");
        install(&back, true).await;
        assert!(!forwarded() && main_exec_text(&commander).contains(COMMIT_V1));
        assert!(!conn.exists());

        install(&to_v2, true).await;
        assert!(forwarded());
        install(&to_v3, false).await;
        assert!(!commander.exists(), "nothing left to forward");
        install(&back, false).await;
        install(&to_v2, false).await;
        assert!(!commander.exists(), "no forwarder without a Commander");
        server.abort();
    }

    /// Unrelated apps are never overwritten or deleted at either path.
    #[tokio::test]
    async fn refuses_to_replace_or_delete_unrelated_apps_at_conn_or_commander_path() {
        let cef = sample_cef_binding();
        let (zip, sha) = build_commander_zip_rooted(
            "Conn.app",
            "0.5.0",
            COMMIT_V2,
            Some(&cef),
            false,
            COMMANDER_FLAT_CEF_HELPERS,
        );
        let zip_len = zip.len() as u64;
        let (fetcher, requests, server) = serve_release_zips(vec![("/v2.zip", zip)]).await;
        let params = serde_json::to_value(make_order(
            "0.5.0",
            COMMIT_V2,
            zip_len,
            &sha,
            Some(cef),
            "v2.zip",
        ))
        .unwrap();

        // 1. Foreign app at /Applications/Conn.app (an old dev bundle, say): refused before
        //    download, and the managed Commander.app stays the installed app.
        {
            let tmp = tempfile::tempdir().unwrap();
            let env = test_env(&tmp);
            let legacy_app = seed_managed_legacy_install(&env, COMMIT_V1);
            let live_app = env.system_applications_dir.join("Conn.app");
            fs::create_dir_all(live_app.join("Contents")).unwrap();
            fs::write(live_app.join("Contents/marker"), b"someone else's Conn").unwrap();
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            verifier
                .foreign_paths
                .lock()
                .unwrap()
                .push(live_app.clone());
            let before = requests.load(Ordering::SeqCst);
            let err = run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
                .await
                .expect_err("unrelated Conn.app must not be replaced");
            assert_eq!(err.code(), error_code::POLICY_VIOLATION);
            assert_eq!(requests.load(Ordering::SeqCst), before, "no download");
            assert!(main_exec_text(&legacy_app).contains(COMMIT_V1));
            assert_eq!(read_record(&env).install_path, legacy_app.to_str().unwrap());
            assert_eq!(
                fs::read(live_app.join("Contents/marker")).unwrap(),
                b"someone else's Conn"
            );
        }

        // 2. Unmanaged `Commander.app` (no record) is left untouched; install proceeds.
        // 3. Managed record but the legacy bundle fails identity verification: left untouched.
        for managed in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let env = test_env(&tmp);
            let legacy_app = if managed {
                seed_managed_legacy_install(&env, COMMIT_V1)
            } else {
                let path = env.system_applications_dir.join(LEGACY_APP);
                seed_bundle_at(&path, LEGACY_APP, COMMIT_V1);
                path
            };
            let live_app = env.system_applications_dir.join("Conn.app");
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            if managed {
                verifier
                    .foreign_paths
                    .lock()
                    .unwrap()
                    .push(legacy_app.clone());
            }
            run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
                .await
                .unwrap_or_else(|err| panic!("install (managed={managed}): {err:?}"));
            assert!(main_exec_text(&live_app).contains(COMMIT_V2));
            assert!(
                main_exec_text(&legacy_app).contains(COMMIT_V1),
                "unverified or unmanaged legacy app must not be deleted (managed={managed})"
            );
            assert!(hidden_siblings(&env.system_applications_dir).is_empty());
        }

        // 4. A symlink at the legacy path is never followed or removed.
        {
            let tmp = tempfile::tempdir().unwrap();
            let env = test_env(&tmp);
            let target = tmp.path().join("elsewhere.app");
            fs::create_dir_all(&target).unwrap();
            let legacy_app = seed_managed_legacy_install(&env, COMMIT_V1);
            fs::remove_dir_all(&legacy_app).unwrap();
            std::os::unix::fs::symlink(&target, &legacy_app).unwrap();
            let live_app = env.system_applications_dir.join("Conn.app");
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
                .await
                .expect("install proceeds");
            assert!(
                fs::symlink_metadata(&legacy_app)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(target.is_dir());
        }

        // 5. A verified (identity-matching) but unmanaged Conn.app is a prior copy of this
        //    app and is replaced with rollback.
        {
            let tmp = tempfile::tempdir().unwrap();
            let env = test_env(&tmp);
            let live_app = env.system_applications_dir.join("Conn.app");
            seed_bundle_at(&live_app, "Conn.app", COMMIT_V1);
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            run_with_deps(&env, &fetcher, verifier, &params, &RunControls::default())
                .await
                .expect("verified Conn.app is replaced");
            assert!(main_exec_text(&live_app).contains(COMMIT_V2));
        }
        server.abort();
    }

    fn write_app_install_policy_fixture(state_dir: &Path, content: &str) {
        let path = state_dir.join(policy_config::APP_INSTALL_POLICY_FILE);
        fs::write(&path, content).expect("write app-install.toml");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }

    fn build_acme_app_zip(version: &str, commit: &str, include_helper: bool) -> (Vec<u8>, String) {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>com.example.acme</string>
  <key>CFBundleExecutable</key>
  <string>acme-app</string>
  <key>CFBundleIconFile</key>
  <string>AcmeIcon</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>AcmeSourceCommit</key>
  <string>{commit}</string>
</dict>
</plist>
"#
        );
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            zip.add_directory("Acme.app/", dir_opts).unwrap();
            zip.add_directory("Acme.app/Contents/", dir_opts).unwrap();
            zip.add_directory("Acme.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.add_directory("Acme.app/Contents/Resources/", dir_opts)
                .unwrap();
            zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(plist.as_bytes()).unwrap();
            zip.start_file("Acme.app/Contents/MacOS/acme-app", exec_opts)
                .unwrap();
            zip.write_all(format!("acme-binary-{commit}").as_bytes())
                .unwrap();
            zip.start_file("Acme.app/Contents/Resources/AcmeIcon.icns", file_opts)
                .unwrap();
            zip.write_all(b"icns-acme").unwrap();

            if include_helper {
                zip.add_directory("Acme.app/Contents/Helpers/", dir_opts)
                    .unwrap();
                zip.add_directory("Acme.app/Contents/Helpers/Acme Helper.app/", dir_opts)
                    .unwrap();
                zip.add_directory(
                    "Acme.app/Contents/Helpers/Acme Helper.app/Contents/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "Acme.app/Contents/Helpers/Acme Helper.app/Contents/MacOS/",
                    dir_opts,
                )
                .unwrap();
                zip.start_file(
                    "Acme.app/Contents/Helpers/Acme Helper.app/Contents/MacOS/acme-helper",
                    exec_opts,
                )
                .unwrap();
                zip.write_all(b"acme-helper-bin").unwrap();
            }
            zip.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&bytes));
        (bytes, sha)
    }

    #[tokio::test]
    async fn policy_driven_app_install_prefers_local_toml_validates_helpers_reloads_agents_and_fails_closed()
     {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.trusted_team_ids_override = None;

        let acme_policy = format!(
            r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]

[[apps]]
id = "acme-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
allow_restart_if_running = true
guard_unrelated_destination = true
requires_cef_runtime = false
helper_layouts = [[
  {{ relative_path = "Contents/Helpers/Acme Helper.app/Contents/MacOS/acme-helper", identifier = "com.example.acme.helper", nested_bundle_path = "Contents/Helpers/Acme Helper.app" }},
]]

[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"

[[apps.reload_launch_agents]]
label = "com.example.acme.agent"
required = false
"#
        );
        write_app_install_policy_fixture(&env.state_dir, &acme_policy);

        let (good_zip, good_sha) = build_acme_app_zip("1.0.0", COMMIT_V1, true);
        let (no_helper_zip, no_helper_sha) = build_acme_app_zip("1.0.0", COMMIT_V1, false);
        let good_len = good_zip.len() as u64;
        let no_helper_len = no_helper_zip.len() as u64;
        let good_payload = Arc::new(good_zip);
        let bad_payload = Arc::new(no_helper_zip);

        let router = Router::new()
            .route(
                "/acme.zip",
                get({
                    let p = Arc::clone(&good_payload);
                    move || {
                        let p = Arc::clone(&p);
                        async move { p.as_ref().clone() }
                    }
                }),
            )
            .route(
                "/acme-missing-helper.zip",
                get({
                    let p = Arc::clone(&bad_payload);
                    move || {
                        let p = Arc::clone(&p);
                        async move { p.as_ref().clone() }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::clone(&requests),
        };

        let make_custom_order = |slug: &str,
                                 sha: &str,
                                 bytes: u64,
                                 path_suffix: &str,
                                 scope: MacAppInstallScope,
                                 restart: bool,
                                 team_id: &str| {
            AppInstallOrder {
                app: orbit_proto::macos_app_install::AppInstallTarget::parse(slug).expect("target"),
                source_commit: COMMIT_V1.into(),
                release_version: "1.0.0".into(),
                download_url: format!("https://releases.example.test/{path_suffix}?sig=example"),
                allowed_download_hosts: vec!["releases.example.test".into()],
                expected_archive_sha256: sha.into(),
                expected_archive_bytes: bytes,
                expected_bundle_id: "com.example.acme".into(),
                expected_team_id: team_id.into(),
                expected_cef_runtime: None,
                install_scope: scope,
                restart_if_running: restart,
            }
        };

        // 1. Unknown target absent from local app-install.toml fails closed before download.
        let unknown_order = make_custom_order(
            "unknown-app",
            &good_sha,
            good_len,
            "acme.zip",
            MacAppInstallScope::Applications,
            false,
            TRUSTED_TEAM_ID,
        );
        let live_acme = env.system_applications_dir.join("Acme.app");
        let verifier = Arc::new(FakeVerifier::new(live_acme.clone()));
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert("Acme.app".to_owned(), "com.example.acme".to_owned());
            ids.insert(
                "Acme Helper.app".to_owned(),
                "com.example.acme.helper".to_owned(),
            );
            ids.insert(
                "acme-helper".to_owned(),
                "com.example.acme.helper".to_owned(),
            );
        }
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&unknown_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("unknown custom app must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        // 2. Disallowed scope (`user_applications`) fails closed before download.
        let bad_scope = make_custom_order(
            "acme-app",
            &good_sha,
            good_len,
            "acme.zip",
            MacAppInstallScope::UserApplications,
            false,
            TRUSTED_TEAM_ID,
        );
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&bad_scope).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("disallowed scope must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 3. Untrusted Team ID fails closed before download.
        let bad_team = make_custom_order(
            "acme-app",
            &good_sha,
            good_len,
            "acme.zip",
            MacAppInstallScope::Applications,
            false,
            "WRONGTEAM9",
        );
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&bad_team).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("untrusted team id must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 4. Archive missing declared helper layout fails closed.
        let missing_helper = make_custom_order(
            "acme-app",
            &no_helper_sha,
            no_helper_len,
            "acme-missing-helper.zip",
            MacAppInstallScope::Applications,
            false,
            TRUSTED_TEAM_ID,
        );
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&missing_helper).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("missing declared helper must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(!live_acme.exists());

        // 5. Valid custom `acme-app` installs cleanly, verifies helpers, and reloads configured LaunchAgent.
        let uid = env.primary_user_ids.unwrap().0;
        let launchd_target = format!("gui/{uid}/com.example.acme.agent");
        let live_exec = live_acme.join("Contents/MacOS/acme-app");
        verifier.set_launchd_job(
            launchd_target.clone(),
            FakeLaunchdJob {
                print_before: fake_launchctl_print(
                    &launchd_target,
                    "running",
                    Some(9100),
                    &live_exec,
                ),
                print_after: Some(fake_launchctl_print(
                    &launchd_target,
                    "running",
                    Some(9101),
                    &live_exec,
                )),
                replacement_pid: Some((9101, live_exec)),
            },
        );
        verifier.running.store(true, Ordering::SeqCst);

        let good_order = make_custom_order(
            "acme-app",
            &good_sha,
            good_len,
            "acme.zip",
            MacAppInstallScope::Applications,
            true,
            TRUSTED_TEAM_ID,
        );
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&good_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("custom acme-app install succeeds");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.app.slug(), "acme-app");
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.install_path, live_acme.display().to_string());
        assert!(live_acme.join("Contents/MacOS/acme-app").exists());
        assert!(
            verifier
                .kickstart_calls
                .lock()
                .unwrap()
                .contains(&launchd_target),
            "configured reload_launch_agents job must be kickstarted"
        );

        server.abort();
    }

    #[tokio::test]
    async fn policy_driven_app_install_enforces_required_cef_runtime_and_allows_0644_dylib_helpers()
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.trusted_team_ids_override = None;

        let policy_toml = format!(
            r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]

[[apps]]
id = "acme-cef"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
requires_cef_runtime = true

[[apps.identities]]
app_names = ["AcmeCef.app"]
bundle_id = "com.example.acme.cef"
executable = "acme-cef"

[[apps]]
id = "acme-dylib-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
requires_cef_runtime = false
helper_layouts = [[
  {{ relative_path = "Contents/Frameworks/libacme.dylib", identifier = "com.example.acme.libacme" }},
]]

[[apps.identities]]
app_names = ["AcmeDylib.app"]
bundle_id = "com.example.acme.dylib-app"
executable = "acme-dylib-app"
"#
        );
        write_app_install_policy_fixture(&env.state_dir, &policy_toml);

        // Build archive for `acme-dylib-app` containing a non-executable `0o644` `.dylib` helper.
        let dylib_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.dylib-app</string>
  <key>CFBundleExecutable</key><string>acme-dylib-app</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>AcmeSourceCommit</key><string>{COMMIT_V1}</string>
</dict></plist>"#
        );
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);
            zip.add_directory("AcmeDylib.app/", dir_opts).unwrap();
            zip.add_directory("AcmeDylib.app/Contents/", dir_opts)
                .unwrap();
            zip.add_directory("AcmeDylib.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.add_directory("AcmeDylib.app/Contents/Frameworks/", dir_opts)
                .unwrap();
            zip.add_directory("AcmeDylib.app/Contents/Resources/", dir_opts)
                .unwrap();
            zip.start_file("AcmeDylib.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(dylib_plist.as_bytes()).unwrap();
            zip.start_file("AcmeDylib.app/Contents/MacOS/acme-dylib-app", exec_opts)
                .unwrap();
            zip.write_all(b"acme-dylib-main-bin").unwrap();
            zip.start_file("AcmeDylib.app/Contents/Frameworks/libacme.dylib", file_opts)
                .unwrap();
            zip.write_all(b"acme-0644-dylib-bytes").unwrap();
            zip.start_file("AcmeDylib.app/Contents/Resources/AcmeIcon.icns", file_opts)
                .unwrap();
            zip.write_all(b"icns-acme").unwrap();
            zip.finish().unwrap();
        }
        let dylib_zip = cursor.into_inner();
        let dylib_sha = hex_digest(&Sha256::digest(&dylib_zip));
        let dylib_len = dylib_zip.len() as u64;
        let payload = Arc::new(dylib_zip);

        let router = Router::new().route(
            "/acme-dylib.zip",
            get({
                let p = Arc::clone(&payload);
                move || {
                    let p = Arc::clone(&p);
                    async move { p.as_ref().clone() }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::clone(&requests),
        };

        // 1. `requires_cef_runtime = true` with missing `expected_cef_runtime` fails closed before download.
        let missing_cef_order = AppInstallOrder {
            app: orbit_proto::macos_app_install::AppInstallTarget::parse("acme-cef")
                .expect("target"),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: "https://releases.example.test/acme-dylib.zip".into(),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: dylib_sha.clone(),
            expected_archive_bytes: dylib_len,
            expected_bundle_id: "com.example.acme.cef".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };
        let live_dylib = env.system_applications_dir.join("AcmeDylib.app");
        let verifier = Arc::new(FakeVerifier::new(live_dylib.clone()));
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&missing_cef_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("requires_cef_runtime=true without expected_cef_runtime must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        // 2. Non-executable `0o644` `.dylib` helper passes verification and installs cleanly.
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert(
                "AcmeDylib.app".to_owned(),
                "com.example.acme.dylib-app".to_owned(),
            );
            ids.insert(
                "libacme.dylib".to_owned(),
                "com.example.acme.libacme".to_owned(),
            );
        }
        let dylib_order = AppInstallOrder {
            app: orbit_proto::macos_app_install::AppInstallTarget::parse("acme-dylib-app")
                .expect("target"),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: "https://releases.example.test/acme-dylib.zip".into(),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: dylib_sha,
            expected_archive_bytes: dylib_len,
            expected_bundle_id: "com.example.acme.dylib-app".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&dylib_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("0o644 .dylib helper must pass app_install verification");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(
            fs::metadata(live_dylib.join("Contents/Frameworks/libacme.dylib"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );

        server.abort();
    }

    #[tokio::test]
    async fn policy_driven_app_install_verifies_flat_macho_helper_under_resources() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.trusted_team_ids_override = None;

        let policy_toml = format!(
            r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]

[[apps]]
id = "acme-core-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
requires_cef_runtime = false
helper_layouts = [[
  {{ relative_path = "Contents/Resources/acme-core", identifier = "com.example.acme.core" }},
]]

[[apps.identities]]
app_names = ["AcmeCore.app"]
bundle_id = "com.example.acme.core-app"
executable = "acme-core-app"
"#
        );
        write_app_install_policy_fixture(&env.state_dir, &policy_toml);

        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.core-app</string>
  <key>CFBundleExecutable</key><string>acme-core-app</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>AcmeSourceCommit</key><string>{COMMIT_V1}</string>
</dict></plist>"#
        );

        let build_zip = |helper_mode: u32| -> (Vec<u8>, String) {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                let file_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o644);
                let exec_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o755);
                let helper_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(helper_mode);
                zip.add_directory("AcmeCore.app/", dir_opts).unwrap();
                zip.add_directory("AcmeCore.app/Contents/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeCore.app/Contents/MacOS/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeCore.app/Contents/Resources/", dir_opts)
                    .unwrap();
                zip.start_file("AcmeCore.app/Contents/Info.plist", file_opts)
                    .unwrap();
                zip.write_all(plist.as_bytes()).unwrap();
                zip.start_file("AcmeCore.app/Contents/MacOS/acme-core-app", exec_opts)
                    .unwrap();
                zip.write_all(b"\xcf\xfa\xed\xfeacme-main-bin").unwrap();
                zip.start_file("AcmeCore.app/Contents/Resources/acme-core", helper_opts)
                    .unwrap();
                zip.write_all(b"\xcf\xfa\xed\xfeacme-core-bin").unwrap();
                zip.start_file("AcmeCore.app/Contents/Resources/AcmeIcon.icns", file_opts)
                    .unwrap();
                zip.write_all(b"icns-acme").unwrap();
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        };

        let (good_zip, good_sha) = build_zip(0o755);
        let (nonexec_zip, nonexec_sha) = build_zip(0o644);
        let good_len = good_zip.len() as u64;
        let nonexec_len = nonexec_zip.len() as u64;
        let good_payload = Arc::new(good_zip);
        let nonexec_payload = Arc::new(nonexec_zip);

        let router = Router::new()
            .route(
                "/acme-core.zip",
                get({
                    let p = Arc::clone(&good_payload);
                    move || {
                        let p = Arc::clone(&p);
                        async move { p.as_ref().clone() }
                    }
                }),
            )
            .route(
                "/acme-core-nonexec.zip",
                get({
                    let p = Arc::clone(&nonexec_payload);
                    move || {
                        let p = Arc::clone(&p);
                        async move { p.as_ref().clone() }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("AcmeCore.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert(
                "AcmeCore.app".to_owned(),
                "com.example.acme.core-app".to_owned(),
            );
            ids.insert("acme-core".to_owned(), "com.example.acme.core".to_owned());
        }

        let make_order = |path: &str, sha: &str, bytes: u64| AppInstallOrder {
            app: orbit_proto::macos_app_install::AppInstallTarget::parse("acme-core-app")
                .expect("target"),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: format!("https://releases.example.test/{path}"),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: sha.into(),
            expected_archive_bytes: bytes,
            expected_bundle_id: "com.example.acme.core-app".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };

        // 1. Non-executable flat Mach-O helper under Contents/Resources/ fails closed.
        let nonexec_order = make_order("acme-core-nonexec.zip", &nonexec_sha, nonexec_len);
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&nonexec_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("non-executable flat Mach-O helper must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // 2. Executable flat Mach-O helper at Contents/Resources/acme-core passes verification.
        let good_order = make_order("acme-core.zip", &good_sha, good_len);
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&good_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("flat Mach-O helper under Contents/Resources/ must pass install verification");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert!(live_app.join("Contents/Resources/acme-core").exists());

        server.abort();
    }

    #[tokio::test]
    async fn policy_driven_app_install_enforces_bounded_relative_resource_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.trusted_team_ids_override = None;

        let policy_toml = format!(
            r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]

[[apps]]
id = "acme-metal-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
requires_cef_runtime = false
helper_layouts = [[
  {{ relative_path = "Contents/Helpers/Acme Worker.app/Contents/MacOS/acme-worker", identifier = "com.example.acme.worker", nested_bundle_path = "Contents/Helpers/Acme Worker.app", allow_relative_resource_symlinks = true }},
]]

[[apps.identities]]
app_names = ["AcmeMetal.app"]
bundle_id = "com.example.acme.metal"
executable = "acme-metal"

[[apps]]
id = "acme-strict-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
requires_cef_runtime = false
helper_layouts = [[
  {{ relative_path = "Contents/Helpers/Acme Worker.app/Contents/MacOS/acme-worker", identifier = "com.example.acme.worker", nested_bundle_path = "Contents/Helpers/Acme Worker.app", allow_relative_resource_symlinks = false }},
]]

[[apps.identities]]
app_names = ["AcmeMetal.app"]
bundle_id = "com.example.acme.metal"
executable = "acme-metal"
"#
        );
        write_app_install_policy_fixture(&env.state_dir, &policy_toml);

        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.metal</string>
  <key>CFBundleExecutable</key><string>acme-metal</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>AcmeSourceCommit</key><string>{COMMIT_V1}</string>
</dict></plist>"#
        );

        let build_variant = |extra_files: &[(&str, &[u8], u32)],
                             extra_symlinks: &[(&str, &str)]|
         -> (Vec<u8>, String) {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                let file_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o644);
                let exec_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o755);
                zip.add_directory("AcmeMetal.app/", dir_opts).unwrap();
                zip.add_directory("AcmeMetal.app/Contents/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeMetal.app/Contents/MacOS/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeMetal.app/Contents/Resources/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeMetal.app/Contents/Helpers/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeMetal.app/Contents/Helpers/Acme Worker.app/", dir_opts)
                    .unwrap();
                zip.add_directory(
                    "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/MacOS/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/Resources/",
                    dir_opts,
                )
                .unwrap();
                zip.start_file("AcmeMetal.app/Contents/Info.plist", file_opts)
                    .unwrap();
                zip.write_all(plist.as_bytes()).unwrap();
                zip.start_file("AcmeMetal.app/Contents/MacOS/acme-metal", exec_opts)
                    .unwrap();
                zip.write_all(b"\xcf\xfa\xed\xfeacme-metal-main").unwrap();
                zip.start_file("AcmeMetal.app/Contents/Resources/AcmeIcon.icns", file_opts)
                    .unwrap();
                zip.write_all(b"icns-acme").unwrap();
                zip.start_file(
                    "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/MacOS/acme-worker",
                    exec_opts,
                )
                .unwrap();
                zip.write_all(b"\xcf\xfa\xed\xfeacme-worker").unwrap();
                for (path, data, mode) in extra_files {
                    let opts = SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .unix_permissions(*mode);
                    zip.start_file(*path, opts).unwrap();
                    zip.write_all(data).unwrap();
                }
                for (link_path, target) in extra_symlinks {
                    zip.add_symlink(*link_path, *target, SimpleFileOptions::default())
                        .unwrap();
                }
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        };

        let (ok_zip, ok_sha) = build_variant(
            &[(
                "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/Resources/model.metallib",
                b"MTLB-data-bytes",
                0o644,
            )],
            &[(
                "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/MacOS/model.metallib",
                "../Resources/model.metallib",
            )],
        );
        let (escape_zip, escape_sha) = build_variant(
            &[],
            &[(
                "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/MacOS/evil",
                "../../etc/passwd",
            )],
        );
        let (macho_target_zip, macho_target_sha) = build_variant(
            &[(
                "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/Resources/sneaky.metallib",
                b"\xcf\xfa\xed\xfemacho-payload",
                0o644,
            )],
            &[(
                "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/MacOS/sneaky.metallib",
                "../Resources/sneaky.metallib",
            )],
        );
        let (outer_macos_zip, outer_macos_sha) = build_variant(
            &[(
                "AcmeMetal.app/Contents/Resources/model.metallib",
                b"MTLB-data-bytes",
                0o644,
            )],
            &[(
                "AcmeMetal.app/Contents/MacOS/model.metallib",
                "../Resources/model.metallib",
            )],
        );
        let (unexpected_file_zip, unexpected_file_sha) = build_variant(
            &[(
                "AcmeMetal.app/Contents/Helpers/Acme Worker.app/Contents/MacOS/extra.dat",
                b"unexpected-regular-file",
                0o644,
            )],
            &[],
        );

        let routes: Vec<(&str, Arc<Vec<u8>>)> = vec![
            ("/ok.zip", Arc::new(ok_zip)),
            ("/escape.zip", Arc::new(escape_zip)),
            ("/macho.zip", Arc::new(macho_target_zip)),
            ("/outer.zip", Arc::new(outer_macos_zip)),
            ("/extra.zip", Arc::new(unexpected_file_zip)),
        ];
        let mut router = Router::new();
        for (path, payload) in &routes {
            let p = Arc::clone(payload);
            router = router.route(
                path,
                get(move || {
                    let p = Arc::clone(&p);
                    async move { p.as_ref().clone() }
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("AcmeMetal.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert(
                "AcmeMetal.app".to_owned(),
                "com.example.acme.metal".to_owned(),
            );
            ids.insert(
                "Acme Worker.app".to_owned(),
                "com.example.acme.worker".to_owned(),
            );
            ids.insert(
                "acme-worker".to_owned(),
                "com.example.acme.worker".to_owned(),
            );
        }

        let make_order = |app_slug: &str, route: &str, sha: &str, bytes: u64| AppInstallOrder {
            app: orbit_proto::macos_app_install::AppInstallTarget::parse(app_slug).expect("target"),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: format!("https://releases.example.test{route}"),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: sha.into(),
            expected_archive_bytes: bytes,
            expected_bundle_id: "com.example.acme.metal".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };

        // 1. Escaping symlink (`../../etc/passwd`) fails closed.
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(make_order(
                "acme-metal-app",
                "/escape.zip",
                &escape_sha,
                routes[1].1.len() as u64,
            ))
            .unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("escaping symlink must fail closed");
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);

        // 2. Symlink targeting a Mach-O binary fails closed.
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(make_order(
                "acme-metal-app",
                "/macho.zip",
                &macho_target_sha,
                routes[2].1.len() as u64,
            ))
            .unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("symlink targeting Mach-O binary must fail closed");
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);

        // 3. Symlink in outer Contents/MacOS fails closed.
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(make_order(
                "acme-metal-app",
                "/outer.zip",
                &outer_macos_sha,
                routes[3].1.len() as u64,
            ))
            .unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("symlink in outer Contents/MacOS must fail closed");
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);

        // 4. Symlink on nested helper with allow_relative_resource_symlinks = false fails closed.
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(make_order(
                "acme-strict-app",
                "/ok.zip",
                &ok_sha,
                routes[0].1.len() as u64,
            ))
            .unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err(
            "symlink on helper with allow_relative_resource_symlinks=false must fail closed",
        );
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);

        // 5. Unexpected regular file in nested Contents/MacOS fails closed even when
        //    allow_relative_resource_symlinks = true.
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(make_order(
                "acme-metal-app",
                "/extra.zip",
                &unexpected_file_sha,
                routes[4].1.len() as u64,
            ))
            .unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("unexpected regular file in nested Contents/MacOS must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // 6. Valid bounded resource symlink on opted-in nested helper passes extraction and
        //    full install verification!
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(make_order(
                "acme-metal-app",
                "/ok.zip",
                &ok_sha,
                routes[0].1.len() as u64,
            ))
            .unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("opted-in bounded resource symlink must pass extraction and install verification");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        let link = live_app.join("Contents/Helpers/Acme Worker.app/Contents/MacOS/model.metallib");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("../Resources/model.metallib")
        );

        server.abort();
    }

    #[tokio::test]
    async fn policy_driven_app_install_verifies_flat_helpers_dir_entry_and_rejects_rogue_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.trusted_team_ids_override = None;

        let policy_toml = format!(
            r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]

[[apps]]
id = "acme-bridge-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications"]
requires_cef_runtime = false
helper_layouts = [[
  {{ relative_path = "Contents/Helpers/acme-bridge", identifier = "com.example.acme.bridge" }},
]]

[[apps.identities]]
app_names = ["AcmeBridge.app"]
bundle_id = "com.example.acme.bridge-app"
executable = "acme-bridge-app"
"#
        );
        write_app_install_policy_fixture(&env.state_dir, &policy_toml);

        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.bridge-app</string>
  <key>CFBundleExecutable</key><string>acme-bridge-app</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>AcmeSourceCommit</key><string>{COMMIT_V1}</string>
</dict></plist>"#
        );

        let build_zip = |extra_helpers: &[(&str, &[u8], u32)]| -> (Vec<u8>, String) {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                let file_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o644);
                let exec_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o755);
                zip.add_directory("AcmeBridge.app/", dir_opts).unwrap();
                zip.add_directory("AcmeBridge.app/Contents/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeBridge.app/Contents/MacOS/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeBridge.app/Contents/Resources/", dir_opts)
                    .unwrap();
                zip.add_directory("AcmeBridge.app/Contents/Helpers/", dir_opts)
                    .unwrap();
                zip.start_file("AcmeBridge.app/Contents/Info.plist", file_opts)
                    .unwrap();
                zip.write_all(plist.as_bytes()).unwrap();
                zip.start_file("AcmeBridge.app/Contents/MacOS/acme-bridge-app", exec_opts)
                    .unwrap();
                zip.write_all(b"\xcf\xfa\xed\xfeacme-bridge-main").unwrap();
                zip.start_file("AcmeBridge.app/Contents/Resources/AcmeIcon.icns", file_opts)
                    .unwrap();
                zip.write_all(b"icns-acme").unwrap();
                zip.start_file("AcmeBridge.app/Contents/Helpers/acme-bridge", exec_opts)
                    .unwrap();
                zip.write_all(b"\xcf\xfa\xed\xfeacme-bridge-helper")
                    .unwrap();
                for (path, data, mode) in extra_helpers {
                    let opts = SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .unix_permissions(*mode);
                    zip.start_file(*path, opts).unwrap();
                    zip.write_all(data).unwrap();
                }
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        };

        let (good_zip, good_sha) = build_zip(&[]);
        let (rogue_zip, rogue_sha) = build_zip(&[(
            "AcmeBridge.app/Contents/Helpers/rogue-bin",
            b"\xcf\xfa\xed\xferogue-bin",
            0o755,
        )]);
        let good_len = good_zip.len() as u64;
        let rogue_len = rogue_zip.len() as u64;
        let good_payload = Arc::new(good_zip);
        let rogue_payload = Arc::new(rogue_zip);

        let router = Router::new()
            .route(
                "/good.zip",
                get({
                    let p = Arc::clone(&good_payload);
                    move || {
                        let p = Arc::clone(&p);
                        async move { p.as_ref().clone() }
                    }
                }),
            )
            .route(
                "/rogue.zip",
                get({
                    let p = Arc::clone(&rogue_payload);
                    move || {
                        let p = Arc::clone(&p);
                        async move { p.as_ref().clone() }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("AcmeBridge.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert(
                "AcmeBridge.app".to_owned(),
                "com.example.acme.bridge-app".to_owned(),
            );
            ids.insert(
                "acme-bridge".to_owned(),
                "com.example.acme.bridge".to_owned(),
            );
        }

        let make_order = |route: &str, sha: &str, bytes: u64| AppInstallOrder {
            app: orbit_proto::macos_app_install::AppInstallTarget::parse("acme-bridge-app")
                .expect("target"),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: format!("https://releases.example.test/{route}"),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: sha.into(),
            expected_archive_bytes: bytes,
            expected_bundle_id: "com.example.acme.bridge-app".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };

        // 1. Undeclared Contents/Helpers/rogue-bin fails closed.
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(make_order("rogue.zip", &rogue_sha, rogue_len)).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("undeclared Contents/Helpers/rogue-bin must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // 2. Declared flat Mach-O helper Contents/Helpers/acme-bridge passes verification and installs.
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(make_order("good.zip", &good_sha, good_len)).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("declared flat Contents/Helpers/acme-bridge must pass install verification");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert!(live_app.join("Contents/Helpers/acme-bridge").exists());

        server.abort();
    }

    /// Minimal 64-bit Mach-O header (`MH_CIGAM_64`, little-endian arm64/x86_64) plus tag bytes.
    fn macho_stub(tag: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01];
        bytes.extend_from_slice(tag);
        bytes
    }

    fn build_team_anchor_acme_zip(
        version: &str,
        tag: &str,
        extra_plist: &str,
        extra_symlink_in_macos: bool,
    ) -> (Vec<u8>, String) {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
{extra_plist}</dict>
</plist>
"#
        );
        let appex_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.share</string>
  <key>CFBundleExecutable</key><string>AcmeShare</string>
</dict></plist>"#;
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            for dir in [
                "Acme.app/",
                "Acme.app/Contents/",
                "Acme.app/Contents/MacOS/",
                "Acme.app/Contents/Resources/",
                "Acme.app/Contents/Helpers/",
                "Acme.app/Contents/PlugIns/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/MacOS/",
                "Acme.app/Contents/Frameworks/",
                "Acme.app/Contents/Frameworks/AcmeKit.framework/",
                "Acme.app/Contents/Frameworks/AcmeKit.framework/Versions/",
                "Acme.app/Contents/Frameworks/AcmeKit.framework/Versions/A/",
            ] {
                zip.add_directory(dir, dir_opts).unwrap();
            }

            zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(plist.as_bytes()).unwrap();

            zip.start_file("Acme.app/Contents/MacOS/acme", exec_opts)
                .unwrap();
            zip.write_all(&macho_stub(format!("acme-main-{tag}").as_bytes()))
                .unwrap();

            if extra_symlink_in_macos {
                zip.add_symlink(
                    "Acme.app/Contents/MacOS/sneaky-link",
                    "../MacOS/acme",
                    file_opts,
                )
                .unwrap();
            }

            zip.start_file("Acme.app/Contents/Resources/readme.txt", file_opts)
                .unwrap();
            zip.write_all(format!("acme-readme-{tag}").as_bytes())
                .unwrap();

            zip.start_file("Acme.app/Contents/Helpers/acme-helper", exec_opts)
                .unwrap();
            zip.write_all(&macho_stub(b"acme-helper")).unwrap();

            zip.start_file(
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zip.write_all(appex_plist.as_bytes()).unwrap();

            zip.start_file(
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/MacOS/AcmeShare",
                exec_opts,
            )
            .unwrap();
            zip.write_all(&macho_stub(b"acme-share-appex")).unwrap();

            zip.start_file("Acme.app/Contents/Frameworks/libacme.dylib", file_opts)
                .unwrap();
            zip.write_all(&macho_stub(b"acme-dylib")).unwrap();

            zip.start_file(
                "Acme.app/Contents/Frameworks/AcmeKit.framework/Versions/A/AcmeKit",
                exec_opts,
            )
            .unwrap();
            zip.write_all(&macho_stub(b"acme-kit-framework")).unwrap();

            zip.add_symlink(
                "Acme.app/Contents/Frameworks/AcmeKit.framework/Versions/Current",
                "A",
                file_opts,
            )
            .unwrap();

            zip.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&bytes));
        (bytes, sha)
    }

    fn write_team_anchor_policy(state_dir: &Path, body: &str) {
        let path = state_dir.join(policy_config::APP_INSTALL_POLICY_FILE);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn acme_team_anchor_order(
        route: &str,
        version: &str,
        commit: &str,
        sha: &str,
        bytes: u64,
    ) -> AppInstallOrder {
        AppInstallOrder {
            app: AppInstallTarget::parse("acme").expect("custom target"),
            source_commit: commit.into(),
            release_version: version.into(),
            download_url: format!("https://releases.example.test/{route}"),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: sha.into(),
            expected_archive_bytes: bytes,
            expected_bundle_id: "com.example.acme".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        }
    }

    fn configure_acme_verifier(verifier: &FakeVerifier) {
        let mut ids = verifier.custom_identifiers.lock().unwrap();
        ids.insert("Acme.app".to_owned(), "com.example.acme".to_owned());
        ids.insert("acme".to_owned(), "com.example.acme".to_owned());
        ids.insert(
            "acme-helper".to_owned(),
            "com.example.acme.helper".to_owned(),
        );
        ids.insert(
            "AcmeShare.appex".to_owned(),
            "com.example.acme.share".to_owned(),
        );
        ids.insert("AcmeShare".to_owned(), "com.example.acme.share".to_owned());
        ids.insert(
            "libacme.dylib".to_owned(),
            "com.example.acme.libacme".to_owned(),
        );
        ids.insert(
            "AcmeKit.framework".to_owned(),
            "com.example.acme.kit".to_owned(),
        );
        ids.insert("AcmeKit".to_owned(), "com.example.acme.kit".to_owned());
    }

    #[tokio::test]
    async fn team_anchor_install_happy_path_with_nested_appex_dylib_framework_helper_idempotency_and_upgrade()
     {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let (zip_v1, sha_v1) = build_team_anchor_acme_zip("1.0.0", "v1", "", false);
        let len_v1 = zip_v1.len() as u64;
        let (zip_v2, sha_v2) = build_team_anchor_acme_zip("1.1.0", "v2", "", false);
        let len_v2 = zip_v2.len() as u64;

        let p1 = Arc::new(zip_v1);
        let p2 = Arc::new(zip_v2);
        let app = Router::new()
            .route(
                "/acme-v1.zip",
                get({
                    let p = Arc::clone(&p1);
                    move || {
                        let p = Arc::clone(&p);
                        async move { (StatusCode::OK, (*p).clone()) }
                    }
                }),
            )
            .route(
                "/acme-v2.zip",
                get({
                    let p = Arc::clone(&p2);
                    move || {
                        let p = Arc::clone(&p);
                        async move { (StatusCode::OK, (*p).clone()) }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::clone(&requests),
        };

        let live_app = env.system_applications_dir.join("Acme.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        configure_acme_verifier(&verifier);

        // 1. Fresh install succeeds without `OrbitSourceCommit` in Info.plist, verifying outer
        //    bundle + nested `.appex` + `.framework` + `.dylib` + flat helper + main Mach-O.
        let order_v1 = acme_team_anchor_order("acme-v1.zip", "1.0.0", COMMIT_V1, &sha_v1, len_v1);
        let out_v1 = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("team-anchor install v1");
        let receipt_v1: AppInstallReceipt = serde_json::from_value(out_v1).unwrap();
        assert_eq!(receipt_v1.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt_v1.install_path, live_app.to_string_lossy());
        assert_eq!(receipt_v1.previous_commit, None);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(live_app.join("Contents/PlugIns/AcmeShare.appex").is_dir());
        assert!(live_app.join("Contents/Frameworks/libacme.dylib").is_file());
        assert!(live_app.join("Contents/Helpers/acme-helper").is_file());

        let verified_targets: BTreeSet<(String, bool)> = verifier
            .verify_calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(p, deep)| Some((p.file_name()?.to_str()?.to_owned(), *deep)))
            .collect();
        for expected in [
            ("Acme.app", true),
            ("AcmeShare.appex", true),
            ("AcmeKit.framework", true),
            ("acme", false),
            ("AcmeShare", false),
            ("libacme.dylib", false),
            ("AcmeKit", false),
            ("acme-helper", false),
        ] {
            assert!(
                verified_targets.contains(&(expected.0.to_owned(), expected.1)),
                "missing expected codesign verify call {expected:?} in {verified_targets:?}"
            );
        }

        // 2. Second identical order short-circuits idempotently with zero extra HTTP downloads.
        let out_again = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("idempotent team-anchor install");
        let receipt_again: AppInstallReceipt = serde_json::from_value(out_again).unwrap();
        assert_eq!(receipt_again.outcome, AppInstallOutcome::Unchanged);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // 3. Upgrade v1 -> v2 replaces verified same-app bundle cleanly with 1 rollback copy.
        let order_v2 = acme_team_anchor_order("acme-v2.zip", "1.1.0", COMMIT_V2, &sha_v2, len_v2);
        let out_v2 = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order_v2).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("team-anchor upgrade v2");
        let receipt_v2: AppInstallReceipt = serde_json::from_value(out_v2).unwrap();
        assert_eq!(receipt_v2.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt_v2.previous_commit.as_deref(), Some(COMMIT_V1));
        assert_eq!(
            fs::read_to_string(live_app.join("Contents/Resources/readme.txt")).unwrap(),
            "acme-readme-v2"
        );
        let rollback_entries: Vec<_> = fs::read_dir(env.rollback_app_root(order_v2.app.clone()))
            .unwrap()
            .collect();
        assert_eq!(rollback_entries.len(), 1);

        server.abort();
    }

    #[tokio::test]
    async fn team_anchor_rejects_untrusted_team_scope_restart_cef_and_prefix_mismatch_before_download()
     {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: "http://127.0.0.1:9".into(),
            requests: Arc::clone(&requests),
        };
        let verifier = Arc::new(FakeVerifier::new(
            env.system_applications_dir.join("Acme.app"),
        ));
        let base = acme_team_anchor_order("never.zip", "1.0.0", COMMIT_V1, &"a".repeat(64), 128);

        let mut bad_team = base.clone();
        bad_team.expected_team_id = "UNTRUSTED1".into();

        let mut bad_scope = base.clone();
        bad_scope.install_scope = MacAppInstallScope::UserApplications;

        let mut bad_restart = base.clone();
        bad_restart.restart_if_running = true;

        let mut bad_cef = base.clone();
        bad_cef.expected_cef_runtime = Some(sample_cef_binding());

        let mut bad_prefix = base.clone();
        bad_prefix.expected_bundle_id = "org.other.acme".into();

        let mut bad_prefix_boundary = base.clone();
        bad_prefix_boundary.expected_bundle_id = "com.exampleevil.acme".into();

        for (label, order) in [
            ("untrusted team", bad_team),
            ("disallowed scope", bad_scope),
            ("restart_if_running", bad_restart),
            ("cef runtime", bad_cef),
            ("prefix mismatch", bad_prefix),
            ("prefix boundary attack", bad_prefix_boundary),
        ] {
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err(&format!("{label} must fail closed before download"));
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "all pre-download policy checks must fail before any HTTP request"
        );
    }

    #[tokio::test]
    async fn team_anchor_rejects_unsigned_and_foreign_team_nested_macho_and_nested_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let (zip_bytes, sha) = build_team_anchor_acme_zip("1.0.0", "v1", "", false);
        let len = zip_bytes.len() as u64;
        let payload = Arc::new(zip_bytes);
        let app = Router::new().route(
            "/acme.zip",
            get(move || {
                let p = Arc::clone(&payload);
                async move { (StatusCode::OK, (*p).clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Acme.app");
        let order = acme_team_anchor_order("acme.zip", "1.0.0", COMMIT_V1, &sha, len);

        // 1. Unsigned flat Mach-O helper fails verification.
        for unsigned_name in ["acme-helper", "libacme.dylib"] {
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            configure_acme_verifier(&verifier);
            verifier
                .fail_verify_names
                .lock()
                .unwrap()
                .insert(unsigned_name.to_owned());
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier,
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err("unsigned nested Mach-O must fail closed");
            assert_eq!(err.code(), error_code::VERIFY_FAILED, "{unsigned_name}");
            assert!(!live_app.exists());
        }

        // 2. Foreign-team nested Mach-O or nested `.appex` fails verification.
        for foreign_name in ["acme-helper", "AcmeShare.appex"] {
            let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
            configure_acme_verifier(&verifier);
            verifier
                .bad_team_names
                .lock()
                .unwrap()
                .insert(foreign_name.to_owned());
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier,
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err("foreign-team nested target must fail closed");
            assert_eq!(err.code(), error_code::VERIFY_FAILED, "{foreign_name}");
            assert!(!live_app.exists());
        }

        server.abort();
    }

    #[tokio::test]
    async fn team_anchor_rejects_symlinks_under_macos_and_archive_or_plist_attacks() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        fn build_custom_zip(
            build: impl FnOnce(&mut ZipWriter<&mut Cursor<Vec<u8>>>),
        ) -> (Vec<u8>, String) {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                build(&mut zip);
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        }

        let (symlink_zip, symlink_sha) = build_team_anchor_acme_zip("1.0.0", "v1", "", true);
        let (dup_key_zip, dup_key_sha) = build_team_anchor_acme_zip(
            "1.0.0",
            "v1",
            "  <key>CFBundleIdentifier</key><string>com.example.evil</string>\n",
            false,
        );
        let (entity_zip, entity_sha) = build_custom_zip(|zip| {
            let dir_opts = SimpleFileOptions::default().unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default().unix_permissions(0o755);
            zip.add_directory("Acme.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist [<!ENTITY xxe "evil">]>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#,
            )
            .unwrap();
            zip.start_file("Acme.app/Contents/MacOS/acme", exec_opts)
                .unwrap();
            zip.write_all(&macho_stub(b"acme")).unwrap();
        });
        let (unsafe_exec_zip, unsafe_exec_sha) = build_custom_zip(|zip| {
            let dir_opts = SimpleFileOptions::default().unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default().unix_permissions(0o755);
            zip.add_directory("Acme.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>../evil</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#,
            )
            .unwrap();
            zip.start_file("Acme.app/Contents/MacOS/acme", exec_opts)
                .unwrap();
            zip.write_all(&macho_stub(b"acme")).unwrap();
        });
        let (multi_root_zip, multi_root_sha) = build_custom_zip(|zip| {
            let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
            zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(b"a").unwrap();
            zip.start_file("Other.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(b"b").unwrap();
        });
        let (non_app_zip, non_app_sha) = build_custom_zip(|zip| {
            let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
            zip.start_file("NotAnApp/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(b"a").unwrap();
        });
        let (case_collision_zip, case_collision_sha) = build_custom_zip(|zip| {
            let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
            zip.start_file("Acme.app/Contents/Resources/Data.txt", file_opts)
                .unwrap();
            zip.write_all(b"1").unwrap();
            zip.start_file("Acme.app/Contents/Resources/data.txt", file_opts)
                .unwrap();
            zip.write_all(b"2").unwrap();
        });

        let payloads: Arc<HashMap<&'static str, Vec<u8>>> = Arc::new(HashMap::from([
            ("symlink.zip", symlink_zip.clone()),
            ("dup_key.zip", dup_key_zip.clone()),
            ("entity.zip", entity_zip.clone()),
            ("unsafe_exec.zip", unsafe_exec_zip.clone()),
            ("multi.zip", multi_root_zip.clone()),
            ("non_app.zip", non_app_zip.clone()),
            ("case.zip", case_collision_zip.clone()),
        ]));
        let app = Router::new().route(
            "/{name}",
            get({
                let payloads = Arc::clone(&payloads);
                move |axum::extract::Path(name): axum::extract::Path<String>| {
                    let payloads = Arc::clone(&payloads);
                    async move {
                        match payloads.get(name.as_str()) {
                            Some(bytes) => (StatusCode::OK, bytes.clone()),
                            None => (StatusCode::NOT_FOUND, Vec::new()),
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Acme.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        configure_acme_verifier(&verifier);

        for (label, route, sha, len, expected_code) in [
            (
                "symlink under Contents/MacOS",
                "symlink.zip",
                symlink_sha,
                symlink_zip.len() as u64,
                error_code::ARCHIVE_INVALID,
            ),
            (
                "duplicate plist key",
                "dup_key.zip",
                dup_key_sha,
                dup_key_zip.len() as u64,
                error_code::VERIFY_FAILED,
            ),
            (
                "ENTITY declaration in Info.plist",
                "entity.zip",
                entity_sha,
                entity_zip.len() as u64,
                error_code::VERIFY_FAILED,
            ),
            (
                "unsafe CFBundleExecutable",
                "unsafe_exec.zip",
                unsafe_exec_sha,
                unsafe_exec_zip.len() as u64,
                error_code::VERIFY_FAILED,
            ),
            (
                "multiple top-level entries",
                "multi.zip",
                multi_root_sha,
                multi_root_zip.len() as u64,
                error_code::ARCHIVE_INVALID,
            ),
            (
                "non-.app top-level entry",
                "non_app.zip",
                non_app_sha,
                non_app_zip.len() as u64,
                error_code::ARCHIVE_INVALID,
            ),
            (
                "case-colliding ZIP entries",
                "case.zip",
                case_collision_sha,
                case_collision_zip.len() as u64,
                error_code::ARCHIVE_INVALID,
            ),
        ] {
            let order = acme_team_anchor_order(route, "1.0.0", COMMIT_V1, &sha, len);
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err(&format!("{label} must fail closed"));
            assert_eq!(err.code(), expected_code, "{label}: {err}");
            assert!(!live_app.exists(), "{label} must not touch destination");
        }

        // Also directly test disallowed on-disk symlink under Contents/MacOS in recursive tree verifier.
        let disk_app = env.state_dir.join("OnDisk.app");
        fs::create_dir_all(disk_app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(disk_app.join("Contents/Resources")).unwrap();
        fs::write(disk_app.join("Contents/Resources/data.txt"), b"hello").unwrap();
        symlink("../MacOS/target", disk_app.join("Contents/MacOS/link")).unwrap();
        let err = verify_team_anchor_bundle_tree(
            &disk_app,
            TRUSTED_TEAM_ID,
            verifier.as_ref(),
            &RunControls::default(),
        )
        .expect_err(
            "disallowed on-disk symlink under Contents/MacOS must fail recursive verification",
        );
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        server.abort();
    }

    #[tokio::test]
    async fn team_anchor_refuses_unrelated_destination_clobber_and_preserves_explicit_apps_precedence()
     {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications", "user_applications"]
allowed_bundle_id_prefixes = ["com.example."]

[[apps]]
id = "acme-pinned"
allowed_scopes = ["applications"]

[[apps.identities]]
app_names = ["AcmePinned.app"]
bundle_id = "com.example.acme.pinned"
executable = "acme-pinned"
"#
            ),
        );

        let (acme_zip, acme_sha) = build_team_anchor_acme_zip("1.0.0", "v1", "", false);
        let acme_len = acme_zip.len() as u64;
        let payload = Arc::new(acme_zip);
        let app = Router::new().route(
            "/acme.zip",
            get(move || {
                let p = Arc::clone(&payload);
                async move { (StatusCode::OK, (*p).clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::clone(&requests),
        };

        // 1. Existing unrelated app at /Applications/Acme.app (foreign bundle ID) must NEVER be clobbered.
        let live_app = env.system_applications_dir.join("Acme.app");
        fs::create_dir_all(live_app.join("Contents")).unwrap();
        fs::write(
            live_app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
              <key>CFBundleIdentifier</key><string>com.example.unrelated</string>
            </dict></plist>"#,
        )
        .unwrap();
        fs::write(live_app.join("Contents/sentinel"), b"keep-me").unwrap();

        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        configure_acme_verifier(&verifier);
        verifier
            .foreign_paths
            .lock()
            .unwrap()
            .push(live_app.clone());

        let order = acme_team_anchor_order("acme.zip", "1.0.0", COMMIT_V1, &acme_sha, acme_len);
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("unrelated bundle ID at destination must refuse clobber");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(
            fs::read_to_string(live_app.join("Contents/sentinel")).unwrap(),
            "keep-me"
        );

        // 2. Existing app at /Applications/Acme.app with same bundle ID but FOREIGN Team ID must also refuse clobber.
        fs::write(
            live_app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
              <key>CFBundleIdentifier</key><string>com.example.acme</string>
            </dict></plist>"#,
        )
        .unwrap();
        verifier.foreign_paths.lock().unwrap().clear();
        verifier
            .bad_team_paths
            .lock()
            .unwrap()
            .push(live_app.clone());
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("foreign Team ID at destination must refuse clobber");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(
            fs::read_to_string(live_app.join("Contents/sentinel")).unwrap(),
            "keep-me"
        );

        // 3. Explicit `[[apps]]` ALWAYS takes precedence over Team-ID anchor mode:
        //    `acme-pinned` restricts scope to `applications` and bundle_id to `com.example.acme.pinned`,
        //    even though Team-ID anchor allows `user_applications` and any `com.example.*`.
        let reqs_before = requests.load(Ordering::SeqCst);
        let pinned_wrong_scope = AppInstallOrder {
            app: AppInstallTarget::parse("acme-pinned").unwrap(),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: "https://releases.example.test/acme.zip".into(),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: acme_sha.clone(),
            expected_archive_bytes: acme_len,
            expected_bundle_id: "com.example.acme.pinned".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::UserApplications,
            restart_if_running: false,
        };
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&pinned_wrong_scope).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("explicit [[apps]] scope restriction must override team-anchor defaults");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        let mut pinned_wrong_bundle_id = pinned_wrong_scope;
        pinned_wrong_bundle_id.install_scope = MacAppInstallScope::Applications;
        pinned_wrong_bundle_id.expected_bundle_id = "com.example.acme.other".into();
        let err = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&pinned_wrong_bundle_id).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("explicit [[apps]] bundle_id restriction must override team-anchor prefixes");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            reqs_before,
            "explicit [[apps]] policy rejections must happen before download"
        );

        server.abort();
    }

    #[test]
    fn pre_plutil_raw_info_plist_validation_rejects_entity_duplicates_non_utf8_symlinks_and_oversized()
     {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Valid XML plist passes cleanly.
        let valid_path = tmp.path().join("valid.plist");
        fs::write(
            &valid_path,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#,
        )
        .unwrap();
        validate_raw_info_plist_before_plutil(&valid_path).expect("valid XML plist must pass");

        // 2. Binary plist (`bplist00...`) skips raw XML parsing cleanly so plutil can decode it.
        let bplist_path = tmp.path().join("binary.plist");
        fs::write(&bplist_path, b"bplist00\x00\x01\x02\x03").unwrap();
        validate_raw_info_plist_before_plutil(&bplist_path).expect("bplist00 must pass");

        // 3. Duplicate `<key>` (top-level and nested) fails closed BEFORE plutil.
        for (label, xml) in [
            (
                "top-level duplicate key",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleIdentifier</key><string>com.example.evil</string>
</dict></plist>"#,
            ),
            (
                "nested duplicate key",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>Nested</key><dict>
    <key>A</key><string>1</string>
    <key>A</key><string>2</string>
  </dict>
</dict></plist>"#,
            ),
            (
                "XML ENTITY declaration",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist [<!ENTITY xxe "boom">]>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
</dict></plist>"#,
            ),
        ] {
            let path = tmp.path().join("bad.plist");
            fs::write(&path, xml).unwrap();
            let err = validate_raw_info_plist_before_plutil(&path)
                .expect_err(&format!("{label} must fail pre-plutil validation"));
            assert_eq!(err.code(), error_code::VERIFY_FAILED, "{label}: {err}");
        }

        // 4. Non-UTF-8 non-bplist bytes fail closed.
        let non_utf8_path = tmp.path().join("non_utf8.plist");
        fs::write(&non_utf8_path, [0xff, 0xfe, 0xfd, 0x00, 0x01, 0x02]).unwrap();
        let err = validate_raw_info_plist_before_plutil(&non_utf8_path)
            .expect_err("non-UTF-8 non-bplist must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // 5. Oversized file (> 1 MiB) fails closed.
        let oversized_path = tmp.path().join("oversized.plist");
        fs::write(
            &oversized_path,
            vec![b'a'; usize::try_from(MAX_INFO_PLIST_BYTES).unwrap() + 1],
        )
        .unwrap();
        let err = validate_raw_info_plist_before_plutil(&oversized_path)
            .expect_err("oversized Info.plist must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // 6. Symlinked Info.plist fails closed via O_NOFOLLOW.
        let link_path = tmp.path().join("symlink.plist");
        symlink(&valid_path, &link_path).unwrap();
        let err = validate_raw_info_plist_before_plutil(&link_path)
            .expect_err("symlinked Info.plist must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
    }

    #[test]
    fn team_anchor_symlink_location_check_is_case_insensitive_for_apfs_including_nested_frameworks()
    {
        let segs =
            |parts: &[&str]| -> Vec<String> { parts.iter().map(|s| (*s).to_owned()).collect() };

        // Mixed-case forbidden outer and nested locations (including nested inside a .framework).
        for forbidden in [
            &["contents"][..],
            &["Contents", "macos", "link"][..],
            &["contents", "helpers", "link"][..],
            &["CONTENTS", "PLUGINS", "link"][..],
            &["Contents", "xpcservices", "link"][..],
            &[
                "Contents",
                "Frameworks",
                "Foo.framework",
                "Versions",
                "A",
                "Helpers",
                "Inner.app",
                "Contents",
                "macos",
                "link",
            ][..],
            &[
                "Contents",
                "Frameworks",
                "Foo.framework",
                "Versions",
                "A",
                "Inner.app",
                "contents",
                "helpers",
                "link",
            ][..],
        ] {
            assert!(
                is_forbidden_team_anchor_symlink_location(&segs(forbidden)),
                "expected forbidden symlink location {forbidden:?}"
            );
        }

        // Standard framework symlink remains permitted.
        assert!(!is_forbidden_team_anchor_symlink_location(&segs(&[
            "Contents",
            "Frameworks",
            "AcmeKit.framework",
            "Versions",
            "Current",
        ])));

        // End-to-end on-disk recursive walk rejects mixed-case `Contents/macos/link` and nested
        // `.framework/.../Contents/macos/link` symlinks.
        let tmp = tempfile::tempdir().unwrap();
        let verifier = FakeVerifier::new(tmp.path().join("Unused.app"));

        let mixed_app = tmp.path().join("MixedCase.app");
        fs::create_dir_all(mixed_app.join("Contents/macos")).unwrap();
        fs::create_dir_all(mixed_app.join("Contents/Resources")).unwrap();
        fs::write(mixed_app.join("Contents/Resources/data.txt"), b"ok").unwrap();
        symlink(
            "../Resources/data.txt",
            mixed_app.join("Contents/macos/link"),
        )
        .unwrap();
        let err = verify_team_anchor_bundle_tree(
            &mixed_app,
            TRUSTED_TEAM_ID,
            &verifier,
            &RunControls::default(),
        )
        .expect_err("mixed-case Contents/macos/link must fail recursive walk");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        let nested_fw_app = tmp.path().join("NestedFw.app");
        let inner_macos = nested_fw_app
            .join("Contents/Frameworks/Foo.framework/Versions/A/Helpers/Inner.app/Contents/macos");
        let inner_res = nested_fw_app.join(
            "Contents/Frameworks/Foo.framework/Versions/A/Helpers/Inner.app/Contents/Resources",
        );
        fs::create_dir_all(&inner_macos).unwrap();
        fs::create_dir_all(&inner_res).unwrap();
        fs::write(inner_res.join("data.txt"), b"ok").unwrap();
        symlink("../Resources/data.txt", inner_macos.join("link")).unwrap();
        let mut ids = verifier.custom_identifiers.lock().unwrap();
        ids.insert(
            "Foo.framework".to_owned(),
            "com.example.acme.foo".to_owned(),
        );
        ids.insert("Inner.app".to_owned(), "com.example.acme.inner".to_owned());
        drop(ids);
        let err = verify_team_anchor_bundle_tree(
            &nested_fw_app,
            TRUSTED_TEAM_ID,
            &verifier,
            &RunControls::default(),
        )
        .expect_err("mixed-case nested framework Contents/macos/link must fail recursive walk");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
    }

    #[tokio::test]
    async fn team_anchor_allows_bounded_relative_symlinks_under_outer_and_nested_bundle_resources()
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let outer_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#;
        let helper_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.helper</string>
  <key>CFBundleExecutable</key><string>AcmeHelper</string>
</dict></plist>"#;
        let appex_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.share</string>
  <key>CFBundleExecutable</key><string>AcmeShare</string>
</dict></plist>"#;

        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            for dir in [
                "Acme.app/",
                "Acme.app/Contents/",
                "Acme.app/Contents/MacOS/",
                "Acme.app/Contents/Resources/",
                "Acme.app/Contents/Resources/weights/",
                "Acme.app/Contents/Resources/sub/",
                "Acme.app/Contents/Helpers/",
                "Acme.app/Contents/Helpers/AcmeHelper.app/",
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/",
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/MacOS/",
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/",
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/weights/",
                "Acme.app/Contents/PlugIns/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/MacOS/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/Resources/",
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/Resources/icons/",
            ] {
                zip.add_directory(dir, dir_opts).unwrap();
            }

            zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(outer_plist.as_bytes()).unwrap();
            zip.start_file("Acme.app/Contents/MacOS/acme", exec_opts)
                .unwrap();
            zip.write_all(&macho_stub(b"acme-main")).unwrap();
            zip.start_file("Acme.app/Contents/Resources/weights/v1.bin", file_opts)
                .unwrap();
            zip.write_all(b"outer-weights-v1").unwrap();
            zip.add_symlink(
                "Acme.app/Contents/Resources/model.bin",
                "./weights/v1.bin",
                file_opts,
            )
            .unwrap();
            zip.add_symlink(
                "Acme.app/Contents/Resources/sub/alias.bin",
                "../weights/v1.bin",
                file_opts,
            )
            .unwrap();

            zip.start_file(
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zip.write_all(helper_plist.as_bytes()).unwrap();
            zip.start_file(
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/MacOS/AcmeHelper",
                exec_opts,
            )
            .unwrap();
            zip.write_all(&macho_stub(b"acme-helper-app")).unwrap();
            zip.start_file(
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/weights/v1.bin",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"helper-weights-v1").unwrap();
            zip.add_symlink(
                "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/model.bin",
                "./weights/v1.bin",
                file_opts,
            )
            .unwrap();

            zip.start_file(
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zip.write_all(appex_plist.as_bytes()).unwrap();
            zip.start_file(
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/MacOS/AcmeShare",
                exec_opts,
            )
            .unwrap();
            zip.write_all(&macho_stub(b"acme-share-appex")).unwrap();
            zip.start_file(
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/Resources/icons/base.png",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"png-bytes").unwrap();
            zip.add_symlink(
                "Acme.app/Contents/PlugIns/AcmeShare.appex/Contents/Resources/icon.png",
                "icons/base.png",
                file_opts,
            )
            .unwrap();

            zip.finish().unwrap();
        }
        let zip_bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&zip_bytes));
        let len = zip_bytes.len() as u64;

        let payload = Arc::new(zip_bytes);
        let app = Router::new().route(
            "/acme-res-symlinks.zip",
            get(move || {
                let p = Arc::clone(&payload);
                async move { (StatusCode::OK, (*p).clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::clone(&requests),
        };

        let live_app = env.system_applications_dir.join("Acme.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        configure_acme_verifier(&verifier);
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert(
                "AcmeHelper.app".to_owned(),
                "com.example.acme.helper".to_owned(),
            );
            ids.insert(
                "AcmeHelper".to_owned(),
                "com.example.acme.helper".to_owned(),
            );
        }

        let order = acme_team_anchor_order("acme-res-symlinks.zip", "1.0.0", COMMIT_V1, &sha, len);
        let out = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("team-anchor install with bounded Contents/Resources symlinks must succeed");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);

        for (rel_link, expected_target) in [
            ("Contents/Resources/model.bin", "./weights/v1.bin"),
            ("Contents/Resources/sub/alias.bin", "../weights/v1.bin"),
            (
                "Contents/Helpers/AcmeHelper.app/Contents/Resources/model.bin",
                "./weights/v1.bin",
            ),
            (
                "Contents/PlugIns/AcmeShare.appex/Contents/Resources/icon.png",
                "icons/base.png",
            ),
        ] {
            let link_path = live_app.join(rel_link);
            let meta = fs::symlink_metadata(&link_path).unwrap();
            assert!(meta.file_type().is_symlink(), "{rel_link} must be symlink");
            assert_eq!(
                fs::read_link(&link_path).unwrap(),
                Path::new(expected_target),
                "unexpected target for {rel_link}"
            );
        }

        // Verify nested bundles and Mach-O executables were still codesign-verified.
        let verified_targets: BTreeSet<(String, bool)> = verifier
            .verify_calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(p, deep)| Some((p.file_name()?.to_str()?.to_owned(), *deep)))
            .collect();
        for expected in [
            ("Acme.app", true),
            ("AcmeHelper.app", true),
            ("AcmeHelper", false),
            ("AcmeShare.appex", true),
            ("AcmeShare", false),
            ("acme", false),
        ] {
            assert!(
                verified_targets.contains(&(expected.0.to_owned(), expected.1)),
                "missing expected codesign verify call {expected:?} in {verified_targets:?}"
            );
        }

        // Re-running the same order exercises live on-disk `walk_team_anchor_dir` idempotently.
        let out_again = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("idempotent re-verification with bounded resource symlinks must succeed");
        let receipt_again: AppInstallReceipt = serde_json::from_value(out_again).unwrap();
        assert_eq!(receipt_again.outcome, AppInstallOutcome::Unchanged);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn team_anchor_rejects_escaping_absolute_and_forbidden_resource_symlinks_including_apfs_mixed_case()
     {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let build_variant = |extra_dirs: &[&str],
                             extra_files: &[(&str, &[u8])],
                             extra_symlinks: &[(&str, &str)]|
         -> (Vec<u8>, String) {
            let outer_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#;
            let helper_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.helper</string>
  <key>CFBundleExecutable</key><string>AcmeHelper</string>
</dict></plist>"#;

            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                let file_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o644);
                let exec_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o755);

                for dir in [
                    "Acme.app/",
                    "Acme.app/Contents/",
                    "Acme.app/Contents/MacOS/",
                    "Acme.app/Contents/Resources/",
                    "Acme.app/Contents/Resources/sub/",
                    "Acme.app/Contents/Helpers/",
                    "Acme.app/Contents/Helpers/AcmeHelper.app/",
                    "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/",
                    "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/MacOS/",
                    "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/",
                    "Acme.app/Contents/PlugIns/",
                    "Acme.app/Contents/XPCServices/",
                ] {
                    zip.add_directory(dir, dir_opts).unwrap();
                }
                for dir in extra_dirs {
                    zip.add_directory(*dir, dir_opts).unwrap();
                }

                zip.start_file("Acme.app/Contents/Info.plist", file_opts)
                    .unwrap();
                zip.write_all(outer_plist.as_bytes()).unwrap();
                zip.start_file("Acme.app/Contents/MacOS/acme", exec_opts)
                    .unwrap();
                zip.write_all(&macho_stub(b"acme-main")).unwrap();
                zip.start_file("Acme.app/Contents/Resources/readme.txt", file_opts)
                    .unwrap();
                zip.write_all(b"readme").unwrap();

                zip.start_file(
                    "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Info.plist",
                    file_opts,
                )
                .unwrap();
                zip.write_all(helper_plist.as_bytes()).unwrap();
                zip.start_file(
                    "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/MacOS/AcmeHelper",
                    exec_opts,
                )
                .unwrap();
                zip.write_all(&macho_stub(b"acme-helper")).unwrap();
                zip.start_file(
                    "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/data.bin",
                    file_opts,
                )
                .unwrap();
                zip.write_all(b"data").unwrap();

                for (path, data) in extra_files {
                    zip.start_file(*path, file_opts).unwrap();
                    zip.write_all(data).unwrap();
                }
                for (link_path, target) in extra_symlinks {
                    zip.add_symlink(*link_path, *target, file_opts).unwrap();
                }
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        };

        let cases: Vec<(&'static str, Vec<u8>, String)> = vec![
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[("Acme.app/Contents/Resources/abs.bin", "/etc/passwd")],
                );
                ("outer_abs.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/abs.bin",
                        "/etc/passwd",
                    )],
                );
                ("nested_abs.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[("Acme.app/Contents/Resources/escape.bin", "../MacOS/acme")],
                );
                ("outer_escape_macos.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/Resources/sub/escape.bin",
                        "../../../etc/passwd",
                    )],
                );
                ("outer_escape_outside.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/escape.bin",
                        "../MacOS/AcmeHelper",
                    )],
                );
                ("nested_escape_macos.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/Resources/cross.bin",
                        "../../../../Resources/readme.txt",
                    )],
                );
                ("nested_escape_outer_resources.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[("Acme.app/Contents/MacOS/sneaky", "../MacOS/acme")],
                );
                ("top_macos_symlink.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/Helpers/sneaky",
                        "../Resources/readme.txt",
                    )],
                );
                ("top_helpers_symlink.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/PlugIns/sneaky",
                        "../Resources/readme.txt",
                    )],
                );
                ("top_plugins_symlink.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/XPCServices/sneaky",
                        "../Resources/readme.txt",
                    )],
                );
                ("top_xpc_symlink.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "Acme.app/Contents/Helpers/AcmeHelper.app/Contents/MacOS/sneaky",
                        "../MacOS/AcmeHelper",
                    )],
                );
                ("nested_macos_symlink.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[
                        "Acme.app/Contents/Helpers/not-a-bundle/",
                        "Acme.app/Contents/Helpers/not-a-bundle/Contents/",
                        "Acme.app/Contents/Helpers/not-a-bundle/Contents/Resources/",
                    ],
                    &[(
                        "Acme.app/Contents/Helpers/not-a-bundle/Contents/Resources/data.bin",
                        b"x",
                    )],
                    &[(
                        "Acme.app/Contents/Helpers/not-a-bundle/Contents/Resources/link",
                        "./data.bin",
                    )],
                );
                ("helpers_non_bundle_fake_resources.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[
                        "Acme.app/Contents/MacOS/Fake.app/",
                        "Acme.app/Contents/MacOS/Fake.app/Contents/",
                        "Acme.app/Contents/MacOS/Fake.app/Contents/Resources/",
                    ],
                    &[(
                        "Acme.app/Contents/MacOS/Fake.app/Contents/Resources/data.bin",
                        b"x",
                    )],
                    &[(
                        "Acme.app/Contents/MacOS/Fake.app/Contents/Resources/link",
                        "./data.bin",
                    )],
                );
                ("macos_fake_bundle_resources.zip", b, s)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[
                        ("Acme.app/Contents/Resources/a.bin", "b.bin"),
                        ("Acme.app/Contents/Resources/b.bin", "a.bin"),
                    ],
                );
                ("resources_cycle.zip", b, s)
            },
        ];

        let payloads: Arc<HashMap<&'static str, Vec<u8>>> = Arc::new(
            cases
                .iter()
                .map(|(name, bytes, _)| (*name, bytes.clone()))
                .collect(),
        );
        let app = Router::new().route(
            "/{name}",
            get({
                let payloads = Arc::clone(&payloads);
                move |axum::extract::Path(name): axum::extract::Path<String>| {
                    let payloads = Arc::clone(&payloads);
                    async move {
                        match payloads.get(name.as_str()) {
                            Some(bytes) => (StatusCode::OK, bytes.clone()),
                            None => (StatusCode::NOT_FOUND, Vec::new()),
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Acme.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        configure_acme_verifier(&verifier);
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert(
                "AcmeHelper.app".to_owned(),
                "com.example.acme.helper".to_owned(),
            );
            ids.insert(
                "AcmeHelper".to_owned(),
                "com.example.acme.helper".to_owned(),
            );
        }

        for (route, bytes, sha) in &cases {
            let order = acme_team_anchor_order(route, "1.0.0", COMMIT_V1, sha, bytes.len() as u64);
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err(&format!("{route} must fail closed"));
            assert_eq!(err.code(), error_code::ARCHIVE_INVALID, "{route}: {err}");
            assert!(!live_app.exists(), "{route} must not touch destination");
        }

        // Direct unit checks on APFS case-insensitive location helpers.
        let segs =
            |parts: &[&str]| -> Vec<String> { parts.iter().map(|s| (*s).to_owned()).collect() };
        assert_eq!(
            bundle_resources_root_len(&segs(&["contents", "resources", "model.bin"])),
            Some(2)
        );
        assert_eq!(
            bundle_resources_root_len(&segs(&[
                "CONTENTS",
                "HELPERS",
                "AcmeHelper.app",
                "contents",
                "RESOURCES",
                "model.bin",
            ])),
            Some(5)
        );
        assert_eq!(
            bundle_resources_root_len(&segs(&[
                "Contents",
                "PlugIns",
                "AcmeShare.appex",
                "Contents",
                "Resources",
                "sub",
                "icon.png",
            ])),
            Some(5)
        );
        assert_eq!(
            bundle_resources_root_len(&segs(&[
                "Contents",
                "Resources",
                "Nested.app",
                "Contents",
                "Resources",
                "model.bin",
            ])),
            Some(5)
        );
        for allowed_loc in [
            &["Contents", "Resources", "model.bin"][..],
            &["contents", "resources", "model.bin"][..],
            &[
                "Contents",
                "Helpers",
                "AcmeHelper.app",
                "Contents",
                "Resources",
                "model.bin",
            ][..],
            &[
                "CONTENTS",
                "HELPERS",
                "AcmeHelper.app",
                "contents",
                "RESOURCES",
                "model.bin",
            ][..],
            &[
                "Contents",
                "PlugIns",
                "AcmeShare.appex",
                "Contents",
                "Resources",
                "icon.png",
            ][..],
            &[
                "Contents",
                "XPCServices",
                "AcmeSvc.xpc",
                "Contents",
                "Resources",
                "schema.json",
            ][..],
        ] {
            assert!(
                !is_forbidden_team_anchor_symlink_location(&segs(allowed_loc)),
                "expected allowed resource symlink location {allowed_loc:?}"
            );
        }
        for forbidden_loc in [
            &["Contents", "Resources"][..],
            &["contents", "resources"][..],
            &[
                "Contents",
                "Helpers",
                "AcmeHelper.app",
                "Contents",
                "Resources",
            ][..],
            &[
                "Contents",
                "Helpers",
                "AcmeHelper.app",
                "Contents",
                "macos",
                "link",
            ][..],
            &[
                "Contents",
                "Helpers",
                "not-a-bundle",
                "Contents",
                "Resources",
                "link",
            ][..],
            &[
                "Contents",
                "MacOS",
                "Fake.app",
                "Contents",
                "Resources",
                "link",
            ][..],
            &[
                "Contents",
                "Resources",
                "Nested.app",
                "Contents",
                "macos",
                "link",
            ][..],
            &["Contents", "Resources", "Contents", "MacOS", "link"][..],
        ] {
            assert_eq!(
                bundle_resources_root_len(&segs(forbidden_loc)),
                None,
                "expected None resource root for {forbidden_loc:?}"
            );
            assert!(
                is_forbidden_team_anchor_symlink_location(&segs(forbidden_loc)),
                "expected forbidden symlink location {forbidden_loc:?}"
            );
        }

        // Direct on-disk `verify_team_anchor_bundle_tree` checks (including APFS mixed-case).
        let ok_mixed_outer = tmp.path().join("OkMixedOuter.app");
        fs::create_dir_all(ok_mixed_outer.join("contents/resources/weights")).unwrap();
        fs::write(
            ok_mixed_outer.join("contents/resources/weights/v1.bin"),
            b"ok",
        )
        .unwrap();
        symlink(
            "./weights/v1.bin",
            ok_mixed_outer.join("contents/resources/model.bin"),
        )
        .unwrap();
        verify_team_anchor_bundle_tree(
            &ok_mixed_outer,
            TRUSTED_TEAM_ID,
            verifier.as_ref(),
            &RunControls::default(),
        )
        .expect("mixed-case outer Contents/Resources symlink must pass tree verification");

        let ok_mixed_nested = tmp.path().join("OkMixedNested.app");
        fs::create_dir_all(
            ok_mixed_nested.join("CONTENTS/HELPERS/AcmeHelper.app/contents/RESOURCES/weights"),
        )
        .unwrap();
        fs::write(
            ok_mixed_nested
                .join("CONTENTS/HELPERS/AcmeHelper.app/contents/RESOURCES/weights/v1.bin"),
            b"ok",
        )
        .unwrap();
        symlink(
            "./weights/v1.bin",
            ok_mixed_nested.join("CONTENTS/HELPERS/AcmeHelper.app/contents/RESOURCES/model.bin"),
        )
        .unwrap();
        verify_team_anchor_bundle_tree(
            &ok_mixed_nested,
            TRUSTED_TEAM_ID,
            verifier.as_ref(),
            &RunControls::default(),
        )
        .expect("mixed-case nested Contents/Resources symlink must pass tree verification");

        for (idx, (dir_rel, link_rel, target)) in [
            (
                "Contents/Resources",
                "Contents/Resources/escape",
                "../MacOS/acme",
            ),
            (
                "Contents/Resources",
                "Contents/Resources/abs",
                "/etc/passwd",
            ),
            (
                "Contents/Helpers/AcmeHelper.app/Contents/Resources",
                "Contents/Helpers/AcmeHelper.app/Contents/Resources/escape",
                "../MacOS/AcmeHelper",
            ),
            (
                "Contents/Helpers/AcmeHelper.app/Contents/Resources",
                "Contents/Helpers/AcmeHelper.app/Contents/Resources/cross",
                "../../../../Resources/readme.txt",
            ),
            (
                "contents/resources",
                "contents/resources/escape",
                "../macos/acme",
            ),
            (
                "CONTENTS/HELPERS/AcmeHelper.app/contents/RESOURCES",
                "CONTENTS/HELPERS/AcmeHelper.app/contents/RESOURCES/escape",
                "../macos/AcmeHelper",
            ),
            ("contents/helpers", "contents/helpers/link", "../resources"),
            ("CONTENTS/PLUGINS", "CONTENTS/PLUGINS/link", "../resources"),
            (
                "Contents/xpcservices",
                "Contents/xpcservices/link",
                "../Resources",
            ),
            ("Contents", "Contents/Resources", "Frameworks"),
        ]
        .into_iter()
        .enumerate()
        {
            let bad_app = tmp.path().join(format!("BadOnDisk{idx}.app"));
            fs::create_dir_all(bad_app.join(dir_rel)).unwrap();
            symlink(target, bad_app.join(link_rel)).unwrap();
            let err = verify_team_anchor_bundle_tree(
                &bad_app,
                TRUSTED_TEAM_ID,
                verifier.as_ref(),
                &RunControls::default(),
            )
            .expect_err(&format!(
                "on-disk bad symlink {link_rel} -> {target} must fail recursive walk"
            ));
            assert_eq!(err.code(), error_code::VERIFY_FAILED, "{link_rel}: {err}");
        }

        server.abort();
    }

    #[test]
    fn team_anchor_bounded_macos_resource_symlink_classification_and_target_validation() {
        let segs =
            |parts: &[&str]| -> Vec<String> { parts.iter().map(|s| (*s).to_owned()).collect() };

        // Allowed outer and nested bundle locations.
        assert_eq!(
            bounded_macos_resource_symlink_bundle_prefix(&segs(&[
                "Contents",
                "MacOS",
                "shaders.metallib",
            ])),
            Some(&[][..])
        );
        assert_eq!(
            bounded_macos_resource_symlink_bundle_prefix(&segs(&[
                "Contents",
                "Helpers",
                "SampleHelper.app",
                "Contents",
                "MacOS",
                "model-assets",
            ])),
            Some(segs(&["Contents", "Helpers", "SampleHelper.app"]).as_slice())
        );
        assert_eq!(
            bounded_macos_resource_symlink_bundle_prefix(&segs(&[
                "Contents",
                "PlugIns",
                "SampleExt.appex",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ])),
            Some(segs(&["Contents", "PlugIns", "SampleExt.appex"]).as_slice())
        );
        assert_eq!(
            bounded_macos_resource_symlink_bundle_prefix(&segs(&[
                "Contents",
                "XPCServices",
                "SampleSvc.xpc",
                "Contents",
                "MacOS",
                "model-assets",
            ])),
            Some(segs(&["Contents", "XPCServices", "SampleSvc.xpc"]).as_slice())
        );
        assert_eq!(
            bounded_macos_resource_symlink_bundle_prefix(&segs(&[
                "Contents",
                "Library",
                "LoginItems",
                "SampleAgent.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ])),
            Some(segs(&["Contents", "Library", "LoginItems", "SampleAgent.app"]).as_slice())
        );

        // Disallowed locations (nested subdirs under MacOS, non-bundles, APFS mixed-case,
        // fake bundles under MacOS/_CodeSignature/Info.plist).
        for disallowed in [
            &["Contents", "MacOS", "sub", "shaders.metallib"][..],
            &[
                "Contents",
                "Helpers",
                "SampleHelper.app",
                "Contents",
                "MacOS",
                "sub",
                "shaders.metallib",
            ][..],
            &["contents", "MacOS", "shaders.metallib"][..],
            &["Contents", "macos", "shaders.metallib"][..],
            &[
                "CONTENTS",
                "Helpers",
                "SampleHelper.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "helpers",
                "SampleHelper.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "Helpers",
                "SampleHelper.app",
                "contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "Helpers",
                "SampleHelper.app",
                "Contents",
                "macos",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "Helpers",
                "not-a-bundle",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "Helpers",
                "not-a-bundle",
                "SampleHelper.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "MacOS",
                "Fake.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "macos",
                "Fake.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "_CodeSignature",
                "Fake.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "_codesignature",
                "Fake.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &[
                "Contents",
                "Info.plist",
                "Fake.app",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
            &["Fake.app", "Contents", "MacOS", "shaders.metallib"][..],
            &[
                "Contents",
                "Resources",
                "Contents",
                "MacOS",
                "shaders.metallib",
            ][..],
        ] {
            assert_eq!(
                bounded_macos_resource_symlink_bundle_prefix(&segs(disallowed)),
                None,
                "expected None bounded MacOS resource prefix for {disallowed:?}"
            );
        }

        // Leaf name safety checks.
        for ok_leaf in [
            "shaders.metallib",
            "model-assets",
            "weights_v1.bin",
            "model.mlmodelc",
        ] {
            assert!(
                is_safe_bounded_macos_resource_symlink_leaf(ok_leaf),
                "expected safe leaf {ok_leaf}"
            );
        }
        for bad_leaf in [
            "",
            ".",
            "..",
            ".hidden",
            "a..b",
            "Info.plist",
            "info.plist",
            "_CodeSignature",
            "_codesignature",
            "MacOS",
            "Resources",
            "Fake.app",
            "Fake.appex",
            "Fake.xpc",
            "Fake.framework",
            "has space",
        ] {
            assert!(
                !is_safe_bounded_macos_resource_symlink_leaf(bad_leaf),
                "expected unsafe leaf {bad_leaf}"
            );
        }

        // Non-team-anchor policy without opt-in must reject outer and nested Contents/MacOS symlinks.
        let strict_policy = InstallSymlinkPolicy::default();
        assert!(
            classify_allowed_install_symlink(
                &segs(&["Contents", "MacOS", "shaders.metallib"]),
                "../Resources/shaders.metallib",
                &strict_policy,
            )
            .is_err()
        );
        assert!(
            classify_allowed_install_symlink(
                &segs(&[
                    "Contents",
                    "Helpers",
                    "SampleHelper.app",
                    "Contents",
                    "MacOS",
                    "model-assets",
                ]),
                "../Resources/model-assets",
                &strict_policy,
            )
            .is_err()
        );

        // Team-anchor policy permits valid outer & nested bounded targets and rejects escaping ones.
        let team_policy = InstallSymlinkPolicy {
            allowed_resource_symlink_bundles: BTreeSet::new(),
            allow_framework_bundle_symlinks: true,
            allow_bundle_resources_symlinks: true,
            allow_team_anchor_macos_resource_symlinks: true,
        };
        assert!(matches!(
            classify_allowed_install_symlink(
                &segs(&["Contents", "MacOS", "shaders.metallib"]),
                "../Resources/shaders.metallib",
                &team_policy,
            ),
            Ok(DeferredSymlinkKind::BoundedResource {
                bundle_prefix,
                rel_resource,
                allow_data_dir: true,
            }) if bundle_prefix.is_empty() && rel_resource == "shaders.metallib"
        ));
        assert!(matches!(
            classify_allowed_install_symlink(
                &segs(&[
                    "Contents",
                    "Helpers",
                    "SampleHelper.app",
                    "Contents",
                    "MacOS",
                    "model-assets",
                ]),
                "../Resources/model-assets",
                &team_policy,
            ),
            Ok(DeferredSymlinkKind::BoundedResource {
                bundle_prefix,
                rel_resource,
                allow_data_dir: true,
            }) if bundle_prefix == segs(&["Contents", "Helpers", "SampleHelper.app"])
                && rel_resource == "model-assets"
        ));
        for bad_target in [
            "../MacOS/foo",
            "../Resources/../MacOS/foo",
            "/etc/passwd",
            "../Resources/",
            "../Resources/./foo",
            "../resources/shaders.metallib",
        ] {
            assert!(
                classify_allowed_install_symlink(
                    &segs(&["Contents", "MacOS", "shaders.metallib"]),
                    bad_target,
                    &team_policy,
                )
                .is_err(),
                "target {bad_target:?} must be rejected"
            );
        }

        // Direct on-disk `verify_bounded_resource_target` checks (outer & nested, file & pure-data dir).
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("SampleApp.app");
        fs::create_dir_all(app.join("Contents/Resources/model-assets/weights")).unwrap();
        fs::write(
            app.join("Contents/Resources/shaders.metallib"),
            b"MTLB-data",
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/shaders.metallib"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::write(
            app.join("Contents/Resources/model-assets/manifest.json"),
            br#"{"version":1}"#,
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/model-assets/manifest.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::write(
            app.join("Contents/Resources/model-assets/weights/layer0.bin"),
            b"tensor-bytes",
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/model-assets/weights/layer0.bin"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        verify_bounded_resource_target(
            &app,
            &[],
            "shaders.metallib",
            true,
            error_code::VERIFY_FAILED,
        )
        .expect("outer regular data file must pass");
        verify_bounded_resource_target(&app, &[], "model-assets", true, error_code::VERIFY_FAILED)
            .expect("outer pure-data directory must pass when allow_data_dir=true");
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "model-assets",
                false,
                error_code::VERIFY_FAILED,
            )
            .is_err(),
            "directory target must remain rejected when allow_data_dir=false"
        );

        // Executable file (0o755) target fails.
        let exec_file = app.join("Contents/Resources/run.sh");
        fs::write(&exec_file, b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&exec_file, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            verify_bounded_resource_target(&app, &[], "run.sh", true, error_code::VERIFY_FAILED)
                .is_err()
        );

        // Mach-O file target (even with 0o644) fails.
        let macho_file = app.join("Contents/Resources/payload.bin");
        fs::write(&macho_file, macho_stub(b"sneaky-macho")).unwrap();
        fs::set_permissions(&macho_file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "payload.bin",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        // Directory target containing a Mach-O fails.
        fs::create_dir_all(app.join("Contents/Resources/dir-with-macho/sub")).unwrap();
        fs::write(
            app.join("Contents/Resources/dir-with-macho/sub/bin.dat"),
            macho_stub(b"hidden-macho"),
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/dir-with-macho/sub/bin.dat"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "dir-with-macho",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        // Directory target containing an executable file fails.
        fs::create_dir_all(app.join("Contents/Resources/dir-with-exec/sub")).unwrap();
        let nested_exec = app.join("Contents/Resources/dir-with-exec/sub/helper.sh");
        fs::write(&nested_exec, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&nested_exec, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "dir-with-exec",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        // Directory target containing a nested symlink fails.
        fs::create_dir_all(app.join("Contents/Resources/dir-with-symlink/sub")).unwrap();
        symlink(
            "../../shaders.metallib",
            app.join("Contents/Resources/dir-with-symlink/sub/alias.bin"),
        )
        .unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "dir-with-symlink",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        // Intermediate symlink along target path fails.
        symlink("model-assets", app.join("Contents/Resources/model-alias")).unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "model-alias",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "model-alias/manifest.json",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        // Pure-data `.mlmodelc` subdirectory inside a target directory remains allowed.
        fs::create_dir_all(app.join("Contents/Resources/model-assets/encoder.mlmodelc")).unwrap();
        fs::write(
            app.join("Contents/Resources/model-assets/encoder.mlmodelc/model.mil"),
            b"coreml-program",
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/model-assets/encoder.mlmodelc/model.mil"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        verify_bounded_resource_target(&app, &[], "model-assets", true, error_code::VERIFY_FAILED)
            .expect("pure-data directory containing .mlmodelc subdir must pass");
        verify_bounded_resource_target(
            &app,
            &[],
            "model-assets/encoder.mlmodelc",
            true,
            error_code::VERIFY_FAILED,
        )
        .expect("direct .mlmodelc pure-data directory target must pass");

        // Nested bundle targets (`Fake.app`, `assets/Nested.app`, `assets/Nested.framework`)
        // fail closed even when containing only non-executable data files.
        fs::create_dir_all(app.join("Contents/Resources/Fake.app")).unwrap();
        fs::write(app.join("Contents/Resources/Fake.app/data.txt"), b"x").unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/Fake.app/data.txt"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            verify_bounded_resource_target(&app, &[], "Fake.app", true, error_code::VERIFY_FAILED,)
                .is_err()
        );
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "Fake.app/data.txt",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        fs::create_dir_all(app.join("Contents/Resources/assets-with-app/Nested.app")).unwrap();
        fs::write(
            app.join("Contents/Resources/assets-with-app/Nested.app/data.txt"),
            b"x",
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/assets-with-app/Nested.app/data.txt"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "assets-with-app",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "assets-with-app/Nested.app",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        fs::create_dir_all(app.join("Contents/Resources/assets-with-fw/Nested.framework")).unwrap();
        fs::write(
            app.join("Contents/Resources/assets-with-fw/Nested.framework/data.txt"),
            b"x",
        )
        .unwrap();
        fs::set_permissions(
            app.join("Contents/Resources/assets-with-fw/Nested.framework/data.txt"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            verify_bounded_resource_target(
                &app,
                &[],
                "assets-with-fw",
                true,
                error_code::VERIFY_FAILED,
            )
            .is_err()
        );

        // On-disk `verify_team_anchor_bundle_tree` must fail closed when a bundle with a bounded
        // `Contents/MacOS/<leaf>` symlink omits `CFBundleExecutable` (or leaves it empty) in
        // `Contents/Info.plist`.
        let verifier = FakeVerifier::new(tmp.path().join("Unused.app"));
        for (idx, plist_body) in [
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.missingexec</string>
</dict></plist>"#,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.emptyexec</string>
  <key>CFBundleExecutable</key><string></string>
</dict></plist>"#,
        ]
        .into_iter()
        .enumerate()
        {
            let missing_exec_app = tmp.path().join(format!("MissingExec{idx}.app"));
            fs::create_dir_all(missing_exec_app.join("Contents/MacOS")).unwrap();
            fs::create_dir_all(missing_exec_app.join("Contents/Resources")).unwrap();
            fs::write(missing_exec_app.join("Contents/Info.plist"), plist_body).unwrap();
            fs::write(
                missing_exec_app.join("Contents/Resources/shaders.metallib"),
                b"MTLB-data",
            )
            .unwrap();
            fs::set_permissions(
                missing_exec_app.join("Contents/Resources/shaders.metallib"),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            symlink(
                "../Resources/shaders.metallib",
                missing_exec_app.join("Contents/MacOS/shaders.metallib"),
            )
            .unwrap();
            let err = verify_team_anchor_bundle_tree(
                &missing_exec_app,
                TRUSTED_TEAM_ID,
                &verifier,
                &RunControls::default(),
            )
            .expect_err("bundle omitting CFBundleExecutable must fail closed");
            assert_eq!(err.code(), error_code::VERIFY_FAILED);
        }
    }

    #[tokio::test]
    async fn team_anchor_allows_bounded_macos_resource_file_and_data_dir_symlinks_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let outer_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.sample</string>
  <key>CFBundleExecutable</key><string>SampleApp</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#;
        let helper_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.sample.helper</string>
  <key>CFBundleExecutable</key><string>SampleHelper</string>
</dict></plist>"#;

        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            for dir in [
                "SampleApp.app/",
                "SampleApp.app/Contents/",
                "SampleApp.app/Contents/MacOS/",
                "SampleApp.app/Contents/Resources/",
                "SampleApp.app/Contents/Resources/model-assets/",
                "SampleApp.app/Contents/Resources/model-assets/weights/",
                "SampleApp.app/Contents/Helpers/",
                "SampleApp.app/Contents/Helpers/SampleHelper.app/",
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/",
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/",
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/",
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/",
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/coreml/",
            ] {
                zip.add_directory(dir, dir_opts).unwrap();
            }

            // Outer .app files + bounded resource file and pure-data directory symlinks.
            zip.start_file("SampleApp.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(outer_plist.as_bytes()).unwrap();
            zip.start_file("SampleApp.app/Contents/MacOS/SampleApp", exec_opts)
                .unwrap();
            zip.write_all(&macho_stub(b"sample-app-main")).unwrap();
            zip.start_file(
                "SampleApp.app/Contents/Resources/shaders.metallib",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"MTLB-outer-shaders").unwrap();
            zip.start_file(
                "SampleApp.app/Contents/Resources/model-assets/weights/encoder.bin",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"outer-encoder-weights").unwrap();
            zip.add_symlink(
                "SampleApp.app/Contents/MacOS/shaders.metallib",
                "../Resources/shaders.metallib",
                file_opts,
            )
            .unwrap();
            zip.add_symlink(
                "SampleApp.app/Contents/MacOS/model-assets",
                "../Resources/model-assets",
                file_opts,
            )
            .unwrap();

            // Nested helper .app with both a `.metallib` file symlink and a pure-data model
            // directory symlink under `Contents/MacOS/ -> ../Resources/`.
            zip.start_file(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Info.plist",
                file_opts,
            )
            .unwrap();
            zip.write_all(helper_plist.as_bytes()).unwrap();
            zip.start_file(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/SampleHelper",
                exec_opts,
            )
            .unwrap();
            zip.write_all(&macho_stub(b"sample-helper-main")).unwrap();
            zip.start_file(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/shaders.metallib",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"MTLB-helper-shaders").unwrap();
            zip.start_file(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/coreml/model.mil",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"compiled-model-program").unwrap();
            zip.start_file(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/coreml/weights.bin",
                file_opts,
            )
            .unwrap();
            zip.write_all(b"compiled-model-weights").unwrap();
            zip.add_symlink(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/shaders.metallib",
                "../Resources/shaders.metallib",
                file_opts,
            )
            .unwrap();
            zip.add_symlink(
                "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/model-assets",
                "../Resources/model-assets",
                file_opts,
            )
            .unwrap();

            zip.finish().unwrap();
        }
        let zip_bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&zip_bytes));
        let len = zip_bytes.len() as u64;

        let payload = Arc::new(zip_bytes);
        let app = Router::new().route(
            "/sample-app.zip",
            get(move || {
                let p = Arc::clone(&payload);
                async move { (StatusCode::OK, (*p).clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::clone(&requests),
        };

        let live_app = env.system_applications_dir.join("SampleApp.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert("SampleApp.app".to_owned(), "com.example.sample".to_owned());
            ids.insert("SampleApp".to_owned(), "com.example.sample".to_owned());
            ids.insert(
                "SampleHelper.app".to_owned(),
                "com.example.sample.helper".to_owned(),
            );
            ids.insert(
                "SampleHelper".to_owned(),
                "com.example.sample.helper".to_owned(),
            );
        }

        let order = AppInstallOrder {
            app: AppInstallTarget::parse("sample-app").expect("custom target"),
            source_commit: COMMIT_V1.into(),
            release_version: "1.0.0".into(),
            download_url: "https://releases.example.test/sample-app.zip".into(),
            allowed_download_hosts: vec!["releases.example.test".into()],
            expected_archive_sha256: sha,
            expected_archive_bytes: len,
            expected_bundle_id: "com.example.sample".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };

        let out = run_with_deps(
            &env,
            &fetcher,
            verifier.clone(),
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("team-anchor install with bounded MacOS resource symlinks must succeed");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.install_path, live_app.to_string_lossy());

        for (rel_link, expected_target) in [
            (
                "Contents/MacOS/shaders.metallib",
                "../Resources/shaders.metallib",
            ),
            ("Contents/MacOS/model-assets", "../Resources/model-assets"),
            (
                "Contents/Helpers/SampleHelper.app/Contents/MacOS/shaders.metallib",
                "../Resources/shaders.metallib",
            ),
            (
                "Contents/Helpers/SampleHelper.app/Contents/MacOS/model-assets",
                "../Resources/model-assets",
            ),
        ] {
            let link_path = live_app.join(rel_link);
            assert!(
                fs::symlink_metadata(&link_path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{rel_link} must be a symlink"
            );
            assert_eq!(
                fs::read_link(&link_path).unwrap(),
                Path::new(expected_target),
                "unexpected symlink target for {rel_link}"
            );
        }

        // Verify outer and nested bundles and executables were codesign-verified.
        let verified_targets: BTreeSet<(String, bool)> = verifier
            .verify_calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(p, deep)| Some((p.file_name()?.to_str()?.to_owned(), *deep)))
            .collect();
        for expected in [
            ("SampleApp.app", true),
            ("SampleApp", false),
            ("SampleHelper.app", true),
            ("SampleHelper", false),
        ] {
            assert!(
                verified_targets.contains(&(expected.0.to_owned(), expected.1)),
                "missing expected codesign verify call {expected:?} in {verified_targets:?}"
            );
        }

        // Re-running the same order exercises live on-disk `verify_team_anchor_bundle_tree` idempotently.
        let out_again = run_with_deps(
            &env,
            &fetcher,
            verifier,
            &serde_json::to_value(&order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("idempotent re-verification with bounded MacOS resource symlinks must succeed");
        let receipt_again: AppInstallReceipt = serde_json::from_value(out_again).unwrap();
        assert_eq!(receipt_again.outcome, AppInstallOutcome::Unchanged);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn team_anchor_rejects_unsafe_bounded_macos_resource_symlinks_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(&tmp);
        env.require_root_policy = false;
        write_team_anchor_policy(
            &env.state_dir,
            &format!(
                r#"
schema = 1
trusted_team_ids = ["{TRUSTED_TEAM_ID}"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
allowed_bundle_id_prefixes = ["com.example."]
"#
            ),
        );

        let build_variant = |extra_dirs: &[&str],
                             extra_files: &[(&str, &[u8], u32)],
                             extra_symlinks: &[(&str, &str)],
                             replace_helper_exec_with_symlink: bool|
         -> (Vec<u8>, String) {
            let outer_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.sample</string>
  <key>CFBundleExecutable</key><string>SampleApp</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
</dict></plist>"#;
            let helper_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.sample.helper</string>
  <key>CFBundleExecutable</key><string>SampleHelper</string>
</dict></plist>"#;

            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zip = ZipWriter::new(&mut cursor);
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                let file_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o644);
                let exec_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .unix_permissions(0o755);

                for dir in [
                    "SampleApp.app/",
                    "SampleApp.app/Contents/",
                    "SampleApp.app/Contents/MacOS/",
                    "SampleApp.app/Contents/Resources/",
                    "SampleApp.app/Contents/Helpers/",
                    "SampleApp.app/Contents/Helpers/SampleHelper.app/",
                    "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/",
                    "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/",
                    "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/",
                ] {
                    zip.add_directory(dir, dir_opts).unwrap();
                }
                for dir in extra_dirs {
                    zip.add_directory(*dir, dir_opts).unwrap();
                }

                zip.start_file("SampleApp.app/Contents/Info.plist", file_opts)
                    .unwrap();
                zip.write_all(outer_plist.as_bytes()).unwrap();
                zip.start_file("SampleApp.app/Contents/MacOS/SampleApp", exec_opts)
                    .unwrap();
                zip.write_all(&macho_stub(b"sample-app-main")).unwrap();
                zip.start_file("SampleApp.app/Contents/Resources/data.bin", file_opts)
                    .unwrap();
                zip.write_all(b"plain-data").unwrap();

                zip.start_file(
                    "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Info.plist",
                    file_opts,
                )
                .unwrap();
                zip.write_all(helper_plist.as_bytes()).unwrap();
                if !replace_helper_exec_with_symlink {
                    zip.start_file(
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/SampleHelper",
                        exec_opts,
                    )
                    .unwrap();
                    zip.write_all(&macho_stub(b"sample-helper-main")).unwrap();
                }
                zip.start_file(
                    "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/data.bin",
                    file_opts,
                )
                .unwrap();
                zip.write_all(b"helper-data").unwrap();

                for (path, data, mode) in extra_files {
                    let opts = SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .unix_permissions(*mode);
                    zip.start_file(*path, opts).unwrap();
                    zip.write_all(data).unwrap();
                }
                for (link_path, target) in extra_symlinks {
                    zip.add_symlink(*link_path, *target, file_opts).unwrap();
                }
                zip.finish().unwrap();
            }
            let bytes = cursor.into_inner();
            let sha = hex_digest(&Sha256::digest(&bytes));
            (bytes, sha)
        };

        let cases: Vec<(&'static str, Vec<u8>, String, &'static str)> = vec![
            {
                let (b, s) = build_variant(
                    &[],
                    &[(
                        "SampleApp.app/Contents/Resources/sneaky.metallib",
                        &macho_stub(b"macho-in-res"),
                        0o644,
                    )],
                    &[(
                        "SampleApp.app/Contents/MacOS/sneaky.metallib",
                        "../Resources/sneaky.metallib",
                    )],
                    false,
                );
                ("macho_file_target.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[(
                        "SampleApp.app/Contents/Resources/script.dat",
                        b"#!/bin/sh\necho hi\n",
                        0o755,
                    )],
                    &[(
                        "SampleApp.app/Contents/MacOS/script.dat",
                        "../Resources/script.dat",
                    )],
                    false,
                );
                ("exec_file_target.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/",
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/sub/",
                    ],
                    &[(
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/sub/hidden.bin",
                        &macho_stub(b"macho-in-dir"),
                        0o644,
                    )],
                    &[(
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/model-assets",
                        "../Resources/model-assets",
                    )],
                    false,
                );
                ("dir_with_macho.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/",
                    ],
                    &[(
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/run.sh",
                        b"#!/bin/sh\n",
                        0o755,
                    )],
                    &[(
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/model-assets",
                        "../Resources/model-assets",
                    )],
                    false,
                );
                ("dir_with_exec.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/",
                    ],
                    &[],
                    &[
                        (
                            "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/Resources/model-assets/nested-link",
                            "../data.bin",
                        ),
                        (
                            "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/model-assets",
                            "../Resources/model-assets",
                        ),
                    ],
                    false,
                );
                ("dir_with_symlink.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[("SampleApp.app/Contents/MacOS/escape1", "../MacOS/SampleApp")],
                    false,
                );
                ("escape_macos.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "SampleApp.app/Contents/MacOS/escape2",
                        "../Resources/../MacOS/SampleApp",
                    )],
                    false,
                );
                ("escape_traversal.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[("SampleApp.app/Contents/MacOS/escape3", "/etc/passwd")],
                    false,
                );
                ("escape_abs.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                let (b, s) = build_variant(
                    &["SampleApp.app/Contents/MacOS/sub/"],
                    &[],
                    &[(
                        "SampleApp.app/Contents/MacOS/sub/shaders.metallib",
                        "../../Resources/data.bin",
                    )],
                    false,
                );
                ("nested_under_macos.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                // Direct nested bundle target (`../Resources/Fake.app`) must fail closed.
                let (b, s) = build_variant(
                    &["SampleApp.app/Contents/Resources/Fake.app/"],
                    &[(
                        "SampleApp.app/Contents/Resources/Fake.app/data.txt",
                        b"plain-data",
                        0o644,
                    )],
                    &[(
                        "SampleApp.app/Contents/MacOS/model-assets",
                        "../Resources/Fake.app",
                    )],
                    false,
                );
                ("target_nested_app.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                // Directory target containing a nested `.app` must fail closed.
                let (b, s) = build_variant(
                    &[
                        "SampleApp.app/Contents/Resources/assets/",
                        "SampleApp.app/Contents/Resources/assets/Nested.app/",
                    ],
                    &[(
                        "SampleApp.app/Contents/Resources/assets/Nested.app/data.txt",
                        b"plain-data",
                        0o644,
                    )],
                    &[("SampleApp.app/Contents/MacOS/assets", "../Resources/assets")],
                    false,
                );
                ("dir_with_nested_app.zip", b, s, error_code::ARCHIVE_INVALID)
            },
            {
                // Directory target containing a nested `.framework` must fail closed.
                let (b, s) = build_variant(
                    &[
                        "SampleApp.app/Contents/Resources/assets/",
                        "SampleApp.app/Contents/Resources/assets/Nested.framework/",
                    ],
                    &[(
                        "SampleApp.app/Contents/Resources/assets/Nested.framework/data.txt",
                        b"plain-data",
                        0o644,
                    )],
                    &[("SampleApp.app/Contents/MacOS/assets", "../Resources/assets")],
                    false,
                );
                (
                    "dir_with_nested_framework.zip",
                    b,
                    s,
                    error_code::ARCHIVE_INVALID,
                )
            },
            {
                // Nested helper CFBundleExecutable replaced by a bounded resource symlink must
                // fail verification in `verify_team_anchor_bundle_tree`.
                let (b, s) = build_variant(
                    &[],
                    &[],
                    &[(
                        "SampleApp.app/Contents/Helpers/SampleHelper.app/Contents/MacOS/SampleHelper",
                        "../Resources/data.bin",
                    )],
                    true,
                );
                ("replace_helper_exec.zip", b, s, error_code::VERIFY_FAILED)
            },
        ];

        let payloads: Arc<HashMap<&'static str, Vec<u8>>> = Arc::new(
            cases
                .iter()
                .map(|(name, bytes, _, _)| (*name, bytes.clone()))
                .collect(),
        );
        let app = Router::new().route(
            "/{name}",
            get({
                let payloads = Arc::clone(&payloads);
                move |axum::extract::Path(name): axum::extract::Path<String>| {
                    let payloads = Arc::clone(&payloads);
                    async move {
                        match payloads.get(name.as_str()) {
                            Some(bytes) => (StatusCode::OK, bytes.clone()),
                            None => (StatusCode::NOT_FOUND, Vec::new()),
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fetcher = LocalHttpTestFetcher {
            base_url: format!("http://{addr}"),
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("SampleApp.app");
        let verifier = Arc::new(FakeVerifier::new(live_app.clone()));
        {
            let mut ids = verifier.custom_identifiers.lock().unwrap();
            ids.insert("SampleApp.app".to_owned(), "com.example.sample".to_owned());
            ids.insert("SampleApp".to_owned(), "com.example.sample".to_owned());
            ids.insert(
                "SampleHelper.app".to_owned(),
                "com.example.sample.helper".to_owned(),
            );
            ids.insert(
                "SampleHelper".to_owned(),
                "com.example.sample.helper".to_owned(),
            );
        }

        for (route, bytes, sha, expected_code) in &cases {
            let order = AppInstallOrder {
                app: AppInstallTarget::parse("sample-app").expect("custom target"),
                source_commit: COMMIT_V1.into(),
                release_version: "1.0.0".into(),
                download_url: format!("https://releases.example.test/{route}"),
                allowed_download_hosts: vec!["releases.example.test".into()],
                expected_archive_sha256: sha.clone(),
                expected_archive_bytes: bytes.len() as u64,
                expected_bundle_id: "com.example.sample".into(),
                expected_team_id: TRUSTED_TEAM_ID.into(),
                expected_cef_runtime: None,
                install_scope: MacAppInstallScope::Applications,
                restart_if_running: false,
            };
            let err = run_with_deps(
                &env,
                &fetcher,
                verifier.clone(),
                &serde_json::to_value(&order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect_err(&format!("{route} must fail closed"));
            assert_eq!(err.code(), *expected_code, "{route}: {err}");
            assert!(!live_app.exists(), "{route} must not touch destination");
        }

        server.abort();
    }
}
