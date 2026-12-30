//! `macos.ios_delivery`: generic, config-driven, fail-closed iOS artifact preparation and
//! pinned-device in-place delivery on a physical macOS delivery host.
//!
//! Runs strictly under the root system LaunchDaemon on a physical Mac with a valid root-owned
//! `ios-delivery.toml` policy (`kern.hv_vmm_present == 0`, consistent `LocalHostName` and
//! `hostname -s`), requires a distinct non-root `primary_user` holding the active GUI Aqua
//! console session, and drops privileges via `/bin/launchctl asuser` and
//! `/usr/bin/sudo -n -H -u #<uid> -- /usr/bin/env -i ...` before running any Python or Apple tool.
//!
//! Zero-trust boundary:
//! - Hub orders carry ONLY opaque `(target_id, device_alias)`, repository/commit provenance, and
//!   verified digests — never Team IDs, UDIDs, CoreDevice IDs, bundle IDs, entitlements,
//!   provisioning profile paths, or extension specs.
//! - All policy enforcement, extension validation, and `app-spec.json` synthesis read exclusively
//!   from root-owned local `ios-delivery.toml`.
//! - State, locks, and monotonic build ledgers are isolated per `(target_id, device_alias)` under
//!   `<state_dir>/ios-delivery/<target_id>/<device_alias>/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_bulk::code;
use orbit_bulk::staging::Stored;
use orbit_proto::ActionError;
use orbit_proto::ios_delivery::{
    CLEANUP_MARGIN, IosDeliveryOrder, IosDeliveryReceipt, IosDeliveryStatus, IosObjectInput,
    MAX_EVIDENCE_BYTES, MAX_UNSIGNED_ARCHIVE_BYTES, error_code, is_valid_marketing_version,
    is_valid_release_id_for, parse_build_number,
};
use orbit_proto::macos_signing::{Sha256Hex, TargetId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use zip::CompressionMethod;
use zip::read::{ArchiveOffset, Config as ZipConfig, ZipArchive, ZipReadOptions};

#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_app_sign as app_sign;
#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_policy_config as policy_config;
#[cfg(target_os = "macos")]
use crate::macos::app_sign;
#[cfg(target_os = "macos")]
use crate::macos::policy_config;

use app_sign::{
    CHMOD_PATH, CP_PATH, DITTO_PATH, LAUNCHCTL_PATH, MKDIR_PATH, ObjectChannel, PLUTIL_PATH,
    RunControls, SigningScratch, SigningUser, ToolOutput, ToolRunError, ToolRunner, bounded_label,
    build_tool_argv, check_not_fenced, current_effective_uid, hex_digest, is_arm64_macho,
    is_keychain_interaction_refused, is_macho_header, parse_top_level_plist_values, sanitize_error,
    u32_le,
};
use policy_config::{
    IosAppPolicy, IosDeliveryDevice, IosDeliveryPolicy, IosExtensionPolicy,
    SAFARI_WEB_EXTENSION_POINT,
};

/// Fixed system tool paths on the delivery Mac. No `PATH` lookup, no shell, no caller override.
pub(crate) const PYTHON3_PATH: &str = "/usr/local/bin/python3";
pub(crate) const SYSCTL_PATH: &str = "/usr/sbin/sysctl";
pub(crate) const SCUTIL_PATH: &str = "/usr/sbin/scutil";
pub(crate) const HOSTNAME_PATH: &str = "/bin/hostname";

/// Embedded trusted generic `ios_release.py` compiled into `orbit-agent`.
pub(crate) const EMBEDDED_IOS_RELEASE_PY: &str = include_str!("ios_release.py");

/// Bounded timeouts for individual host tool invocations.
const QUICK_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const STATUS_TIMEOUT: Duration = Duration::from_secs(90);
const DITTO_TIMEOUT: Duration = Duration::from_secs(120);

/// Archive and plist inspection bounds.
const MAX_UNSIGNED_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_UNSIGNED_ENTRIES: usize = 8192;
const MAX_CENTRAL_DIR_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;
const LEDGER_SCHEMA_VERSION: u32 = 1;
const SPEC_SCHEMA_VERSION: u32 = 1;
const EVIDENCE_SCHEMA: &str = "orbit-ios-unsigned-release-evidence/1";
const RESULT_SCHEMA: &str = "orbit-ios-delivery-result/1";

/// Process-wide per-`(target_id, device_alias)` active delivery registry.
static ACTIVE_DELIVERIES: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

struct ActiveDeliveryGuard {
    key: (String, String),
}

impl ActiveDeliveryGuard {
    fn try_acquire(target_id: &str, device_alias: &str) -> Result<Self, ActionError> {
        let key = (target_id.to_owned(), device_alias.to_owned());
        let mut guard = ACTIVE_DELIVERIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.insert(key.clone()) {
            return Err(ActionError::coded(
                error_code::BUSY,
                "another macos.ios_delivery operation is already active for this target and device",
            ));
        }
        Ok(Self { key })
    }
}

impl Drop for ActiveDeliveryGuard {
    fn drop(&mut self) {
        let mut guard = ACTIVE_DELIVERIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&self.key);
    }
}

/// Host identity and session state inspected before touching host state or Apple tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostState {
    node: String,
    is_macos: bool,
    effective_uid: u32,
    console_uid: Option<u32>,
    primary_user: Option<SigningUser>,
    delivery_policy: Option<IosDeliveryPolicy>,
    #[cfg(test)]
    simulate_unprivileged_fs: bool,
}

impl HostState {
    /// Snapshots and validates live host state directly from the OS (`geteuid(2)`,
    /// `cfg!(target_os = "macos")`, and root-owned `ios-delivery.toml`), enforcing actual
    /// effective UID 0 with a distinct active non-root `primary_user`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn from_live_host(
        node: String,
        state_dir: &Path,
        console_uid: Option<u32>,
        primary_user: Option<SigningUser>,
    ) -> Result<Self, ActionError> {
        let delivery_policy = policy_config::load_ios_delivery(state_dir).map_err(|err| {
            ActionError::coded(
                error_code::HOST_REFUSED,
                format!("invalid local ios-delivery.toml policy: {err}"),
            )
        })?;
        let state = Self {
            node,
            is_macos: cfg!(target_os = "macos"),
            effective_uid: current_effective_uid(),
            console_uid,
            primary_user,
            delivery_policy,
            #[cfg(test)]
            simulate_unprivileged_fs: false,
        };
        authorize_host(&state)?;
        Ok(state)
    }
}

/// Validates host OS, root-owned `ios-delivery.toml` policy, actual root daemon execution
/// (`effective_uid == 0`), distinct non-root `primary_user`, and active GUI console session.
pub(crate) fn authorize_host(
    state: &HostState,
) -> Result<(&SigningUser, &IosDeliveryPolicy), ActionError> {
    if !state.is_macos {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.ios_delivery runs on macOS only",
        ));
    }
    if state.node.trim().is_empty() {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.ios_delivery requires an enrolled node name",
        ));
    }
    let Some(policy) = state.delivery_policy.as_ref() else {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!(
                "macos.ios_delivery requires a root-owned ios-delivery.toml policy on node {}",
                state.node
            ),
        ));
    };
    #[cfg(not(test))]
    {
        let actual_euid = current_effective_uid();
        if actual_euid != 0 {
            return Err(ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                format!(
                    "macos.ios_delivery requires the root LaunchDaemon (effective uid 0), refusing agent uid {actual_euid}"
                ),
            ));
        }
    }
    if state.effective_uid != 0 {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            format!(
                "macos.ios_delivery requires the root LaunchDaemon (effective uid 0), refusing agent uid {}",
                state.effective_uid
            ),
        ));
    }
    let Some(user) = state.primary_user.as_ref() else {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "configured unprivileged primary_user is required; root iOS signing is refused",
        ));
    };
    if user.uid == 0 || user.name.is_empty() || !user.home.is_absolute() {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "primary_user must resolve to a valid non-root account with an absolute home directory",
        ));
    }
    if state.console_uid != Some(user.uid) {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "configured primary_user is not the active logged-in GUI console user",
        ));
    }
    Ok((user, policy))
}

/// Resolves `(app, device)` strictly from local root-owned `ios-delivery.toml` and verifies
/// device authorization (and repository authorization on `Prepare`, baseline floor on `Deliver`).
fn resolve_policy_target<'a>(
    policy: &'a IosDeliveryPolicy,
    order: &IosDeliveryOrder,
) -> Result<(&'a IosAppPolicy, &'a IosDeliveryDevice), ActionError> {
    let target_id = order.target_id().as_str();
    let device_alias = order.device_alias();
    let Some(app) = policy.app(target_id) else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("target_id {target_id:?} is not declared in local ios-delivery.toml"),
        ));
    };
    if !app.allowed_devices.iter().any(|d| d == device_alias) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("device_alias {device_alias:?} is not authorized for target {target_id:?}"),
        ));
    }
    let Some(device) = policy.device(device_alias) else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("device_alias {device_alias:?} is not declared in local ios-delivery.toml"),
        ));
    };
    match order {
        IosDeliveryOrder::Prepare { repository, .. } => {
            if !app.allowed_repositories.iter().any(|r| r == repository) {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "repository {repository:?} is not in allowed_repositories for target {target_id:?}"
                    ),
                ));
            }
        }
        IosDeliveryOrder::Deliver { build_number, .. } => {
            let parsed = parse_build_number(build_number).ok_or_else(|| {
                ActionError::coded(
                    error_code::VALIDATION_FAILED,
                    "build_number must be a positive base-10 decimal integer",
                )
            })?;
            if parsed <= app.baseline_build_number {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "build_number {parsed} must strictly exceed baseline_build_number {}",
                        app.baseline_build_number
                    ),
                ));
            }
        }
    }
    Ok((app, device))
}

/// Shared execution context for fixed system tools run as `primary_user` via mandatory privilege
/// drop and strict phase deadline enforcement.
#[derive(Clone, Copy)]
struct ToolContext<'a> {
    runner: &'a dyn ToolRunner,
    user: &'a SigningUser,
    tmp_dir: &'a Path,
    work_deadline: Instant,
    controls: &'a RunControls,
}

impl ToolContext<'_> {
    fn remaining_budget(self) -> Result<Duration, ActionError> {
        check_not_fenced(self.controls)?;
        if let Some(expires_at) = self.controls.expires_at {
            let now = Utc::now();
            let remaining_wall = (expires_at - now)
                .to_std()
                .unwrap_or(Duration::ZERO)
                .saturating_sub(CLEANUP_MARGIN);
            if remaining_wall.is_zero() {
                return Err(ActionError::coded(
                    "operation.expired",
                    "ios delivery order reached cleanup margin before completion",
                ));
            }
            let local = self.work_deadline.saturating_duration_since(Instant::now());
            let capped = local.min(remaining_wall);
            if capped.is_zero() {
                return Err(ActionError::coded(
                    "operation.expired",
                    "ios delivery phase work budget exhausted",
                ));
            }
            return Ok(capped);
        }
        let local = self.work_deadline.saturating_duration_since(Instant::now());
        if local.is_zero() {
            return Err(ActionError::coded(
                "operation.expired",
                "ios delivery phase work budget exhausted",
            ));
        }
        Ok(local)
    }

    fn run_raw(
        self,
        tool: &str,
        args: &[&str],
        max_timeout: Duration,
        failure_code: &'static str,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        let budget = self.remaining_budget()?;
        let timeout = max_timeout.min(budget).max(Duration::from_secs(1));
        let argv = build_tool_argv(self.user, self.tmp_dir, tool, args);
        self.runner.run(&argv, timeout).map_err(|err| match err {
            ToolRunError::Cancelled => orbit_proto::rpc::cancelled(),
            ToolRunError::Failed(detail) => {
                ActionError::coded(failure_code, format!("{context}: {detail}"))
            }
        })
    }

    fn run(
        self,
        tool: &str,
        args: &[&str],
        max_timeout: Duration,
        failure_code: &'static str,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        let out = self.run_raw(tool, args, max_timeout, failure_code, context)?;
        if out.success {
            return Ok(out);
        }
        let code = out
            .code
            .map_or_else(|| "signal".to_owned(), |c| c.to_string());
        if is_keychain_interaction_refused(&out) {
            return Err(ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                format!(
                    "{context} failed: non-interactive keychain access unavailable (exit status {code})"
                ),
            ));
        }
        Err(ActionError::coded(
            failure_code,
            format!("{context} failed (exit status {code})"),
        ))
    }
}

/// Proves the live execution context is a physical Mac (not a VM) inside `primary_user`'s active
/// Aqua GUI session before touching iOS delivery state or Apple tools.
fn verify_physical_delivery_host(tools: ToolContext<'_>) -> Result<(), ActionError> {
    let manager = tools.run(
        LAUNCHCTL_PATH,
        &["managername"],
        QUICK_TOOL_TIMEOUT,
        error_code::SESSION_UNAVAILABLE,
        "launchctl managername",
    )?;
    if manager.stdout.trim() != "Aqua" {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "primary_user does not have an active Aqua GUI session",
        ));
    }

    let hv = tools.run(
        SYSCTL_PATH,
        &["-n", "kern.hv_vmm_present"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "sysctl kern.hv_vmm_present",
    )?;
    if hv.stdout.trim() != "0" {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.ios_delivery refuses to execute inside a virtual machine",
        ));
    }

    let local_host = tools.run(
        SCUTIL_PATH,
        &["--get", "LocalHostName"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "scutil LocalHostName",
    )?;
    let local_name = local_host.stdout.trim();
    if local_name.is_empty() {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "LocalHostName must be non-empty on physical delivery host",
        ));
    }

    let short_host = tools.run(
        HOSTNAME_PATH,
        &["-s"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "hostname -s",
    )?;
    let short_name = short_host.stdout.trim();
    if short_name.is_empty() || !local_name.eq_ignore_ascii_case(short_name) {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "LocalHostName and hostname -s must be non-empty and consistent on physical delivery host",
        ));
    }
    Ok(())
}

// ---- Per-(target_id, device_alias) ledger & immutable retention -------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DeliveryLedger {
    schema: u32,
    high_water_build: u64,
    #[serde(default)]
    releases: BTreeMap<String, ReleaseRecord>,
}

impl DeliveryLedger {
    fn new(baseline_build_number: u64) -> Self {
        Self {
            schema: LEDGER_SCHEMA_VERSION,
            high_water_build: baseline_build_number,
            releases: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReleaseRecord {
    release_id: String,
    repository: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
    build_number: u64,
    #[serde(default)]
    prepare_step: u64,
    #[serde(default)]
    prepared: Option<PreparedRecord>,
    #[serde(default)]
    delivery: DeliveryState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PreparedRecord {
    marketing_version: String,
    unsigned_sha256: String,
    unsigned_bytes: u64,
    evidence_sha256: String,
    evidence_bytes: u64,
    ci_unsigned_sha256: String,
    build_host: String,
    prepared_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum DeliveryState {
    #[default]
    NotStarted,
    InProgress {
        started_at: DateTime<Utc>,
        build_number: u64,
        unsigned_sha256: String,
        evidence_sha256: String,
    },
    Completed {
        status: IosDeliveryStatus,
        marketing_version: String,
        build_number: u64,
        unsigned_sha256: String,
        evidence_sha256: String,
        signed_sha256: Option<String>,
        completed_at: DateTime<Utc>,
    },
}

struct DeliveryOwnerLock {
    file: fs::File,
}

impl Drop for DeliveryOwnerLock {
    fn drop(&mut self) {
        // SAFETY: `self.file` is a valid open file descriptor exclusively owned by `self`.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Private root-owned storage under `<state_dir>/ios-delivery/<target_id>/<device_alias>/`.
struct DeliveryStore {
    root: PathBuf,
    releases_dir: PathBuf,
    ledger_path: PathBuf,
    owner_lock_path: PathBuf,
    target_id: TargetId,
}

impl DeliveryStore {
    fn open(
        state_dir: &Path,
        target_id: &TargetId,
        device_alias: &str,
    ) -> Result<Self, ActionError> {
        let base = state_dir.join("ios-delivery");
        let target_root = base.join(target_id.as_str());
        let root = target_root.join(device_alias);
        let releases_dir = root.join("releases");
        let ledger_path = root.join("ledger.json");
        let owner_lock_path = root.join("owner.lock");
        ensure_private_dir(&base, error_code::PREPARE_FAILED)?;
        ensure_private_dir(&target_root, error_code::PREPARE_FAILED)?;
        ensure_private_dir(&root, error_code::PREPARE_FAILED)?;
        ensure_private_dir(&releases_dir, error_code::PREPARE_FAILED)?;
        Ok(Self {
            root,
            releases_dir,
            ledger_path,
            owner_lock_path,
            target_id: target_id.clone(),
        })
    }

    fn try_acquire_owner_lock(&self) -> Result<DeliveryOwnerLock, ActionError> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.owner_lock_path)
            .map_err(|_| {
                ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "failed to open private ios-delivery owner lock file",
                )
            })?;
        let meta = file.metadata().map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to stat ios-delivery owner lock file",
            )
        })?;
        if !meta.file_type().is_file() || meta.nlink() != 1 {
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "refused unsafe ios-delivery owner lock file",
            ));
        }
        app_sign::fchmod_fd(file.as_fd(), 0o600).map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to lock down ios-delivery owner lock file",
            )
        })?;
        // SAFETY: `file` is a valid open file descriptor owned by this function.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Err(ActionError::coded(
                    error_code::BUSY,
                    "another active macos.ios_delivery owner holds the target/device lock",
                ));
            }
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to acquire ios-delivery ownership lock",
            ));
        }
        Ok(DeliveryOwnerLock { file })
    }

    fn load_ledger(
        &self,
        baseline_build_number: u64,
        err_code: &'static str,
    ) -> Result<DeliveryLedger, ActionError> {
        match open_regular_nofollow(&self.ledger_path, 4 * 1024 * 1024) {
            Ok(bytes) => {
                let mut ledger: DeliveryLedger = serde_json::from_slice(&bytes).map_err(|_| {
                    ActionError::coded(err_code, "ios delivery ledger is corrupted")
                })?;
                if ledger.schema != LEDGER_SCHEMA_VERSION {
                    return Err(ActionError::coded(
                        err_code,
                        "ios delivery ledger schema version is unsupported",
                    ));
                }
                if ledger.high_water_build < baseline_build_number {
                    ledger.high_water_build = baseline_build_number;
                }
                Ok(ledger)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Ok(DeliveryLedger::new(baseline_build_number))
            }
            Err(_) => Err(ActionError::coded(
                err_code,
                "failed to read ios delivery ledger safely",
            )),
        }
    }

    fn save_ledger(
        &self,
        ledger: &DeliveryLedger,
        err_code: &'static str,
    ) -> Result<(), ActionError> {
        let bytes = serde_json::to_vec_pretty(ledger)
            .map_err(|_| ActionError::coded(err_code, "failed to serialize ios delivery ledger"))?;
        write_atomic_file(&self.root, &self.ledger_path, &bytes, 0o600)
            .map_err(|_| ActionError::coded(err_code, "failed to persist ios delivery ledger"))
    }

    fn release_dir(&self, release_id: &str, source_commit: &str) -> Result<PathBuf, ActionError> {
        if !is_valid_release_id_for(release_id, &self.target_id, source_commit) {
            return Err(ActionError::coded(
                error_code::VALIDATION_FAILED,
                "invalid release_id for retention path",
            ));
        }
        Ok(self.releases_dir.join(release_id))
    }

    fn retain_prepared(
        &self,
        release_id: &str,
        source_commit: &str,
        unsigned_zip: &[u8],
        evidence_json: &[u8],
    ) -> Result<(), ActionError> {
        let dir = self.release_dir(release_id, source_commit)?;
        ensure_private_dir(&dir, error_code::PREPARE_FAILED)?;
        write_atomic_file(&dir, &dir.join("unsigned.zip"), unsigned_zip, 0o400).map_err(|_| {
            ActionError::coded(error_code::PREPARE_FAILED, "failed to retain unsigned zip")
        })?;
        write_atomic_file(&dir, &dir.join("evidence.json"), evidence_json, 0o400).map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to retain release evidence",
            )
        })
    }

    fn load_retained_verified(
        &self,
        release_id: &str,
        source_commit: &str,
        expected_unsigned_sha256: &str,
        expected_unsigned_bytes: u64,
        expected_evidence_sha256: &str,
        expected_evidence_bytes: u64,
    ) -> Result<(Vec<u8>, Vec<u8>), ActionError> {
        let dir = self.release_dir(release_id, source_commit)?;
        let unsigned = open_regular_nofollow(&dir.join("unsigned.zip"), MAX_UNSIGNED_ARCHIVE_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::EVIDENCE_INVALID,
                    "retained unsigned release archive is missing or unsafe",
                )
            })?;
        if unsigned.len() as u64 != expected_unsigned_bytes
            || hex_digest(&Sha256::digest(&unsigned)) != expected_unsigned_sha256
        {
            return Err(ActionError::coded(
                error_code::EVIDENCE_INVALID,
                "retained unsigned release archive digest or size mismatch",
            ));
        }
        let evidence = open_regular_nofollow(&dir.join("evidence.json"), MAX_EVIDENCE_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::EVIDENCE_INVALID,
                    "retained release evidence is missing or unsafe",
                )
            })?;
        if evidence.len() as u64 != expected_evidence_bytes
            || hex_digest(&Sha256::digest(&evidence)) != expected_evidence_sha256
        {
            return Err(ActionError::coded(
                error_code::EVIDENCE_INVALID,
                "retained release evidence digest or size mismatch",
            ));
        }
        Ok((unsigned, evidence))
    }
}

fn ensure_private_dir(path: &Path, err_code: &'static str) -> Result<(), ActionError> {
    if !path.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| {
                ActionError::coded(err_code, "failed to create private ios-delivery directory")
            })?;
    }
    let fd = app_sign::open_dir_nofollow(path).map_err(|_| {
        ActionError::coded(err_code, "refused symlinked ios-delivery state directory")
    })?;
    app_sign::fchmod_fd(fd.as_fd(), 0o700).map_err(|_| {
        ActionError::coded(err_code, "failed to lock down ios-delivery state directory")
    })
}

fn open_regular_nofollow(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    if meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "hardlinked file refused",
        ));
    }
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds byte limit",
        ));
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if (buf.len() as u64).saturating_add(n as u64) > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file grew past byte limit",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

fn write_atomic_file(dir: &Path, dest: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix(".ios-delivery-tmp-")
        .tempfile_in(dir)?;
    tmp.as_file().write_all(data)?;
    tmp.as_file().sync_all()?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

/// Verifies `<app.bundle_name>` is a real directory and returns verified non-symlink single-link
/// paths for the outer `Info.plist` and every declared `PlugIns/<ext.bundle_name>/Info.plist`.
fn verify_extracted_plist_paths(
    work_dir: &Path,
    app: &IosAppPolicy,
) -> Result<(PathBuf, PathBuf, Vec<PathBuf>), ActionError> {
    let app_dir = work_dir.join(&app.bundle_name);
    let app_meta = fs::symlink_metadata(&app_dir).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "extracted unsigned archive is missing expected .app directory",
        )
    })?;
    if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "refused symlinked or non-directory .app in prepare workdir",
        ));
    }

    let outer_plist = app_dir.join("Info.plist");
    verify_regular_single_link_file(&outer_plist, "outer Info.plist")?;

    let mut ext_plists = Vec::with_capacity(app.extensions.len());
    if !app.extensions.is_empty() {
        let plugins_dir = app_dir.join("PlugIns");
        let plugins_meta = fs::symlink_metadata(&plugins_dir).map_err(|_| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "extracted bundle is missing required PlugIns directory",
            )
        })?;
        if plugins_meta.file_type().is_symlink() || !plugins_meta.is_dir() {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "refused symlinked or non-directory PlugIns in prepare workdir",
            ));
        }
        for ext in &app.extensions {
            let ext_dir = plugins_dir.join(&ext.bundle_name);
            let ext_meta = fs::symlink_metadata(&ext_dir).map_err(|_| {
                ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "extracted bundle is missing declared .appex directory",
                )
            })?;
            if ext_meta.file_type().is_symlink() || !ext_meta.is_dir() {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "refused symlinked or non-directory .appex in prepare workdir",
                ));
            }
            let ext_plist = ext_dir.join("Info.plist");
            verify_regular_single_link_file(&ext_plist, "extension Info.plist")?;
            ext_plists.push(ext_plist);
        }
    }
    Ok((app_dir, outer_plist, ext_plists))
}

fn verify_regular_single_link_file(path: &Path, label: &str) -> Result<(), ActionError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            format!("extracted bundle is missing {label}"),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("refused symlinked or non-regular {label} in prepare workdir"),
        ));
    }
    Ok(())
}

// ---- Embedded `ios_release.py` staging, spec synthesis & output parsing -----

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeliveryStatusSnapshot {
    installed_version: Option<String>,
    installed_build: Option<u64>,
    ledger_high_water_build: Option<u64>,
    last_verified_install_build: Option<u64>,
    last_verified_install_unsigned_sha: Option<String>,
    last_good_signed_build: Option<u64>,
    last_good_signed_unsigned_sha: Option<String>,
    pending_install_build: Option<u64>,
    pending_install_unsigned_sha: Option<String>,
}

fn stage_embedded_ios_release_py(
    scratch: &SigningScratch,
    err_code: &'static str,
) -> Result<PathBuf, ActionError> {
    let mut file = scratch
        .create_in_file("ios_release.py")
        .map_err(|err| ActionError::coded(err_code, err))?;
    file.write_all(EMBEDDED_IOS_RELEASE_PY.as_bytes())
        .map_err(|_| ActionError::coded(err_code, "failed to stage embedded ios_release.py"))?;
    scratch
        .seal_in_file_fd(&file)
        .map_err(|err| ActionError::coded(err_code, err))?;
    Ok(scratch.in_file_path("ios_release.py"))
}

/// Synthesizes root-owned immutable `in/app-spec.json` strictly from local `ios-delivery.toml`.
fn stage_app_spec_json(
    scratch: &SigningScratch,
    policy: &IosDeliveryPolicy,
    device_alias: &str,
    device: &IosDeliveryDevice,
    app: &IosAppPolicy,
    err_code: &'static str,
) -> Result<PathBuf, ActionError> {
    let extensions: Vec<Value> = app
        .extensions
        .iter()
        .map(|ext| {
            json!({
                "bundle_name": ext.bundle_name,
                "bundle_id": ext.bundle_id,
                "executable_name": ext.executable_name,
                "extension_point": ext.extension_point,
                "profile_path": ext.profile_path,
                "xcent_path": ext.xcent_path,
                "required_app_groups": ext.required_app_groups,
                "required_keychain_access_groups": ext.required_keychain_access_groups,
                "requires_autofill_credential_provider": ext.requires_autofill_credential_provider,
                "allowed_resource_bundles": ext.allowed_resource_bundles,
                "allowed_safari_js": ext.allowed_safari_js,
            })
        })
        .collect();

    let spec = json!({
        "schema": SPEC_SCHEMA_VERSION,
        "identity": {
            "team_id": policy.identity.team_id,
            "certificate_class": policy.identity.certificate_class,
            "config_dir": policy.identity.config_dir,
        },
        "device": {
            "alias": device_alias,
            "name": device.name,
            "udid": device.udid,
            "coredevice_id": device.coredevice_id,
        },
        "app": {
            "id": app.id,
            "allowed_repositories": app.allowed_repositories,
            "bundle_name": app.bundle_name,
            "bundle_id": app.bundle_id,
            "executable_name": app.executable_name,
            "commit_plist_key": app.commit_plist_key,
            "baseline_build_number": app.baseline_build_number,
            "profile_path": app.profile_path,
            "xcent_path": app.xcent_path,
            "required_app_groups": app.required_app_groups,
            "required_keychain_access_groups": app.required_keychain_access_groups,
            "requires_autofill_credential_provider": app.requires_autofill_credential_provider,
            "required_associated_domains": app.required_associated_domains,
            "allowed_embedded_frameworks": app.allowed_embedded_frameworks,
            "extra_required_plist_values": app.extra_required_plist_values,
            "extensions": extensions,
        }
    });

    let bytes = serde_json::to_vec_pretty(&spec)
        .map_err(|_| ActionError::coded(err_code, "failed to serialize app-spec.json"))?;
    let mut file = scratch
        .create_in_file("app-spec.json")
        .map_err(|err| ActionError::coded(err_code, err))?;
    file.write_all(&bytes)
        .map_err(|_| ActionError::coded(err_code, "failed to stage app-spec.json"))?;
    scratch
        .seal_in_file_fd(&file)
        .map_err(|err| ActionError::coded(err_code, err))?;
    Ok(scratch.in_file_path("app-spec.json"))
}

fn run_ios_release_status(
    tools: ToolContext<'_>,
    script_path: &Path,
    spec_path: &Path,
) -> Result<DeliveryStatusSnapshot, ActionError> {
    let script_str = path_str(script_path, error_code::PREPARE_FAILED)?;
    let spec_str = path_str(spec_path, error_code::PREPARE_FAILED)?;
    let spec_arg = format!("--spec-json={spec_str}");
    let args = ["-I", script_str, "status", spec_arg.as_str()];
    let out = tools.run_raw(
        PYTHON3_PATH,
        &args,
        STATUS_TIMEOUT,
        error_code::UNAVAILABLE,
        "ios_release.py status",
    )?;
    if !out.success {
        return Err(classify_ios_release_failure(
            &out,
            error_code::PREPARE_FAILED,
        ));
    }
    let parsed: Value = serde_json::from_str(out.stdout.trim()).map_err(|_| {
        ActionError::coded(
            error_code::UNAVAILABLE,
            "ios_release.py status returned invalid JSON",
        )
    })?;
    if parsed.get("schema").and_then(Value::as_str) != Some(RESULT_SCHEMA)
        || parsed.get("status").and_then(Value::as_str) != Some("ok")
    {
        return Err(ActionError::coded(
            error_code::UNAVAILABLE,
            "ios_release.py status did not report ok",
        ));
    }

    let app_installed = parsed
        .get("app_installed")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| parsed.get("installed_build").is_some_and(Value::is_string));

    let (installed_version, installed_build) = if app_installed {
        let ver = parsed
            .get("installed_version")
            .and_then(Value::as_str)
            .filter(|v| is_valid_marketing_version(v))
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::UNAVAILABLE,
                    "ios_release.py status missing valid installed_version",
                )
            })?
            .to_owned();
        let build = parsed
            .get("installed_build")
            .and_then(Value::as_str)
            .and_then(parse_build_number)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::UNAVAILABLE,
                    "ios_release.py status missing valid installed_build",
                )
            })?;
        (Some(ver), Some(build))
    } else {
        (None, None)
    };

    let read_record = |key: &str| -> (Option<u64>, Option<String>) {
        let Some(obj) = parsed.get(key).and_then(Value::as_object) else {
            return (None, None);
        };
        let build = obj
            .get("build_number")
            .and_then(Value::as_str)
            .and_then(parse_build_number);
        let sha = obj
            .get("unsigned_archive_sha256")
            .and_then(Value::as_str)
            .map(str::to_owned);
        (build, sha)
    };
    let ledger_high_water_build = parsed
        .get("ledger_high_water_build")
        .and_then(Value::as_str)
        .and_then(parse_build_number);
    let (last_verified_install_build, last_verified_install_unsigned_sha) =
        read_record("last_verified_install");
    let (last_good_signed_build, last_good_signed_unsigned_sha) = read_record("last_good_signed");
    let (pending_install_build, pending_install_unsigned_sha) = read_record("pending_install");

    Ok(DeliveryStatusSnapshot {
        installed_version,
        installed_build,
        ledger_high_water_build,
        last_verified_install_build,
        last_verified_install_unsigned_sha,
        last_good_signed_build,
        last_good_signed_unsigned_sha,
        pending_install_build,
        pending_install_unsigned_sha,
    })
}

fn classify_ios_release_failure(out: &ToolOutput, default_code: &'static str) -> ActionError {
    if is_keychain_interaction_refused(out) {
        return ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "non-interactive keychain access unavailable on delivery host",
        );
    }
    if out.code == Some(4) {
        return ActionError::coded(
            error_code::BUSY,
            "another iOS delivery holds the target/device lock",
        );
    }
    if out.code == Some(3) {
        return ActionError::coded(
            error_code::POLICY_VIOLATION,
            "candidate build refused as downgrade or non-monotonic against device/ledger",
        );
    }
    let inner_code = serde_json::from_str::<Value>(out.stdout.trim())
        .ok()
        .and_then(|v| {
            v.get("error_code")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    match inner_code.as_deref() {
        Some("lock_busy") => ActionError::coded(
            error_code::BUSY,
            "another iOS delivery holds the target/device lock",
        ),
        Some(
            "device_not_found"
            | "device_unavailable"
            | "device_unpaired"
            | "device_ambiguous"
            | "devicectl_list_failed"
            | "devicectl_info_failed"
            | "app_not_installed",
        ) => ActionError::coded(
            error_code::UNAVAILABLE,
            "target iOS device is unavailable or unreadable from delivery host",
        ),
        Some(
            "keychain_locked"
            | "keychain_unavailable"
            | "keychain_interaction_refused"
            | "identity_unavailable"
            | "session_unavailable",
        ) => ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "non-interactive signing session or Apple Development identity unavailable",
        ),
        Some("host_refused" | "vm_refused" | "wrong_platform" | "wrong_host") => {
            ActionError::coded(
                error_code::HOST_REFUSED,
                "ios_release.py refused execution host (requires physical Mac delivery host)",
            )
        }
        Some(
            code @ ("evidence_invalid"
            | "evidence_digest_mismatch"
            | "evidence_stale"
            | "evidence_future"
            | "digest_mismatch"
            | "size_mismatch"
            | "evidence_file_mismatch"
            | "archive_incomplete"),
        ) => ActionError::coded(
            error_code::EVIDENCE_INVALID,
            format!(
                "ios_release.py rejected release evidence or pinned digest ({})",
                bounded_label(code, 48)
            ),
        ),
        Some(
            code @ ("downgrade_refused"
            | "ledger_monotonicity_refused"
            | "source_refused"
            | "checks_refused"
            | "artifact_refused"
            | "entitlements_refused"
            | "profile_refused"
            | "profile_entitlements_refused"
            | "nested_code_refused"
            | "spec_invalid"),
        ) => ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "ios_release.py refused delivery due to policy violation ({})",
                bounded_label(code, 48)
            ),
        ),
        Some(code) => ActionError::coded(
            default_code,
            format!(
                "ios_release.py refused delivery ({})",
                bounded_label(code, 48)
            ),
        ),
        None => ActionError::coded(
            default_code,
            format!(
                "ios_release.py failed without structured JSON (exit status {})",
                out.code
                    .map_or_else(|| "signal".to_owned(), |c| c.to_string())
            ),
        ),
    }
}

fn is_guaranteed_pre_sign_refusal(out: &ToolOutput, mapped_code: &str) -> bool {
    if matches!(
        mapped_code,
        error_code::BUSY
            | error_code::UNAVAILABLE
            | error_code::SESSION_UNAVAILABLE
            | error_code::HOST_REFUSED
            | error_code::EVIDENCE_INVALID
    ) {
        return true;
    }
    if out.code == Some(3) || out.code == Some(4) {
        return true;
    }
    let inner_code = serde_json::from_str::<Value>(out.stdout.trim())
        .ok()
        .and_then(|v| {
            v.get("error_code")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    matches!(
        inner_code.as_deref(),
        Some(
            "downgrade_refused"
                | "ledger_monotonicity_refused"
                | "source_refused"
                | "checks_refused"
                | "artifact_refused"
                | "profile_refused"
                | "profile_entitlements_refused"
                | "entitlements_refused"
                | "nested_code_refused"
                | "spec_invalid"
                | "lock_busy"
                | "device_not_found"
                | "device_unavailable"
                | "device_unpaired"
                | "device_ambiguous"
                | "devicectl_list_failed"
                | "devicectl_info_failed"
                | "app_not_installed"
                | "keychain_locked"
                | "keychain_unavailable"
                | "identity_unavailable"
                | "session_unavailable"
                | "host_refused"
                | "vm_refused"
        )
    )
}

// ---- Host inspection of unsigned iOS ZIP (0..N .appex) & evidence assembly --

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EvidenceFileEntry {
    path: String,
    sha256: String,
    size_bytes: u64,
    mode: String,
}

#[derive(Debug, Clone)]
struct InspectedIosArchive {
    files: Vec<EvidenceFileEntry>,
    outer_plist_in_name: String,
    ext_plist_in_names: Vec<(usize, String)>,
    fw_plist_in_names: Vec<(usize, String)>,
}

const MH_EXECUTE: u32 = 2;
const MH_DYLIB: u32 = 6;

/// Verifies thin 64-bit little-endian arm64 iOS Mach-O with the exact expected `filetype`
/// (`MH_EXECUTE` for app/extension executables, `MH_DYLIB` for embedded frameworks).
fn is_arm64_ios_macho(bytes: &[u8], expected_filetype: u32) -> bool {
    const LC_BUILD_VERSION: u32 = 0x32;
    const LC_VERSION_MIN_IPHONEOS: u32 = 0x25;
    const PLATFORM_IOS: u32 = 2;

    if bytes.len() < 32
        || !is_arm64_macho(bytes)
        || u32_le(bytes, 8).map(|s| s & 0x00ff_ffff) != Some(0) // CPU_SUBTYPE_ARM64_ALL (mask capability bits)
        || u32_le(bytes, 12) != Some(expected_filetype)
    {
        return false;
    }
    let Some(ncmds) = u32_le(bytes, 16) else {
        return false;
    };
    let Some(sizeofcmds) = u32_le(bytes, 20).and_then(|n| usize::try_from(n).ok()) else {
        return false;
    };
    let Some(cmds_end) = 32usize.checked_add(sizeofcmds) else {
        return false;
    };
    if cmds_end > bytes.len() {
        return false;
    }

    let mut at = 32usize;
    let mut saw_ios_platform = false;
    for _ in 0..ncmds {
        let Some(cmd) = u32_le(bytes, at) else {
            return false;
        };
        let Some(cmdsize) = u32_le(bytes, at + 4).and_then(|n| usize::try_from(n).ok()) else {
            return false;
        };
        let Some(next) = at.checked_add(cmdsize) else {
            return false;
        };
        if cmdsize < 8 || !cmdsize.is_multiple_of(8) || next > cmds_end {
            return false;
        }
        if cmd == LC_BUILD_VERSION {
            if cmdsize < 24 {
                return false;
            }
            let Some(platform) = u32_le(bytes, at + 8) else {
                return false;
            };
            if platform != PLATFORM_IOS {
                return false;
            }
            saw_ios_platform = true;
        } else if cmd == LC_VERSION_MIN_IPHONEOS {
            saw_ios_platform = true;
        }
        at = next;
    }
    at == cmds_end && saw_ios_platform
}

/// Verifies thin 64-bit little-endian arm64 iOS `MH_EXECUTE` Mach-O.
fn is_arm64_ios_execute(bytes: &[u8]) -> bool {
    is_arm64_ios_macho(bytes, MH_EXECUTE)
}

/// Verifies thin 64-bit little-endian arm64 iOS `MH_DYLIB` Mach-O.
fn is_arm64_ios_dylib(bytes: &[u8]) -> bool {
    is_arm64_ios_macho(bytes, MH_DYLIB)
}

enum CapturedKind {
    OuterPlist,
    OuterExec,
    ExtPlist(usize),
    ExtExec(usize),
    FwPlist(usize),
    FwDylib(usize),
    DataFile,
}

/// Strictly inspects an immutable root-owned unsigned iOS ZIP in `scratch.in_dir` directly from
/// ZIP bytes for 0..N `.appex` extensions defined in `app`, captures immutable outer & extension
/// `Info.plist` and executable bytes into `scratch.in_dir`, and returns the deterministic
/// `artifact.files` inventory.
fn inspect_unsigned_ios_zip(
    scratch: &SigningScratch,
    zip_in_name: &str,
    capture_prefix: &str,
    app: &IosAppPolicy,
) -> Result<InspectedIosArchive, ActionError> {
    const FORBIDDEN_TOP_DIRS_ALWAYS: &[&str] = &[
        "extensions",
        "watch",
        "appclips",
        "xpcservices",
        "frameworks",
        "libraries",
        "helpers",
        "contents",
        "sc_info",
        "_codesignature",
    ];
    const FORBIDDEN_CODE_BUNDLE_SUFFIXES: &[&str] = &[
        ".app",
        ".appex",
        ".framework",
        ".xcframework",
        ".dylib",
        ".so",
        ".kext",
        ".dext",
        ".xpc",
        ".pluginkit",
        ".qlgenerator",
        ".prefpane",
    ];
    const FORBIDDEN_FILE_SUFFIXES: &[&str] = &[
        ".mobileprovision",
        ".provisionprofile",
        ".xcent",
        ".entitlements",
        ".sh",
        ".bash",
        ".zsh",
        ".py",
        ".rb",
        ".pl",
        ".js",
        ".mjs",
        ".cjs",
        ".scpt",
        ".command",
        ".o",
        ".a",
        ".tbd",
    ];

    let (file, st) = scratch.open_in_file(zip_in_name).map_err(|_| {
        ActionError::coded(error_code::PREPARE_FAILED, "failed to open unsigned zip")
    })?;
    let file_len = u64::try_from(st.st_size).map_err(|_| {
        ActionError::coded(error_code::PREPARE_FAILED, "failed to stat unsigned zip")
    })?;
    if !(22..=MAX_UNSIGNED_ARCHIVE_BYTES).contains(&file_len) {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            format!("unsigned zip length {file_len} is out of bounds"),
        ));
    }

    let mut archive = ZipArchive::with_config(
        ZipConfig {
            archive_offset: ArchiveOffset::Known(0),
        },
        file,
    )
    .map_err(|_| ActionError::coded(error_code::PREPARE_FAILED, "not a valid plain zip archive"))?;
    let entry_count = archive.len();
    if entry_count == 0 || entry_count > MAX_UNSIGNED_ENTRIES {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            format!("unsigned zip entry count {entry_count} outside 1..={MAX_UNSIGNED_ENTRIES}"),
        ));
    }
    if file_len.saturating_sub(archive.central_directory_start()) > MAX_CENTRAL_DIR_BYTES {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "unsigned zip central directory exceeds cap",
        ));
    }
    if archive.has_duplicate_names() {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "unsigned zip contains duplicate entries",
        ));
    }
    if archive
        .has_overlapping_entries()
        .map_err(|_| ActionError::coded(error_code::PREPARE_FAILED, "corrupt zip offsets"))?
    {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "unsigned zip contains overlapping entries",
        ));
    }

    let ext_index_by_name: BTreeMap<&str, (usize, &IosExtensionPolicy)> = app
        .extensions
        .iter()
        .enumerate()
        .map(|(idx, ext)| (ext.bundle_name.as_str(), (idx, ext)))
        .collect();
    let fw_index_by_name: BTreeMap<&str, (usize, &str)> = app
        .allowed_embedded_frameworks
        .iter()
        .enumerate()
        .filter_map(|(idx, fw)| {
            fw.strip_suffix(".framework")
                .map(|stem| (fw.as_str(), (idx, stem)))
        })
        .collect();

    let bundle_prefix = format!("{}/", app.bundle_name);
    let mut seen_lower = BTreeSet::new();
    let mut total_uncompressed = 0u64;
    let mut files_map: BTreeMap<String, EvidenceFileEntry> = BTreeMap::new();
    let mut has_outer_plist = false;
    let mut has_outer_exec = false;
    let mut has_ext_plist = vec![false; app.extensions.len()];
    let mut has_ext_exec = vec![false; app.extensions.len()];
    let mut has_fw_entry = vec![false; app.allowed_embedded_frameworks.len()];
    let mut has_fw_plist = vec![false; app.allowed_embedded_frameworks.len()];
    let mut has_fw_dylib = vec![false; app.allowed_embedded_frameworks.len()];

    let outer_plist_in = format!("{capture_prefix}-Info.plist");
    let outer_exec_in = format!("{capture_prefix}-exec");

    for idx in 0..entry_count {
        let (raw_name, is_dir, perm, declared_size) = {
            let entry = archive
                .by_index_raw(idx)
                .map_err(|_| ActionError::coded(error_code::PREPARE_FAILED, "corrupt zip entry"))?;
            let name = entry.name().map_err(|_| {
                ActionError::coded(error_code::PREPARE_FAILED, "zip entry name is not UTF-8")
            })?;
            if entry.encrypted() {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "encrypted zip entries are refused",
                ));
            }
            if !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "unsupported zip compression method",
                ));
            }
            if entry.system() != zip::System::Unix {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "zip entry lacks Unix file mode",
                ));
            }
            let unix_mode = entry.external_attributes() >> 16;
            if entry.is_symlink() {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "symlinks are refused in unsigned iOS bundle",
                ));
            }
            let is_dir = match unix_mode & 0o170_000 {
                0o100_000 => false,
                0o040_000 => true,
                _ => {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unsupported file type in unsigned iOS bundle",
                    ));
                }
            };
            let perm = unix_mode & 0o7777;
            if perm & 0o7000 != 0 || perm & 0o022 != 0 {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unsafe setuid/writable mode in unsigned iOS bundle",
                ));
            }
            if !is_dir && (perm & 0o444) != 0o444 {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unreadable file mode in unsigned iOS bundle",
                ));
            }
            if is_dir && entry.size() != 0 {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "directory entry carries non-zero data",
                ));
            }
            if !is_dir && name.ends_with('/') {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "regular file entry ends with '/'",
                ));
            }
            if entry.enclosed_name().is_none() {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "unsafe zip path",
                ));
            }
            (name.into_owned(), is_dir, perm, entry.size())
        };

        let trimmed = if is_dir {
            raw_name.strip_suffix('/').unwrap_or(&raw_name)
        } else {
            &raw_name
        };
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.contains('\\')
            || trimmed.bytes().any(|b| b <= 0x1f || b == 0x7f)
        {
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "unsafe path in unsigned iOS zip",
            ));
        }
        let segments: Vec<&str> = trimmed.split('/').collect();
        if segments.first().copied() != Some(app.bundle_name.as_str())
            || segments.iter().any(|seg| {
                matches!(
                    *seg,
                    "" | "." | ".." | "__MACOSX" | ".DS_Store" | ".git" | ".svn"
                ) || seg.starts_with("._")
            })
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "entry outside declared .app bundle or metadata member refused",
            ));
        }
        if segments
            .iter()
            .any(|seg| seg.eq_ignore_ascii_case("_CodeSignature"))
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "_CodeSignature is refused in unsigned iOS bundle",
            ));
        }
        if !seen_lower.insert(trimmed.to_ascii_lowercase()) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "duplicate or case-colliding path in unsigned iOS bundle",
            ));
        }

        let mut consistent = archive
            .by_index_with_options(idx, ZipReadOptions::new().enforce_header_consistency(true))
            .map_err(|_| {
                ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "zip local header disagrees with central directory",
                )
            })?;

        if trimmed == app.bundle_name {
            if !is_dir {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "root .app entry must be a directory",
                ));
            }
            continue;
        }

        let Some(rel) = trimmed.strip_prefix(&bundle_prefix) else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "entry sits outside declared .app root",
            ));
        };
        let rel_segments: Vec<&str> = rel.split('/').collect();
        let top_seg = rel_segments[0];
        let top_seg_lower = top_seg.to_ascii_lowercase();

        // Classify entry under PlugIns/ (0..N .appex) vs outer bundle.
        let captured_kind = if top_seg_lower == "plugins" {
            if app.extensions.is_empty() {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "PlugIns directory refused when policy declares zero extensions",
                ));
            }
            if top_seg != "PlugIns" {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unexpected PlugIns directory casing",
                ));
            }
            if rel_segments.len() == 1 {
                if !is_dir {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "PlugIns must be a directory",
                    ));
                }
                continue;
            }
            let ext_name = rel_segments[1];
            let Some(&(ext_idx, ext)) = ext_index_by_name.get(ext_name) else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("undeclared PlugIns entry {ext_name:?} refused"),
                ));
            };
            let ext_sub = &rel_segments[2..];
            if ext_sub.is_empty() {
                if !is_dir {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "declared .appex entry must be a directory",
                    ));
                }
                continue;
            }
            let ext_top_lower = ext_sub[0].to_ascii_lowercase();
            if ext_top_lower == "plugins"
                || FORBIDDEN_TOP_DIRS_ALWAYS.contains(&ext_top_lower.as_str())
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "forbidden directory inside .appex extension",
                ));
            }
            for (seg_idx, seg) in ext_sub.iter().enumerate() {
                let lower = seg.to_ascii_lowercase();
                if FORBIDDEN_CODE_BUNDLE_SUFFIXES
                    .iter()
                    .any(|suf| lower.ends_with(suf))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "nested code bundle refused inside .appex extension",
                    ));
                }
                if lower.ends_with(".bundle")
                    && (seg_idx != 0 || !ext.allowed_resource_bundles.iter().any(|b| b == seg))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "undeclared .bundle directory inside .appex extension",
                    ));
                }
            }
            if is_dir {
                continue;
            }

            let file_name = *ext_sub.last().unwrap_or(&"");
            let file_lower = file_name.to_ascii_lowercase();
            if ext_sub == ["Info.plist"] {
                has_ext_plist[ext_idx] = true;
                CapturedKind::ExtPlist(ext_idx)
            } else if ext_sub == [ext.executable_name.as_str()] {
                has_ext_exec[ext_idx] = true;
                CapturedKind::ExtExec(ext_idx)
            } else if ext_sub.len() == 1
                && file_lower.ends_with(".js")
                && ext.extension_point == SAFARI_WEB_EXTENSION_POINT
                && ext.allowed_safari_js.iter().any(|js| js == file_name)
            {
                CapturedKind::DataFile
            } else {
                if FORBIDDEN_FILE_SUFFIXES
                    .iter()
                    .any(|suf| file_lower.ends_with(suf))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "forbidden file suffix inside .appex extension",
                    ));
                }
                CapturedKind::DataFile
            }
        } else if top_seg_lower == "frameworks" {
            if app.allowed_embedded_frameworks.is_empty() {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Frameworks directory refused when policy declares zero allowed_embedded_frameworks",
                ));
            }
            if top_seg != "Frameworks" {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unexpected Frameworks directory casing",
                ));
            }
            if rel_segments.len() == 1 {
                if !is_dir {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "Frameworks must be a directory",
                    ));
                }
                continue;
            }
            let fw_name = rel_segments[1];
            let Some(&(fw_idx, fw_stem)) = fw_index_by_name.get(fw_name) else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("undeclared Frameworks entry {fw_name:?} refused"),
                ));
            };
            has_fw_entry[fw_idx] = true;
            let fw_sub = &rel_segments[2..];
            if fw_sub.is_empty() {
                if !is_dir {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "declared .framework entry must be a directory",
                    ));
                }
                continue;
            }
            let fw_top_lower = fw_sub[0].to_ascii_lowercase();
            if fw_top_lower == "plugins"
                || FORBIDDEN_TOP_DIRS_ALWAYS.contains(&fw_top_lower.as_str())
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "forbidden directory inside embedded .framework",
                ));
            }
            for seg in fw_sub {
                let lower = seg.to_ascii_lowercase();
                if FORBIDDEN_CODE_BUNDLE_SUFFIXES
                    .iter()
                    .any(|suf| lower.ends_with(suf))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "nested code bundle refused inside embedded .framework",
                    ));
                }
            }
            if is_dir {
                continue;
            }

            let file_name = *fw_sub.last().unwrap_or(&"");
            let file_lower = file_name.to_ascii_lowercase();
            if FORBIDDEN_FILE_SUFFIXES
                .iter()
                .any(|suf| file_lower.ends_with(suf))
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "forbidden file suffix inside embedded .framework",
                ));
            }
            if fw_sub == ["Info.plist"] {
                has_fw_plist[fw_idx] = true;
                CapturedKind::FwPlist(fw_idx)
            } else if fw_sub == [fw_stem] {
                has_fw_dylib[fw_idx] = true;
                CapturedKind::FwDylib(fw_idx)
            } else {
                CapturedKind::DataFile
            }
        } else {
            if FORBIDDEN_TOP_DIRS_ALWAYS.contains(&top_seg_lower.as_str()) {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "forbidden directory inside iOS .app bundle",
                ));
            }
            for seg in &rel_segments {
                let lower = seg.to_ascii_lowercase();
                if FORBIDDEN_CODE_BUNDLE_SUFFIXES
                    .iter()
                    .any(|suf| lower.ends_with(suf))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "nested code bundle refused inside iOS .app bundle",
                    ));
                }
            }
            if is_dir {
                continue;
            }

            let lower_rel = rel.to_ascii_lowercase();
            if FORBIDDEN_FILE_SUFFIXES
                .iter()
                .any(|suf| lower_rel.ends_with(suf))
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "forbidden file suffix inside iOS .app bundle",
                ));
            }
            if rel == "Info.plist" {
                has_outer_plist = true;
                CapturedKind::OuterPlist
            } else if rel == app.executable_name {
                has_outer_exec = true;
                CapturedKind::OuterExec
            } else {
                CapturedKind::DataFile
            }
        };

        let capture_name = match captured_kind {
            CapturedKind::OuterPlist => Some(outer_plist_in.clone()),
            CapturedKind::OuterExec => Some(outer_exec_in.clone()),
            CapturedKind::ExtPlist(e) => Some(format!("{capture_prefix}-ext-{e}-Info.plist")),
            CapturedKind::ExtExec(e) => Some(format!("{capture_prefix}-ext-{e}-exec")),
            CapturedKind::FwPlist(f) => Some(format!("{capture_prefix}-fw-{f}-Info.plist")),
            CapturedKind::FwDylib(f) => Some(format!("{capture_prefix}-fw-{f}-dylib")),
            CapturedKind::DataFile => None,
        };
        let mut capture = match capture_name.as_deref() {
            Some(name) => Some(
                scratch
                    .create_in_file(name)
                    .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?,
            ),
            None => None,
        };

        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut head = [0u8; 8];
        let mut head_len = 0usize;
        let mut actual_size = 0u64;
        loop {
            let n = consistent.read(&mut buf).map_err(|_| {
                ActionError::coded(error_code::PREPARE_FAILED, "failed to read zip member")
            })?;
            if n == 0 {
                break;
            }
            actual_size = actual_size
                .checked_add(n as u64)
                .ok_or_else(|| ActionError::coded(error_code::PREPARE_FAILED, "size overflow"))?;
            total_uncompressed = total_uncompressed
                .checked_add(n as u64)
                .ok_or_else(|| ActionError::coded(error_code::PREPARE_FAILED, "size overflow"))?;
            if total_uncompressed > MAX_UNSIGNED_EXTRACTED_BYTES {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "unsigned zip exceeds uncompressed byte limit",
                ));
            }
            if head_len < head.len() {
                let take = (head.len() - head_len).min(n);
                head[head_len..head_len + take].copy_from_slice(&buf[..take]);
                head_len += take;
            }
            hasher.update(&buf[..n]);
            if let Some(dst) = capture.as_mut() {
                dst.write_all(&buf[..n]).map_err(|_| {
                    ActionError::coded(error_code::PREPARE_FAILED, "failed to capture zip member")
                })?;
            }
        }
        if actual_size != declared_size {
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "zip entry size disagrees with header",
            ));
        }
        if let Some(file) = capture {
            scratch
                .seal_in_file_fd(&file)
                .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;
        }

        let head_slice = &head[..head_len];
        let is_elf_or_script = head_slice.starts_with(b"\x7fELF")
            || head_slice.starts_with(b"!<arch>\n")
            || head_slice.starts_with(b"#!");
        match captured_kind {
            CapturedKind::OuterExec | CapturedKind::ExtExec(_) | CapturedKind::FwDylib(_) => {
                if (perm & 0o777) != 0o755 {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "iOS executable or framework dylib must have mode 0755",
                    ));
                }
            }
            CapturedKind::OuterPlist
            | CapturedKind::ExtPlist(_)
            | CapturedKind::FwPlist(_)
            | CapturedKind::DataFile => {
                if (perm & 0o111) != 0 || is_macho_header(head_slice) || is_elf_or_script {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unexpected executable, Mach-O, or script payload inside iOS bundle",
                    ));
                }
            }
        }

        files_map.insert(
            trimmed.to_owned(),
            EvidenceFileEntry {
                path: trimmed.to_owned(),
                sha256: hex_digest(&hasher.finalize()),
                size_bytes: actual_size,
                mode: format!("{:04o}", perm & 0o777),
            },
        );
    }

    if !has_outer_plist || !has_outer_exec {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "unsigned iOS .app is missing required Info.plist or main executable",
        ));
    }

    let main_bytes = scratch
        .read_in_file(&outer_exec_in, MAX_UNSIGNED_EXTRACTED_BYTES)
        .map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to read captured main executable",
            )
        })?;
    if !is_arm64_ios_execute(&main_bytes) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "outer iOS executable is not a thin arm64 iOS MH_EXECUTE binary",
        ));
    }

    let mut ext_plist_in_names = Vec::with_capacity(app.extensions.len());
    for (ext_idx, ext) in app.extensions.iter().enumerate() {
        if !has_ext_plist[ext_idx] || !has_ext_exec[ext_idx] {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "declared extension {:?} is missing Info.plist or executable",
                    ext.bundle_name
                ),
            ));
        }
        let ext_exec_in = format!("{capture_prefix}-ext-{ext_idx}-exec");
        let ext_bytes = scratch
            .read_in_file(&ext_exec_in, MAX_UNSIGNED_EXTRACTED_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "failed to read captured extension executable",
                )
            })?;
        if !is_arm64_ios_execute(&ext_bytes) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "extension {:?} executable is not a thin arm64 iOS MH_EXECUTE binary",
                    ext.bundle_name
                ),
            ));
        }
        ext_plist_in_names.push((
            ext_idx,
            format!("{capture_prefix}-ext-{ext_idx}-Info.plist"),
        ));
    }

    let mut fw_plist_in_names = Vec::new();
    for (fw_idx, fw_name) in app.allowed_embedded_frameworks.iter().enumerate() {
        if !has_fw_entry[fw_idx] {
            continue;
        }
        if !has_fw_plist[fw_idx] || !has_fw_dylib[fw_idx] {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("embedded framework {fw_name:?} is missing Info.plist or dylib binary"),
            ));
        }
        let fw_dylib_in = format!("{capture_prefix}-fw-{fw_idx}-dylib");
        let fw_bytes = scratch
            .read_in_file(&fw_dylib_in, MAX_UNSIGNED_EXTRACTED_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "failed to read captured embedded framework dylib",
                )
            })?;
        if !is_arm64_ios_dylib(&fw_bytes) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "embedded framework {fw_name:?} binary is not a thin arm64 iOS MH_DYLIB binary"
                ),
            ));
        }
        fw_plist_in_names.push((fw_idx, format!("{capture_prefix}-fw-{fw_idx}-Info.plist")));
    }

    Ok(InspectedIosArchive {
        files: files_map.into_values().collect(),
        outer_plist_in_name: outer_plist_in,
        ext_plist_in_names,
        fw_plist_in_names,
    })
}

/// Reads a sealed `Info.plist` from `in/`, rejects duplicate `<key>` entries in raw non-binary
/// (`!bplist00`) XML *before* invoking `plutil`, and returns canonical `plutil -convert xml1` output.
fn read_and_convert_info_plist(
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    in_name: &str,
    step: &'static str,
) -> Result<String, ActionError> {
    let raw = scratch
        .read_in_file(in_name, MAX_INFO_PLIST_BYTES)
        .map_err(|_| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "failed to read staged Info.plist",
            )
        })?;
    if !raw.starts_with(b"bplist00") {
        let raw_xml = std::str::from_utf8(&raw).map_err(|_| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Info.plist is not valid UTF-8 XML",
            )
        })?;
        parse_top_level_plist_values(raw_xml)
            .map_err(|err| err.with_code(error_code::POLICY_VIOLATION))?;
    }
    let path = scratch.in_file_path(in_name);
    let path_s = path_str(&path, error_code::POLICY_VIOLATION)?;
    let out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", path_s],
        QUICK_TOOL_TIMEOUT,
        error_code::POLICY_VIOLATION,
        step,
    )?;
    Ok(out.stdout)
}

/// Parses canonical XML `Info.plist` into a full `plist::Dictionary` after strict duplicate-key
/// validation has already passed.
fn parse_full_plist_dict(xml: &str, label: &str) -> Result<plist::Dictionary, ActionError> {
    let val = plist::Value::from_reader_xml(xml.as_bytes()).map_err(|_| {
        ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("{label} Info.plist could not be parsed as full XML plist"),
        )
    })?;
    val.into_dictionary().ok_or_else(|| {
        ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("{label} Info.plist root must be a dictionary"),
        )
    })
}

fn validate_outer_info_plist(
    xml: &str,
    app: &IosAppPolicy,
    expected_source_commit: &str,
    expected_build_number: Option<u64>,
) -> Result<(String, plist::Dictionary), ActionError> {
    let plist = parse_top_level_plist_values(xml)
        .map_err(|err| err.with_code(error_code::POLICY_VIOLATION))?;
    if plist.all_keys.contains("NSExtension") {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "outer Info.plist must not declare NSExtension",
        ));
    }
    let check = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            _ => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("outer Info.plist {key} does not match local ios-delivery.toml policy"),
            )),
        }
    };
    check("CFBundleIdentifier", &app.bundle_id)?;
    check("CFBundleExecutable", &app.executable_name)?;
    check("CFBundlePackageType", "APPL")?;
    check(&app.commit_plist_key, expected_source_commit)?;
    for (k, want) in &app.extra_required_plist_values {
        check(k, want)?;
    }
    if let Some(build_number) = expected_build_number {
        let want_build = build_number.to_string();
        check("CFBundleVersion", &want_build)?;
    }
    let marketing = plist
        .strings
        .get("CFBundleShortVersionString")
        .filter(|v| is_valid_marketing_version(v))
        .ok_or_else(|| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "outer Info.plist CFBundleShortVersionString is missing or invalid",
            )
        })?
        .clone();
    let full_dict = parse_full_plist_dict(xml, "outer")?;
    Ok((marketing, full_dict))
}

fn validate_extension_info_plist(
    xml: &str,
    ext: &IosExtensionPolicy,
    expected_build_number: Option<u64>,
) -> Result<plist::Dictionary, ActionError> {
    let plist = parse_top_level_plist_values(xml)
        .map_err(|err| err.with_code(error_code::POLICY_VIOLATION))?;
    let check = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            _ => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "extension {:?} Info.plist {key} does not match local policy",
                    ext.bundle_name
                ),
            )),
        }
    };
    check("CFBundleIdentifier", &ext.bundle_id)?;
    check("CFBundleExecutable", &ext.executable_name)?;
    check("CFBundlePackageType", "XPC!")?;
    if plist.ns_extension_point.as_deref() != Some(ext.extension_point.as_str()) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "extension {:?} NSExtensionPointIdentifier does not match local policy",
                ext.bundle_name
            ),
        ));
    }
    if let Some(build_number) = expected_build_number {
        let want_build = build_number.to_string();
        check("CFBundleVersion", &want_build)?;
    }
    parse_full_plist_dict(xml, &ext.bundle_name)
}

/// Validates a third-party embedded framework `CFBundleIdentifier`.
///
/// Apple permits `[A-Za-z0-9.-]` in `CFBundleIdentifier` and some CocoaPods/SwiftPM frameworks
/// emit hyphen-prefixed segments (e.g. `-pkg.ExampleLib`). Requires 1..=255 ASCII characters,
/// at least one `.` (no leading/trailing `.`, no `..`), and every `.`-separated segment non-empty,
/// consisting solely of `[A-Za-z0-9_-]` with at least one ASCII alphanumeric character.
fn is_valid_framework_bundle_identifier(id: &str) -> bool {
    (1..=255).contains(&id.len())
        && id.contains('.')
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id.split('.').all(|seg| {
            !seg.is_empty()
                && seg.bytes().any(|b| b.is_ascii_alphanumeric())
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

fn validate_framework_info_plist(
    xml: &str,
    fw_name: &str,
) -> Result<plist::Dictionary, ActionError> {
    let fw_stem = fw_name.strip_suffix(".framework").ok_or_else(|| {
        ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("invalid embedded framework name {fw_name:?}"),
        )
    })?;
    let plist = parse_top_level_plist_values(xml)
        .map_err(|err| err.with_code(error_code::POLICY_VIOLATION))?;
    if plist.all_keys.contains("NSExtension") {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("embedded framework {fw_name:?} Info.plist must not declare NSExtension"),
        ));
    }
    let check = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            _ => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "embedded framework {fw_name:?} Info.plist {key} does not match expected value"
                ),
            )),
        }
    };
    check("CFBundlePackageType", "FMWK")?;
    check("CFBundleExecutable", fw_stem)?;
    let Some(bundle_id) = plist.strings.get("CFBundleIdentifier").map(String::as_str) else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("embedded framework {fw_name:?} Info.plist is missing CFBundleIdentifier"),
        ));
    };
    if !is_valid_framework_bundle_identifier(bundle_id) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("embedded framework {fw_name:?} Info.plist has invalid CFBundleIdentifier"),
        ));
    }
    let full_dict = parse_full_plist_dict(xml, fw_name)?;
    if let Some(platforms) = full_dict.get("CFBundleSupportedPlatforms") {
        let is_iphoneos = platforms
            .as_array()
            .is_some_and(|arr| arr.len() == 1 && arr[0].as_string() == Some("iPhoneOS"));
        if !is_iphoneos {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "embedded framework {fw_name:?} Info.plist CFBundleSupportedPlatforms must be ['iPhoneOS']"
                ),
            ));
        }
    }
    if let Some(dt_platform) = full_dict.get("DTPlatformName")
        && dt_platform.as_string() != Some("iphoneos")
    {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("embedded framework {fw_name:?} Info.plist DTPlatformName must be iphoneos"),
        ));
    }
    Ok(full_dict)
}

/// Verifies every file outside the stamped `Info.plist` set matches byte-for-byte (same path,
/// SHA-256, byte size, and Unix permissions) and stamped `Info.plist` modes did not change.
fn verify_only_info_plists_changed(
    before: &[EvidenceFileEntry],
    after: &[EvidenceFileEntry],
    app: &IosAppPolicy,
) -> Result<(), ActionError> {
    if before.len() != after.len() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "repacked iOS archive file count differs from verified CI archive",
        ));
    }
    let mut allowed_plist_paths = BTreeSet::new();
    allowed_plist_paths.insert(format!("{}/Info.plist", app.bundle_name));
    for ext in &app.extensions {
        allowed_plist_paths.insert(format!(
            "{}/PlugIns/{}/Info.plist",
            app.bundle_name, ext.bundle_name
        ));
    }
    for (orig, stamped) in before.iter().zip(after.iter()) {
        if orig.path != stamped.path {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "repacked iOS archive file list differs from verified CI archive",
            ));
        }
        if allowed_plist_paths.contains(&orig.path) {
            if orig.mode != stamped.mode {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "repacked Info.plist permissions changed during version stamping",
                ));
            }
            continue;
        }
        if orig != stamped {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "repacked iOS archive altered a non-Info.plist file during version stamping",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_evidence_json(
    target_id: &TargetId,
    device_alias: &str,
    release_id: &str,
    repository: &str,
    source_commit: &str,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
    ci_unsigned_sha256: &str,
    build_host: &str,
    app: &IosAppPolicy,
    marketing_version: &str,
    build_number: u64,
    unsigned_sha256: &str,
    unsigned_bytes: u64,
    files: &[EvidenceFileEntry],
) -> Result<Vec<u8>, ActionError> {
    let filename = format!("{target_id}-{marketing_version}-{build_number}-unsigned.zip");
    let doc = json!({
        "schema": EVIDENCE_SCHEMA,
        "target_id": target_id.as_str(),
        "device_alias": device_alias,
        "release_id": release_id,
        "created_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "source": {
            "repository": repository,
            "commit": source_commit,
            "ci_artifact_id": ci_artifact_id,
            "ci_unsigned_sha256": ci_unsigned_sha256,
            "build_host": build_host,
        },
        "checks": {
            "ci_verified": true,
            "ci_run_id": ci_run_id,
            "ci_run_attempt": ci_run_attempt,
            "ci_head_sha": source_commit,
        },
        "artifact": {
            "filename": filename,
            "bundle_name": app.bundle_name,
            "bundle_id": app.bundle_id,
            "marketing_version": marketing_version,
            "build_number": build_number.to_string(),
            "sha256": unsigned_sha256,
            "size_bytes": unsigned_bytes,
            "signed": false,
            "files": files,
        }
    });
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "failed to serialize release evidence",
        )
    })?;
    if bytes.len() as u64 > MAX_EVIDENCE_BYTES {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "assembled release evidence exceeds byte limit",
        ));
    }
    Ok(bytes)
}

// ---- Entry points -----------------------------------------------------------

/// Executes one sealed `macos.ios_delivery` order end-to-end with cancellation/expiry fencing
/// and returns its serialized [`IosDeliveryReceipt`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn run_with_controls(
    host: &HostState,
    state_dir: &Path,
    objects: Option<&dyn ObjectChannel>,
    runner: &dyn ToolRunner,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    run_with_controls_inner(host, state_dir, objects, runner, params, controls)
        .map_err(sanitize_error)
}

fn run_with_controls_inner(
    host: &HostState,
    state_dir: &Path,
    objects: Option<&dyn ObjectChannel>,
    runner: &dyn ToolRunner,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    check_not_fenced(controls)?;

    let order: IosDeliveryOrder = serde_json::from_value(params.clone()).map_err(|_| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            "invalid macos.ios_delivery order parameters",
        )
    })?;
    order
        .validate()
        .map_err(|err| ActionError::coded(error_code::VALIDATION_FAILED, err))?;

    let (user, policy) = authorize_host(host)?;
    let (app, device) = resolve_policy_target(policy, &order)?;

    let _active_guard =
        ActiveDeliveryGuard::try_acquire(order.target_id().as_str(), order.device_alias())?;
    check_not_fenced(controls)?;

    let work_deadline = Instant::now() + order.work_budget();

    #[cfg(not(test))]
    let scratch = SigningScratch::new(user.clone())
        .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;
    #[cfg(test)]
    let scratch = if host.simulate_unprivileged_fs {
        SigningScratch::new_simulated(user.clone())
    } else {
        SigningScratch::new(user.clone())
    }
    .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;

    let tools = ToolContext {
        runner,
        user,
        tmp_dir: &scratch.tmp_dir,
        work_deadline,
        controls,
    };

    verify_physical_delivery_host(tools)?;

    let store = DeliveryStore::open(state_dir, order.target_id(), order.device_alias())?;
    let _owner_lock = store.try_acquire_owner_lock()?;

    match order {
        IosDeliveryOrder::Prepare {
            target_id,
            device_alias,
            release_id,
            repository,
            source_commit,
            ci_run_id,
            ci_run_attempt,
            ci_artifact_id,
            input,
        } => {
            let objects = objects.ok_or_else(|| {
                ActionError::coded(
                    error_code::UNAVAILABLE,
                    "object channel unavailable for macos.ios_delivery prepare",
                )
            })?;
            run_prepare(
                tools,
                &scratch,
                &store,
                objects,
                policy,
                app,
                device,
                target_id,
                device_alias,
                release_id,
                repository,
                source_commit,
                ci_run_id,
                ci_run_attempt,
                ci_artifact_id,
                input,
            )
        }
        IosDeliveryOrder::Deliver {
            target_id,
            device_alias,
            release_id,
            source_commit,
            ci_run_id,
            ci_run_attempt,
            build_number,
            unsigned_sha256,
            evidence_sha256,
        } => run_deliver(
            tools,
            &scratch,
            &store,
            policy,
            app,
            device,
            target_id,
            device_alias,
            release_id,
            source_commit,
            ci_run_id,
            ci_run_attempt,
            build_number,
            unsigned_sha256,
            evidence_sha256,
        ),
    }
}

/// Whether the bulk lane refused the archive for what it holds. It checks that itself, so the digest check after the download
/// never sees such an archive. Another try brings the same one.
fn holds_other_content(download_error: &str) -> bool {
    [code::DIGEST_MISMATCH, code::WRONG_ARTIFACT]
        .iter()
        .any(|code| download_error.contains(code))
}

#[allow(clippy::too_many_arguments)]
fn run_prepare(
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    store: &DeliveryStore,
    objects: &dyn ObjectChannel,
    policy: &IosDeliveryPolicy,
    app: &IosAppPolicy,
    device: &IosDeliveryDevice,
    target_id: TargetId,
    device_alias: String,
    release_id: String,
    repository: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
    input: IosObjectInput,
) -> Result<Value, ActionError> {
    let mut ledger = store.load_ledger(app.baseline_build_number, error_code::PREPARE_FAILED)?;

    let ios_script = stage_embedded_ios_release_py(scratch, error_code::PREPARE_FAILED)?;
    let spec_path = stage_app_spec_json(
        scratch,
        policy,
        &device_alias,
        device,
        app,
        error_code::PREPARE_FAILED,
    )?;
    let status = run_ios_release_status(tools, &ios_script, &spec_path)?;

    let status_floor = app
        .baseline_build_number
        .max(status.installed_build.unwrap_or(0))
        .max(status.ledger_high_water_build.unwrap_or(0))
        .max(status.last_verified_install_build.unwrap_or(0))
        .max(status.last_good_signed_build.unwrap_or(0))
        .max(status.pending_install_build.unwrap_or(0));

    if let Some(existing) = ledger.releases.get(&release_id) {
        if matches!(existing.delivery, DeliveryState::InProgress { .. }) {
            return Err(ActionError::coded(
                error_code::DELIVER_FAILED,
                "prior delivery for this release_id is in an ambiguous in-progress state; refusing to re-prepare",
            ));
        }
        if matches!(existing.delivery, DeliveryState::Completed { .. }) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "release for this release_id is already completed; refusing to overwrite delivery record",
            ));
        }
    }

    // Safe idempotent replay if this exact prepared run already succeeded.
    if let Some(existing) = ledger.releases.get(&release_id)
        && existing.repository == repository
        && existing.source_commit == source_commit
        && existing.ci_run_id == ci_run_id
        && existing.ci_run_attempt == ci_run_attempt
        && existing.ci_artifact_id == ci_artifact_id
        && existing.build_number > status_floor
        && let Some(prep) = &existing.prepared
        && prep.ci_unsigned_sha256 == input.sha256.as_str()
        && store
            .load_retained_verified(
                &release_id,
                &source_commit,
                &prep.unsigned_sha256,
                prep.unsigned_bytes,
                &prep.evidence_sha256,
                prep.evidence_bytes,
            )
            .is_ok()
    {
        let receipt = IosDeliveryReceipt::Prepared {
            target_id,
            device_alias,
            release_id,
            source_commit,
            marketing_version: prep.marketing_version.clone(),
            build_number: existing.build_number.to_string(),
            unsigned_sha256: Sha256Hex::parse(&prep.unsigned_sha256).ok_or_else(|| {
                ActionError::coded(
                    error_code::EVIDENCE_INVALID,
                    "stored unsigned_sha256 invalid",
                )
            })?,
            evidence_sha256: Sha256Hex::parse(&prep.evidence_sha256).ok_or_else(|| {
                ActionError::coded(
                    error_code::EVIDENCE_INVALID,
                    "stored evidence_sha256 invalid",
                )
            })?,
            status: IosDeliveryStatus::Prepared,
            app_launched: false,
            unsigned_bytes: Some(prep.unsigned_bytes),
        };
        return serde_json::to_value(receipt).map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to serialize prepared receipt",
            )
        });
    }

    // Download the unsigned ZIP over the order's carrier and verify exact (bytes, sha256).
    check_not_fenced(tools.controls)?;
    let in_zip_path = scratch.in_file_path("input.zip");
    let (downloaded_bytes, downloaded_sha) = objects
        .download(
            input.object_key.as_str(),
            &in_zip_path,
            &Stored {
                sha256: input.sha256.as_str().to_owned(),
                bytes: input.bytes,
            },
        )
        .map_err(|err| {
            let code = if holds_other_content(&err) {
                error_code::EVIDENCE_INVALID
            } else {
                error_code::UNAVAILABLE
            };
            ActionError::coded(
                code,
                format!("failed to download CI unsigned iOS archive: {err}"),
            )
        })?;
    if downloaded_bytes != input.bytes || downloaded_sha != input.sha256.as_str() {
        return Err(ActionError::coded(
            error_code::EVIDENCE_INVALID,
            format!(
                "downloaded CI unsigned iOS archive digest/size mismatch (got {downloaded_bytes} bytes, expected {})",
                input.bytes
            ),
        ));
    }
    scratch
        .seal_in_file("input.zip")
        .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;

    // Inspect ZIP + thin arm64 iOS Mach-Os + outer & extension Info.plists (with pre-plutil XML duplicate-key checks).
    let ci_inspected = inspect_unsigned_ios_zip(scratch, "input.zip", "ci", app)?;
    let ci_outer_xml = read_and_convert_info_plist(
        scratch,
        tools,
        &ci_inspected.outer_plist_in_name,
        "plutil convert CI outer Info.plist",
    )?;
    let (ci_marketing_version, mut ci_outer_dict) =
        validate_outer_info_plist(&ci_outer_xml, app, &source_commit, None)?;

    let mut ci_ext_dicts = Vec::with_capacity(app.extensions.len());
    for (ext_idx, in_name) in &ci_inspected.ext_plist_in_names {
        let ext = &app.extensions[*ext_idx];
        let xml = read_and_convert_info_plist(
            scratch,
            tools,
            in_name,
            "plutil convert CI extension Info.plist",
        )?;
        let parsed = validate_extension_info_plist(&xml, ext, None)?;
        ci_ext_dicts.push(parsed);
    }

    for (fw_idx, in_name) in &ci_inspected.fw_plist_in_names {
        let fw_name = &app.allowed_embedded_frameworks[*fw_idx];
        let xml = read_and_convert_info_plist(
            scratch,
            tools,
            in_name,
            "plutil convert CI embedded framework Info.plist",
        )?;
        validate_framework_info_plist(&xml, fw_name)?;
    }

    // Allocate strictly monotonic build number (> baseline, > installed, > high-water).
    let floor = status_floor.max(ledger.high_water_build);
    let (build_number, prepare_step) = match ledger.releases.get(&release_id) {
        Some(existing)
            if existing.source_commit == source_commit
                && existing.prepared.is_none()
                && matches!(existing.delivery, DeliveryState::NotStarted)
                && existing.build_number > status_floor =>
        {
            let next_step = existing.prepare_step.checked_add(1).ok_or_else(|| {
                ActionError::coded(error_code::PREPARE_FAILED, "prepare step overflow")
            })?;
            (existing.build_number, next_step.max(1))
        }
        Some(existing) => {
            let next_build = floor.checked_add(1).ok_or_else(|| {
                ActionError::coded(error_code::PREPARE_FAILED, "build number overflow")
            })?;
            let next_step = existing.prepare_step.checked_add(1).ok_or_else(|| {
                ActionError::coded(error_code::PREPARE_FAILED, "prepare step overflow")
            })?;
            (next_build, next_step.max(1))
        }
        None => {
            let next_build = floor.checked_add(1).ok_or_else(|| {
                ActionError::coded(error_code::PREPARE_FAILED, "build number overflow")
            })?;
            (next_build, 1)
        }
    };
    if build_number > ledger.high_water_build {
        ledger.high_water_build = build_number;
    }
    ledger.releases.insert(
        release_id.clone(),
        ReleaseRecord {
            release_id: release_id.clone(),
            repository: repository.clone(),
            source_commit: source_commit.clone(),
            ci_run_id,
            ci_run_attempt,
            ci_artifact_id,
            build_number,
            prepare_step,
            prepared: None,
            delivery: DeliveryState::NotStarted,
        },
    );
    store.save_ledger(&ledger, error_code::PREPARE_FAILED)?;

    // Extract via ditto, stamp CFBundleVersion on outer + every extension Info.plist, repack via ditto.
    let work_dir_str = path_str(&scratch.work_dir, error_code::PREPARE_FAILED)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::PREPARE_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &["-m", "0700", work_dir_str, out_dir_str],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "create ios-delivery prepare directories",
    )?;

    let in_zip_str = path_str(&in_zip_path, error_code::PREPARE_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            in_zip_str,
            work_dir_str,
        ],
        DITTO_TIMEOUT,
        error_code::PREPARE_FAILED,
        "ditto extract CI unsigned iOS app",
    )?;

    let (app_dir, outer_plist_path, ext_plist_paths) =
        verify_extracted_plist_paths(&scratch.work_dir, app)?;
    let build_num_str = build_number.to_string();

    for plist_path in std::iter::once(&outer_plist_path).chain(ext_plist_paths.iter()) {
        let plist_str = path_str(plist_path, error_code::PREPARE_FAILED)?;
        tools.run(
            PLUTIL_PATH,
            &[
                "-replace",
                "CFBundleVersion",
                "-string",
                &build_num_str,
                plist_str,
            ],
            QUICK_TOOL_TIMEOUT,
            error_code::PREPARE_FAILED,
            "plutil stamp CFBundleVersion",
        )?;
    }
    verify_extracted_plist_paths(&scratch.work_dir, app)?;

    let out_zip = scratch.out_dir.join("unsigned.zip");
    let app_dir_str = path_str(&app_dir, error_code::PREPARE_FAILED)?;
    let out_zip_str = path_str(&out_zip, error_code::PREPARE_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-c",
            "-k",
            "--keepParent",
            "--norsrc",
            "--noextattr",
            "--noacl",
            app_dir_str,
            out_zip_str,
        ],
        DITTO_TIMEOUT,
        error_code::PREPARE_FAILED,
        "ditto repack stamped iOS app",
    )?;

    // Seal repacked unsigned.zip into root-owned in/unsigned.zip and prove ONLY CFBundleVersion changed.
    let (unsigned_bytes, unsigned_sha) = scratch
        .seal_user_file_to_in(
            &["out", "unsigned.zip"],
            "unsigned.zip",
            MAX_UNSIGNED_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;

    let inspected = inspect_unsigned_ios_zip(scratch, "unsigned.zip", "stamped", app)?;
    verify_only_info_plists_changed(&ci_inspected.files, &inspected.files, app)?;

    let stamped_outer_xml = read_and_convert_info_plist(
        scratch,
        tools,
        &inspected.outer_plist_in_name,
        "plutil convert stamped outer Info.plist",
    )?;
    let (marketing_version, stamped_outer_dict) =
        validate_outer_info_plist(&stamped_outer_xml, app, &source_commit, Some(build_number))?;
    if marketing_version != ci_marketing_version {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "stamped outer Info.plist marketing version differs from verified CI archive",
        ));
    }
    ci_outer_dict.insert(
        "CFBundleVersion".into(),
        plist::Value::String(build_num_str.clone()),
    );
    if ci_outer_dict != stamped_outer_dict {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "stamping CFBundleVersion unexpectedly altered other outer Info.plist entries",
        ));
    }

    for ((ext_idx, in_name), ci_ext_dict) in inspected
        .ext_plist_in_names
        .iter()
        .zip(ci_ext_dicts.iter_mut())
    {
        let ext = &app.extensions[*ext_idx];
        let xml = read_and_convert_info_plist(
            scratch,
            tools,
            in_name,
            "plutil convert stamped extension Info.plist",
        )?;
        let stamped_ext_dict = validate_extension_info_plist(&xml, ext, Some(build_number))?;
        ci_ext_dict.insert(
            "CFBundleVersion".into(),
            plist::Value::String(build_num_str.clone()),
        );
        if *ci_ext_dict != stamped_ext_dict {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "stamping CFBundleVersion unexpectedly altered other extension Info.plist entries",
            ));
        }
    }

    // Assemble immutable evidence JSON, retain privately, and persist ledger.
    let build_host = format!("ci-run-{ci_run_id}-attempt-{ci_run_attempt}");
    let evidence_bytes_vec = build_evidence_json(
        &target_id,
        &device_alias,
        &release_id,
        &repository,
        &source_commit,
        ci_run_id,
        ci_run_attempt,
        ci_artifact_id,
        input.sha256.as_str(),
        &build_host,
        app,
        &marketing_version,
        build_number,
        &unsigned_sha,
        unsigned_bytes,
        &inspected.files,
    )?;
    let evidence_sha = hex_digest(&Sha256::digest(&evidence_bytes_vec));
    let evidence_len = evidence_bytes_vec.len() as u64;

    let unsigned_bytes_vec = scratch
        .read_in_file("unsigned.zip", MAX_UNSIGNED_ARCHIVE_BYTES)
        .map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to read immutable unsigned zip for retention",
            )
        })?;
    if hex_digest(&Sha256::digest(&unsigned_bytes_vec)) != unsigned_sha {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "immutable unsigned zip digest changed before retention",
        ));
    }
    store.retain_prepared(
        &release_id,
        &source_commit,
        &unsigned_bytes_vec,
        &evidence_bytes_vec,
    )?;

    if let Some(rec) = ledger.releases.get_mut(&release_id) {
        rec.prepared = Some(PreparedRecord {
            marketing_version: marketing_version.clone(),
            unsigned_sha256: unsigned_sha.clone(),
            unsigned_bytes,
            evidence_sha256: evidence_sha.clone(),
            evidence_bytes: evidence_len,
            ci_unsigned_sha256: input.sha256.as_str().to_owned(),
            build_host,
            prepared_at: Utc::now(),
        });
    }
    store.save_ledger(&ledger, error_code::PREPARE_FAILED)?;

    let receipt = IosDeliveryReceipt::Prepared {
        target_id,
        device_alias,
        release_id,
        source_commit,
        marketing_version,
        build_number: build_num_str,
        unsigned_sha256: Sha256Hex::parse(&unsigned_sha).ok_or_else(|| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "invalid computed unsigned SHA-256",
            )
        })?,
        evidence_sha256: Sha256Hex::parse(&evidence_sha).ok_or_else(|| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "invalid computed evidence SHA-256",
            )
        })?,
        status: IosDeliveryStatus::Prepared,
        app_launched: false,
        unsigned_bytes: Some(unsigned_bytes),
    };
    serde_json::to_value(receipt).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "failed to serialize prepared receipt",
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn run_deliver(
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    store: &DeliveryStore,
    policy: &IosDeliveryPolicy,
    app: &IosAppPolicy,
    device: &IosDeliveryDevice,
    target_id: TargetId,
    device_alias: String,
    release_id: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
    build_number_str: String,
    unsigned_sha256: Sha256Hex,
    evidence_sha256: Sha256Hex,
) -> Result<Value, ActionError> {
    let build_number = parse_build_number(&build_number_str).ok_or_else(|| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            "build_number must be a positive base-10 decimal integer",
        )
    })?;

    let mut ledger = store.load_ledger(app.baseline_build_number, error_code::EVIDENCE_INVALID)?;
    let Some(record) = ledger.releases.get(&release_id).cloned() else {
        return Err(ActionError::coded(
            error_code::EVIDENCE_INVALID,
            "no prepared iOS release exists for release_id",
        ));
    };
    let Some(prep) = record.prepared.clone() else {
        return Err(ActionError::coded(
            error_code::EVIDENCE_INVALID,
            "iOS release has not completed prepare phase",
        ));
    };
    if record.source_commit != source_commit
        || record.ci_run_id != ci_run_id
        || record.ci_run_attempt != ci_run_attempt
        || record.build_number != build_number
        || prep.unsigned_sha256 != unsigned_sha256.as_str()
        || prep.evidence_sha256 != evidence_sha256.as_str()
    {
        return Err(ActionError::coded(
            error_code::EVIDENCE_INVALID,
            "deliver order does not match the exact prepared iOS release run",
        ));
    }

    let (retained_zip, retained_evidence) = store.load_retained_verified(
        &release_id,
        &source_commit,
        unsigned_sha256.as_str(),
        prep.unsigned_bytes,
        evidence_sha256.as_str(),
        prep.evidence_bytes,
    )?;

    let ios_script = stage_embedded_ios_release_py(scratch, error_code::DELIVER_FAILED)?;
    let spec_path = stage_app_spec_json(
        scratch,
        policy,
        &device_alias,
        device,
        app,
        error_code::DELIVER_FAILED,
    )?;

    let mut transitioned_from_not_started = false;
    match &record.delivery {
        DeliveryState::Completed {
            status: done_status,
            marketing_version,
            build_number: done_build,
            unsigned_sha256: done_unsigned,
            evidence_sha256: done_evidence,
            signed_sha256,
            ..
        } => {
            if *done_build != build_number
                || done_unsigned != unsigned_sha256.as_str()
                || done_evidence != evidence_sha256.as_str()
            {
                return Err(ActionError::coded(
                    error_code::EVIDENCE_INVALID,
                    "completed delivery record conflicts with deliver order bindings",
                ));
            }
            let signed_parsed = signed_sha256
                .as_deref()
                .map(|s| {
                    Sha256Hex::parse(s).ok_or_else(|| {
                        ActionError::coded(
                            error_code::DELIVER_FAILED,
                            "stored signed_sha256 is invalid",
                        )
                    })
                })
                .transpose()?;
            let replay_status = match done_status {
                IosDeliveryStatus::Installed | IosDeliveryStatus::AlreadyInstalled => {
                    if signed_parsed.is_none() {
                        return Err(ActionError::coded(
                            error_code::DELIVER_FAILED,
                            "completed installed delivery record is missing signed_sha256",
                        ));
                    }
                    IosDeliveryStatus::AlreadyInstalled
                }
                IosDeliveryStatus::SkippedEqual => {
                    if signed_parsed.is_some() {
                        return Err(ActionError::coded(
                            error_code::DELIVER_FAILED,
                            "completed skipped_equal delivery record must not carry signed_sha256",
                        ));
                    }
                    IosDeliveryStatus::SkippedEqual
                }
                IosDeliveryStatus::Prepared => {
                    return Err(ActionError::coded(
                        error_code::DELIVER_FAILED,
                        "corrupt completed delivery status",
                    ));
                }
            };
            let receipt = IosDeliveryReceipt::Delivered {
                target_id,
                device_alias,
                release_id,
                source_commit,
                marketing_version: marketing_version.clone(),
                build_number: build_number_str,
                unsigned_sha256,
                evidence_sha256,
                status: replay_status,
                app_launched: false,
                signed_sha256: signed_parsed,
            };
            return serde_json::to_value(receipt).map_err(|_| {
                ActionError::coded(
                    error_code::DELIVER_FAILED,
                    "failed to serialize delivered receipt",
                )
            });
        }
        DeliveryState::InProgress {
            build_number: prior_build,
            unsigned_sha256: prior_unsigned,
            evidence_sha256: prior_evidence,
            ..
        } => {
            if *prior_build != build_number
                || prior_unsigned != unsigned_sha256.as_str()
                || prior_evidence != evidence_sha256.as_str()
            {
                return Err(ActionError::coded(
                    error_code::EVIDENCE_INVALID,
                    "prior in-progress delivery conflicts with deliver order bindings",
                ));
            }
            let live = run_ios_release_status(tools, &ios_script, &spec_path)?;
            let device_has_exact_build = live.installed_build == Some(build_number)
                && live.installed_version.as_deref() == Some(prep.marketing_version.as_str());
            let matches_retained_artifact = live.last_verified_install_unsigned_sha.as_deref()
                == Some(unsigned_sha256.as_str())
                || live.last_good_signed_unsigned_sha.as_deref() == Some(unsigned_sha256.as_str())
                || live.pending_install_unsigned_sha.as_deref() == Some(unsigned_sha256.as_str());
            if !(device_has_exact_build && matches_retained_artifact) {
                return Err(ActionError::coded(
                    error_code::DELIVER_FAILED,
                    "prior delivery ended ambiguously without confirmed install; refusing fresh signing",
                ));
            }
        }
        DeliveryState::NotStarted => {
            if let Some(rec) = ledger.releases.get_mut(&release_id) {
                rec.delivery = DeliveryState::InProgress {
                    started_at: Utc::now(),
                    build_number,
                    unsigned_sha256: unsigned_sha256.as_str().to_owned(),
                    evidence_sha256: evidence_sha256.as_str().to_owned(),
                };
            }
            store.save_ledger(&ledger, error_code::DELIVER_FAILED)?;
            transitioned_from_not_started = true;
        }
    }

    // Stage retained immutable bytes for primary_user (`0400`).
    for (name, data) in [
        ("deliver-unsigned.zip", retained_zip.as_slice()),
        ("deliver-evidence.json", retained_evidence.as_slice()),
    ] {
        let mut f = scratch
            .create_in_file(name)
            .map_err(|err| ActionError::coded(error_code::DELIVER_FAILED, err))?;
        f.write_all(data).map_err(|_| {
            ActionError::coded(error_code::DELIVER_FAILED, "failed to stage delivery input")
        })?;
        scratch
            .seal_in_file_fd(&f)
            .map_err(|err| ActionError::coded(error_code::DELIVER_FAILED, err))?;
    }

    let deliver_dir = scratch.user_dir.join("deliver");
    let deliver_dir_str = path_str(&deliver_dir, error_code::DELIVER_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &["-m", "0700", deliver_dir_str],
        QUICK_TOOL_TIMEOUT,
        error_code::DELIVER_FAILED,
        "create user deliver directory",
    )?;
    let user_zip = deliver_dir.join("unsigned.zip");
    let user_evidence = deliver_dir.join("evidence.json");
    let in_zip_path = scratch.in_file_path("deliver-unsigned.zip");
    let in_ev_path = scratch.in_file_path("deliver-evidence.json");
    let in_zip_str = path_str(&in_zip_path, error_code::DELIVER_FAILED)?;
    let in_ev_str = path_str(&in_ev_path, error_code::DELIVER_FAILED)?;
    let user_zip_str = path_str(&user_zip, error_code::DELIVER_FAILED)?;
    let user_ev_str = path_str(&user_evidence, error_code::DELIVER_FAILED)?;

    tools.run(
        CP_PATH,
        &[in_zip_str, user_zip_str],
        QUICK_TOOL_TIMEOUT,
        error_code::DELIVER_FAILED,
        "stage unsigned zip for ios_release.py",
    )?;
    tools.run(
        CP_PATH,
        &[in_ev_str, user_ev_str],
        QUICK_TOOL_TIMEOUT,
        error_code::DELIVER_FAILED,
        "stage evidence json for ios_release.py",
    )?;
    tools.run(
        CHMOD_PATH,
        &["0400", user_zip_str, user_ev_str],
        QUICK_TOOL_TIMEOUT,
        error_code::DELIVER_FAILED,
        "lock permissions on staged delivery inputs",
    )?;

    // Execute embedded generic `ios_release.py release` using `--flag=val` single argv tokens.
    let script_str = path_str(&ios_script, error_code::DELIVER_FAILED)?;
    let spec_str = path_str(&spec_path, error_code::DELIVER_FAILED)?;
    let release_budget = tools.remaining_budget()?;
    let spec_arg = format!("--spec-json={spec_str}");
    let artifact_arg = format!("--artifact={user_zip_str}");
    let evidence_arg = format!("--evidence={user_ev_str}");
    let sha_arg = format!("--expected-sha256={unsigned_sha256}");
    let ev_sha_arg = format!("--expected-evidence-sha256={evidence_sha256}");
    let release_args = [
        "-I",
        script_str,
        "release",
        spec_arg.as_str(),
        artifact_arg.as_str(),
        evidence_arg.as_str(),
        sha_arg.as_str(),
        ev_sha_arg.as_str(),
    ];
    let out = tools.run_raw(
        PYTHON3_PATH,
        &release_args,
        release_budget,
        error_code::DELIVER_FAILED,
        "ios_release.py release",
    )?;

    if !out.success {
        let mapped = classify_ios_release_failure(&out, error_code::DELIVER_FAILED);
        if transitioned_from_not_started && is_guaranteed_pre_sign_refusal(&out, mapped.code()) {
            if let Some(rec) = ledger.releases.get_mut(&release_id) {
                rec.delivery = DeliveryState::NotStarted;
            }
            let _ = store.save_ledger(&ledger, error_code::DELIVER_FAILED);
        }
        return Err(mapped);
    }

    let parsed: Value = serde_json::from_str(out.stdout.trim()).map_err(|_| {
        ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py release returned invalid JSON",
        )
    })?;
    if parsed.get("schema").and_then(Value::as_str) != Some(RESULT_SCHEMA) {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py release returned unexpected schema",
        ));
    }
    let status = match parsed.get("status").and_then(Value::as_str) {
        Some("installed") => IosDeliveryStatus::Installed,
        Some("already_installed") => IosDeliveryStatus::AlreadyInstalled,
        Some("skipped_equal") => IosDeliveryStatus::SkippedEqual,
        _ => {
            return Err(ActionError::coded(
                error_code::DELIVER_FAILED,
                "ios_release.py release returned unexpected delivery status",
            ));
        }
    };
    if parsed.get("app_launched").and_then(Value::as_bool) != Some(false) {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py release did not confirm app_launched=false",
        ));
    }
    if parsed.get("target_id").and_then(Value::as_str) != Some(target_id.as_str())
        || parsed.get("device_alias").and_then(Value::as_str) != Some(device_alias.as_str())
        || parsed.get("bundle_id").and_then(Value::as_str) != Some(app.bundle_id.as_str())
        || parsed.get("version").and_then(Value::as_str) != Some(prep.marketing_version.as_str())
        || parsed.get("build_number").and_then(Value::as_str) != Some(build_number_str.as_str())
        || parsed.get("release_id").and_then(Value::as_str) != Some(release_id.as_str())
        || parsed.get("commit").and_then(Value::as_str) != Some(source_commit.as_str())
        || parsed
            .get("unsigned_archive_sha256")
            .and_then(Value::as_str)
            != Some(unsigned_sha256.as_str())
    {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py release result bindings did not match deliver order",
        ));
    }

    let signed_sha256 = match parsed.get("signed_archive_sha256").and_then(Value::as_str) {
        Some(hex) => Some(Sha256Hex::parse(hex).ok_or_else(|| {
            ActionError::coded(
                error_code::DELIVER_FAILED,
                "ios_release.py returned invalid signed_archive_sha256",
            )
        })?),
        None => None,
    };
    if matches!(
        status,
        IosDeliveryStatus::Installed | IosDeliveryStatus::AlreadyInstalled
    ) && signed_sha256.is_none()
    {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py omitted signed_archive_sha256 for installed release",
        ));
    }
    if status == IosDeliveryStatus::SkippedEqual && signed_sha256.is_some() {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py returned unexpected signed_archive_sha256 for skipped_equal",
        ));
    }

    if build_number > ledger.high_water_build {
        ledger.high_water_build = build_number;
    }
    if let Some(rec) = ledger.releases.get_mut(&release_id) {
        rec.delivery = DeliveryState::Completed {
            status,
            marketing_version: prep.marketing_version.clone(),
            build_number,
            unsigned_sha256: unsigned_sha256.as_str().to_owned(),
            evidence_sha256: evidence_sha256.as_str().to_owned(),
            signed_sha256: signed_sha256.as_ref().map(|s| s.as_str().to_owned()),
            completed_at: Utc::now(),
        };
    }
    store.save_ledger(&ledger, error_code::DELIVER_FAILED)?;

    let receipt = IosDeliveryReceipt::Delivered {
        target_id,
        device_alias,
        release_id,
        source_commit,
        marketing_version: prep.marketing_version,
        build_number: build_number_str,
        unsigned_sha256,
        evidence_sha256,
        status,
        app_launched: false,
        signed_sha256,
    };
    serde_json::to_value(receipt).map_err(|_| {
        ActionError::coded(
            error_code::DELIVER_FAILED,
            "failed to serialize delivered receipt",
        )
    })
}

fn path_str<'a>(path: &'a Path, code: &'static str) -> Result<&'a str, ActionError> {
    path.to_str()
        .ok_or_else(|| ActionError::coded(code, "workspace path is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::Cursor;

    use orbit_agent::lane::HubKey;
    use orbit_proto::bulk::Carrier;
    use orbit_proto::ios_delivery::release_id_for_target;
    use orbit_proto::macos_signing::ObjectKey;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    #[cfg(not(target_os = "macos"))]
    use crate::mac_test_hub::TestHub;
    #[cfg(target_os = "macos")]
    use crate::macos::test_hub::TestHub;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_ARTIFACT_ID: u64 = 555_111;
    const SAMPLE_SIGNED_SHA: &str =
        "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const TEST_HOST: &str = "delivery-mac";
    const TEST_TEAM_ID: &str = "TEAM123456";
    const TEST_UDID: &str = "00008110-001234567890001E";
    const TEST_COREDEVICE: &str = "11111111-2222-3333-4444-555555555555";

    /// Serializes `ios_delivery` unit tests sharing `("acme-ios", "primary-phone")` so parallel
    /// `cargo test` threads do not trip over the process-wide non-blocking [`ACTIVE_DELIVERIES`].
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn build_arm64_ios_macho_with_filetype(platform: u32, filetype: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        buf[8..12].copy_from_slice(&0u32.to_le_bytes()); // CPU_SUBTYPE_ARM64_ALL
        buf[12..16].copy_from_slice(&filetype.to_le_bytes());
        buf[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        buf[20..24].copy_from_slice(&24u32.to_le_bytes()); // sizeofcmds = 24
        buf[32..36].copy_from_slice(&0x32u32.to_le_bytes()); // LC_BUILD_VERSION
        buf[36..40].copy_from_slice(&24u32.to_le_bytes());
        buf[40..44].copy_from_slice(&platform.to_le_bytes());
        buf
    }

    fn build_arm64_ios_macho(platform: u32) -> Vec<u8> {
        build_arm64_ios_macho_with_filetype(platform, MH_EXECUTE)
    }

    fn build_arm64_ios_dylib(platform: u32) -> Vec<u8> {
        build_arm64_ios_macho_with_filetype(platform, MH_DYLIB)
    }

    fn framework_plist_xml(
        bundle_id: &str,
        exec_name: &str,
        package_type: &str,
        extra_xml: &str,
    ) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleExecutable</key><string>{exec_name}</string>
  <key>CFBundlePackageType</key><string>{package_type}</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleSupportedPlatforms</key><array><string>iPhoneOS</string></array>
{extra_xml}</dict></plist>"#
        )
    }

    fn acme_policy(with_extensions: bool) -> IosDeliveryPolicy {
        let mut devices = BTreeMap::new();
        devices.insert(
            "primary-phone".to_owned(),
            IosDeliveryDevice {
                name: "Acme Test Phone".to_owned(),
                udid: Some(TEST_UDID.to_owned()),
                coredevice_id: Some(TEST_COREDEVICE.to_owned()),
            },
        );
        devices.insert(
            "spare-phone".to_owned(),
            IosDeliveryDevice {
                name: "Spare Phone".to_owned(),
                udid: None,
                coredevice_id: None,
            },
        );
        let extensions = if with_extensions {
            vec![
                IosExtensionPolicy {
                    bundle_name: "AcmeAutoFill.appex".to_owned(),
                    bundle_id: "com.example.acme.ios.autofill".to_owned(),
                    executable_name: "AcmeAutoFill".to_owned(),
                    extension_point: "com.apple.authentication-services-credential-provider-ui"
                        .to_owned(),
                    profile_path: "acme-autofill.mobileprovision".to_owned(),
                    xcent_path: "acme-autofill.xcent".to_owned(),
                    required_app_groups: vec!["group.com.example.acme.shared".to_owned()],
                    required_keychain_access_groups: vec![format!(
                        "{TEST_TEAM_ID}.com.example.acme.shared"
                    )],
                    requires_autofill_credential_provider: true,
                    allowed_resource_bundles: Vec::new(),
                    allowed_safari_js: Vec::new(),
                },
                IosExtensionPolicy {
                    bundle_name: "AcmeSafari.appex".to_owned(),
                    bundle_id: "com.example.acme.ios.safari".to_owned(),
                    executable_name: "AcmeSafari".to_owned(),
                    extension_point: SAFARI_WEB_EXTENSION_POINT.to_owned(),
                    profile_path: "acme-safari.mobileprovision".to_owned(),
                    xcent_path: "acme-safari.xcent".to_owned(),
                    required_app_groups: vec!["group.com.example.acme.shared".to_owned()],
                    required_keychain_access_groups: Vec::new(),
                    requires_autofill_credential_provider: false,
                    allowed_resource_bundles: vec!["WebAssets.bundle".to_owned()],
                    allowed_safari_js: vec!["background.js".to_owned(), "content.js".to_owned()],
                },
            ]
        } else {
            Vec::new()
        };
        let mut extra_plist = BTreeMap::new();
        extra_plist.insert("CFBundleDisplayName".to_owned(), "Acme".to_owned());

        IosDeliveryPolicy {
            schema: 1,
            identity: policy_config::IosDeliveryIdentity {
                team_id: TEST_TEAM_ID.to_owned(),
                certificate_class: "Apple Development".to_owned(),
                config_dir: "acme-ios-signing".to_owned(),
            },
            devices,
            apps: vec![IosAppPolicy {
                id: "acme-ios".to_owned(),
                allowed_devices: vec!["primary-phone".to_owned()],
                allowed_repositories: vec!["acme/mobile-app".to_owned()],
                bundle_name: "Acme.app".to_owned(),
                bundle_id: "com.example.acme.ios".to_owned(),
                executable_name: "Acme".to_owned(),
                commit_plist_key: "OrbitAppCommit".to_owned(),
                baseline_build_number: 100,
                profile_path: "acme.mobileprovision".to_owned(),
                xcent_path: "acme-release.xcent".to_owned(),
                required_app_groups: vec!["group.com.example.acme.shared".to_owned()],
                required_keychain_access_groups: vec![format!(
                    "{TEST_TEAM_ID}.com.example.acme.shared"
                )],
                requires_autofill_credential_provider: false,
                required_associated_domains: Vec::new(),
                allowed_embedded_frameworks: Vec::new(),
                extra_required_plist_values: extra_plist,
                extensions,
            }],
        }
    }

    fn host_with_policy(home: PathBuf, policy: Option<IosDeliveryPolicy>) -> HostState {
        HostState {
            node: TEST_HOST.into(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "builder".into(),
                uid: 501,
                gid: 20,
                home,
            }),
            delivery_policy: policy,
            simulate_unprivileged_fs: true,
        }
    }

    fn outer_plist_xml(version: &str, build: &str, commit: &str, dup_key: bool) -> String {
        let dup = if dup_key {
            "  <key>CFBundleIdentifier</key><string>com.example.evil</string>\n"
        } else {
            ""
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.ios</string>
{dup}  <key>CFBundleExecutable</key><string>Acme</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleDisplayName</key><string>Acme</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{build}</string>
  <key>OrbitAppCommit</key><string>{commit}</string>
  <key>LSRequiresIPhoneOS</key><true/>
  <key>UIDeviceFamily</key><array><integer>1</integer></array>
  <key>NSAppTransportSecurity</key><dict><key>NSAllowsArbitraryLoads</key><false/></dict>
</dict></plist>"#
        )
    }

    fn ext_plist_xml(
        bundle_id: &str,
        exec_name: &str,
        ext_point: &str,
        build: &str,
        dup_key: bool,
    ) -> String {
        let dup = if dup_key {
            "  <key>CFBundleExecutable</key><string>Evil</string>\n"
        } else {
            ""
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleExecutable</key><string>{exec_name}</string>
{dup}  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleVersion</key><string>{build}</string>
  <key>NSExtension</key><dict>
    <key>NSExtensionPointIdentifier</key><string>{ext_point}</string>
  </dict>
</dict></plist>"#
        )
    }

    #[derive(Default)]
    struct ZipFixtureOpts {
        include_extensions: bool,
        include_framework: bool,
        framework_binary_override: Option<Vec<u8>>,
        framework_plist_override: Option<String>,
        extra_dir: Option<String>,
        extra_entry: Option<(String, Vec<u8>, u32)>,
        add_symlink: Option<(String, String)>,
        outer_dup_key: bool,
        ext_dup_key: bool,
    }

    fn build_acme_zip(opts: ZipFixtureOpts) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);

            writer.add_directory("Acme.app/", dir_opts).unwrap();
            writer.start_file("Acme.app/Info.plist", file_opts).unwrap();
            writer
                .write_all(
                    outer_plist_xml("2.1.0", "1", SAMPLE_COMMIT, opts.outer_dup_key).as_bytes(),
                )
                .unwrap();
            writer.start_file("Acme.app/Acme", exec_opts).unwrap();
            writer.write_all(&build_arm64_ios_macho(2)).unwrap();
            writer.start_file("Acme.app/Assets.car", file_opts).unwrap();
            writer.write_all(b"asset-bytes").unwrap();

            if opts.include_extensions {
                writer.add_directory("Acme.app/PlugIns/", dir_opts).unwrap();

                writer
                    .add_directory("Acme.app/PlugIns/AcmeAutoFill.appex/", dir_opts)
                    .unwrap();
                writer
                    .start_file("Acme.app/PlugIns/AcmeAutoFill.appex/Info.plist", file_opts)
                    .unwrap();
                writer
                    .write_all(
                        ext_plist_xml(
                            "com.example.acme.ios.autofill",
                            "AcmeAutoFill",
                            "com.apple.authentication-services-credential-provider-ui",
                            "1",
                            opts.ext_dup_key,
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                writer
                    .start_file(
                        "Acme.app/PlugIns/AcmeAutoFill.appex/AcmeAutoFill",
                        exec_opts,
                    )
                    .unwrap();
                writer.write_all(&build_arm64_ios_macho(2)).unwrap();

                writer
                    .add_directory("Acme.app/PlugIns/AcmeSafari.appex/", dir_opts)
                    .unwrap();
                writer
                    .start_file("Acme.app/PlugIns/AcmeSafari.appex/Info.plist", file_opts)
                    .unwrap();
                writer
                    .write_all(
                        ext_plist_xml(
                            "com.example.acme.ios.safari",
                            "AcmeSafari",
                            SAFARI_WEB_EXTENSION_POINT,
                            "1",
                            false,
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                writer
                    .start_file("Acme.app/PlugIns/AcmeSafari.appex/AcmeSafari", exec_opts)
                    .unwrap();
                writer.write_all(&build_arm64_ios_macho(2)).unwrap();
                writer
                    .start_file("Acme.app/PlugIns/AcmeSafari.appex/background.js", file_opts)
                    .unwrap();
                writer.write_all(b"console.log('bg');").unwrap();
                writer
                    .add_directory(
                        "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/",
                        dir_opts,
                    )
                    .unwrap();
                writer
                    .start_file(
                        "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/icon.png",
                        file_opts,
                    )
                    .unwrap();
                writer.write_all(b"png-bytes").unwrap();
            }

            if opts.include_framework {
                writer
                    .add_directory("Acme.app/Frameworks/", dir_opts)
                    .unwrap();
                writer
                    .add_directory("Acme.app/Frameworks/RuntimeEngine.framework/", dir_opts)
                    .unwrap();
                let fw_plist = opts.framework_plist_override.unwrap_or_else(|| {
                    framework_plist_xml("com.example.RuntimeEngine", "RuntimeEngine", "FMWK", "")
                });
                writer
                    .start_file(
                        "Acme.app/Frameworks/RuntimeEngine.framework/Info.plist",
                        file_opts,
                    )
                    .unwrap();
                writer.write_all(fw_plist.as_bytes()).unwrap();
                let fw_bin = opts
                    .framework_binary_override
                    .unwrap_or_else(|| build_arm64_ios_dylib(2));
                writer
                    .start_file(
                        "Acme.app/Frameworks/RuntimeEngine.framework/RuntimeEngine",
                        exec_opts,
                    )
                    .unwrap();
                writer.write_all(&fw_bin).unwrap();
                writer
                    .start_file(
                        "Acme.app/Frameworks/RuntimeEngine.framework/PrivacyInfo.xcprivacy",
                        file_opts,
                    )
                    .unwrap();
                writer
                    .write_all(b"<plist version=\"1.0\"><dict/></plist>")
                    .unwrap();
            }

            if let Some(dir_path) = opts.extra_dir {
                writer.add_directory(dir_path, dir_opts).unwrap();
            }

            if let Some((path, data, mode)) = opts.extra_entry {
                let extra_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(mode);
                writer.start_file(path, extra_opts).unwrap();
                writer.write_all(&data).unwrap();
            }
            if let Some((link_path, target)) = opts.add_symlink {
                writer.add_symlink(link_path, target, file_opts).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    struct FakeObjectChannel {
        objects: HashMap<String, Vec<u8>>,
    }

    impl FakeObjectChannel {
        fn with_object(key: &str, bytes: Vec<u8>) -> Self {
            let mut objects = HashMap::new();
            objects.insert(key.to_owned(), bytes);
            Self { objects }
        }
    }

    impl ObjectChannel for FakeObjectChannel {
        fn out_bucket(&self) -> String {
            "orbit-out-delivery".into()
        }

        fn download(
            &self,
            object: &str,
            dest: &Path,
            expected: &Stored,
        ) -> Result<(u64, String), String> {
            let data = self
                .objects
                .get(object)
                .ok_or_else(|| format!("missing object {object}"))?;
            if data.len() as u64 > expected.bytes {
                return Err("object exceeds limit".into());
            }
            fs::write(dest, data).map_err(|err| format!("write dest: {err}"))?;
            Ok((data.len() as u64, hex_digest(&Sha256::digest(data))))
        }

        fn upload(&self, _object: &str, _src: &Path, _limit: u64) -> Result<(u64, String), String> {
            Err("ios_delivery does not upload".into())
        }
    }

    fn fake_ditto_extract(zip_path: &Path, dst_dir: &Path) {
        let file = fs::File::open(zip_path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let out_path = dst_dir.join(entry.mangled_name().unwrap());
            if entry.is_dir() {
                fs::create_dir_all(&out_path).unwrap();
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                fs::write(&out_path, bytes).unwrap();
                if let Some(mode) = entry.unix_mode() {
                    fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o777))
                        .unwrap();
                }
            }
        }
    }

    fn fake_ditto_pack(src_app_dir: &Path, out_zip: &Path) {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let root_name = src_app_dir.file_name().unwrap().to_str().unwrap();

            fn walk(writer: &mut ZipWriter<&mut Cursor<Vec<u8>>>, dir: &Path, prefix: &str) {
                let dir_opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(0o755);
                writer
                    .add_directory(format!("{prefix}/"), dir_opts)
                    .unwrap();
                let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let path = entry.path();
                    let name = entry.file_name().into_string().unwrap();
                    let rel = format!("{prefix}/{name}");
                    let meta = fs::symlink_metadata(&path).unwrap();
                    if meta.is_dir() {
                        walk(writer, &path, &rel);
                    } else {
                        let mode = meta.mode() & 0o777;
                        let opts = SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Stored)
                            .unix_permissions(mode);
                        writer.start_file(rel, opts).unwrap();
                        writer.write_all(&fs::read(&path).unwrap()).unwrap();
                    }
                }
            }

            walk(&mut writer, src_app_dir, root_name);
            writer.finish().unwrap();
        }
        fs::write(out_zip, cursor.into_inner()).unwrap();
    }

    struct FakeDeliveryTools {
        calls: RefCell<Vec<Vec<String>>>,
        installed_build: Option<String>,
        stamped_plists: RefCell<Vec<String>>,
        captured_spec: RefCell<Option<Value>>,
        /// Optional `(path_suffix, find, replace)` mutation applied during `plutil -replace`
        /// to test post-stamp full `plist::Value` integrity enforcement.
        stamp_mutation: Option<(String, String, String)>,
    }

    impl FakeDeliveryTools {
        fn new(installed_build: Option<&str>) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                installed_build: installed_build.map(str::to_owned),
                stamped_plists: RefCell::new(Vec::new()),
                captured_spec: RefCell::new(None),
                stamp_mutation: None,
            }
        }

        fn with_stamp_mutation(
            mut self,
            path_suffix: impl Into<String>,
            find: impl Into<String>,
            replace: impl Into<String>,
        ) -> Self {
            self.stamp_mutation = Some((path_suffix.into(), find.into(), replace.into()));
            self
        }
    }

    impl ToolRunner for FakeDeliveryTools {
        fn run(&self, argv: &[String], _timeout: Duration) -> Result<ToolOutput, ToolRunError> {
            self.calls.borrow_mut().push(argv.to_vec());
            let env_idx = argv.iter().position(|a| a == app_sign::ENV_PATH).unwrap();
            let tool_idx = argv[env_idx + 1..]
                .iter()
                .position(|a| {
                    matches!(
                        a.as_str(),
                        LAUNCHCTL_PATH
                            | SYSCTL_PATH
                            | SCUTIL_PATH
                            | HOSTNAME_PATH
                            | MKDIR_PATH
                            | CP_PATH
                            | CHMOD_PATH
                            | DITTO_PATH
                            | PLUTIL_PATH
                            | PYTHON3_PATH
                    )
                })
                .map(|rel| env_idx + 1 + rel)
                .expect("known tool");
            let tool = argv[tool_idx].as_str();
            let args = &argv[tool_idx + 1..];
            let ok = |stdout: String| {
                Ok(ToolOutput {
                    success: true,
                    code: Some(0),
                    stdout,
                    stderr: String::new(),
                })
            };
            match tool {
                LAUNCHCTL_PATH => ok("Aqua\n".into()),
                SYSCTL_PATH => ok("0\n".into()),
                SCUTIL_PATH | HOSTNAME_PATH => ok(format!("{TEST_HOST}\n")),
                MKDIR_PATH => {
                    let dirs = if args.first().map(String::as_str) == Some("-m") {
                        &args[2..]
                    } else {
                        args
                    };
                    for dir in dirs {
                        fs::create_dir_all(dir).unwrap();
                    }
                    ok(String::new())
                }
                CP_PATH => {
                    fs::write(&args[1], fs::read(&args[0]).unwrap()).unwrap();
                    ok(String::new())
                }
                CHMOD_PATH => {
                    let mode = u32::from_str_radix(&args[0], 8).unwrap();
                    for path in &args[1..] {
                        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
                    }
                    ok(String::new())
                }
                DITTO_PATH => {
                    if args.first().map(String::as_str) == Some("-x") {
                        fake_ditto_extract(
                            Path::new(&args[args.len() - 2]),
                            Path::new(&args[args.len() - 1]),
                        );
                        ok(String::new())
                    } else {
                        fake_ditto_pack(
                            Path::new(&args[args.len() - 2]),
                            Path::new(&args[args.len() - 1]),
                        );
                        ok(String::new())
                    }
                }
                PLUTIL_PATH => {
                    if args.first().map(String::as_str) == Some("-convert") {
                        ok(fs::read_to_string(args.last().unwrap()).unwrap())
                    } else {
                        let key = &args[1];
                        let val = &args[3];
                        let plist_path = Path::new(&args[4]);
                        self.stamped_plists
                            .borrow_mut()
                            .push(plist_path.to_string_lossy().into_owned());
                        let mut xml = fs::read_to_string(plist_path).unwrap();
                        let marker = format!("<key>{key}</key><string>");
                        let start = xml.find(&marker).unwrap() + marker.len();
                        let end = start + xml[start..].find("</string>").unwrap();
                        xml.replace_range(start..end, val);
                        if let Some((suffix, find, replace)) = &self.stamp_mutation
                            && plist_path.to_string_lossy().ends_with(suffix)
                        {
                            assert!(
                                xml.contains(find),
                                "test fixture missing expected snippet {find:?}"
                            );
                            xml = xml.replacen(find, replace, 1);
                        }
                        fs::write(plist_path, xml).unwrap();
                        ok(String::new())
                    }
                }
                PYTHON3_PATH => {
                    assert_eq!(args[0], "-I");
                    let subcmd = args[2].as_str();
                    let spec_arg = args.iter().find(|a| a.starts_with("--spec-json=")).unwrap();
                    let spec_path = spec_arg.strip_prefix("--spec-json=").unwrap();
                    let spec: Value =
                        serde_json::from_str(&fs::read_to_string(spec_path).unwrap()).unwrap();
                    *self.captured_spec.borrow_mut() = Some(spec.clone());
                    match subcmd {
                        "status" => ok(json!({
                            "schema": RESULT_SCHEMA,
                            "status": "ok",
                            "host": TEST_HOST,
                            "target_id": spec["app"]["id"],
                            "device_alias": spec["device"]["alias"],
                            "bundle_id": spec["app"]["bundle_id"],
                            "app_installed": self.installed_build.is_some(),
                            "installed_version": self.installed_build.as_ref().map(|_| "2.0.0"),
                            "installed_build": self.installed_build,
                            "ledger_high_water_build": null,
                            "last_verified_install": null,
                            "last_good_signed": null,
                            "pending_install": null,
                        })
                        .to_string()),
                        "release" => {
                            let ev_arg =
                                args.iter().find(|a| a.starts_with("--evidence=")).unwrap();
                            let ev_path = ev_arg.strip_prefix("--evidence=").unwrap();
                            let ev: Value =
                                serde_json::from_str(&fs::read_to_string(ev_path).unwrap())
                                    .unwrap();
                            let sha_arg = args
                                .iter()
                                .find(|a| a.starts_with("--expected-sha256="))
                                .unwrap();
                            let expected_sha = sha_arg.strip_prefix("--expected-sha256=").unwrap();
                            ok(json!({
                                "schema": RESULT_SCHEMA,
                                "status": "installed",
                                "installed": true,
                                "skipped": false,
                                "idempotent_replay": false,
                                "app_launched": false,
                                "target_id": spec["app"]["id"],
                                "device_alias": spec["device"]["alias"],
                                "bundle_id": spec["app"]["bundle_id"],
                                "version": ev["artifact"]["marketing_version"],
                                "build_number": ev["artifact"]["build_number"],
                                "release_id": ev["release_id"],
                                "commit": ev["source"]["commit"],
                                "unsigned_archive_sha256": expected_sha,
                                "signed_archive_sha256": SAMPLE_SIGNED_SHA,
                            })
                            .to_string())
                        }
                        other => Err(ToolRunError::Failed(format!("unexpected subcmd {other}"))),
                    }
                }
                other => Err(ToolRunError::Failed(format!("unexpected tool {other}"))),
            }
        }
    }

    fn prepare_params(target_id: &str, device_alias: &str, repo: &str, zip_bytes: &[u8]) -> Value {
        let tid = TargetId::parse(target_id).unwrap();
        let order = IosDeliveryOrder::Prepare {
            release_id: release_id_for_target(&tid, SAMPLE_COMMIT).unwrap(),
            target_id: tid,
            device_alias: device_alias.into(),
            repository: repo.into(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 99,
            ci_run_attempt: 1,
            ci_artifact_id: SAMPLE_ARTIFACT_ID,
            input: IosObjectInput {
                object_key: ObjectKey::parse("ios-in-acme-0123456789abcdef").unwrap(),
                sha256: Sha256Hex::parse(&hex_digest(&Sha256::digest(zip_bytes))).unwrap(),
                bytes: zip_bytes.len() as u64,
                carrier: Carrier::Nats,
            },
        };
        serde_json::to_value(order).unwrap()
    }

    #[test]
    fn fails_closed_on_missing_policy_unknown_target_unauthorized_device_and_repo() {
        let _serial = serial_guard();
        let state_dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let zip = build_acme_zip(ZipFixtureOpts::default());
        let objects = FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
        let tools = FakeDeliveryTools::new(Some("100"));

        // Missing ios-delivery.toml -> HOST_REFUSED
        let err = run_with_controls(
            &host_with_policy(home.path().to_path_buf(), None),
            state_dir.path(),
            Some(&objects),
            &tools,
            &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::HOST_REFUSED);

        let host = host_with_policy(home.path().to_path_buf(), Some(acme_policy(false)));

        // Unknown target_id -> POLICY_VIOLATION
        let err = run_with_controls(
            &host,
            state_dir.path(),
            Some(&objects),
            &tools,
            &prepare_params("unknown-app", "primary-phone", "acme/mobile-app", &zip),
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // Unauthorized device_alias (spare-phone exists in devices, not in app.allowed_devices) -> POLICY_VIOLATION
        let err = run_with_controls(
            &host,
            state_dir.path(),
            Some(&objects),
            &tools,
            &prepare_params("acme-ios", "spare-phone", "acme/mobile-app", &zip),
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // Unauthorized repository -> POLICY_VIOLATION
        let err = run_with_controls(
            &host,
            state_dir.path(),
            Some(&objects),
            &tools,
            &prepare_params("acme-ios", "primary-phone", "evil/fork", &zip),
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    }

    /// The Mac's own order decode and lane bring the archive into the prepare phase. What the Hub holds must be what the order
    /// names, and a transfer that did not happen can be tried again.
    #[test]
    fn prepares_from_the_bulk_lane_and_refuses_other_content() {
        let _serial = serial_guard();
        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::serve(dir.path());
        let pinned = HubKey::new(Some(hub.key()));
        let objects = app_sign::LaneObjectChannel {
            lane: hub.lane(TEST_HOST, pinned, &dir.path().join("lane")),
            prefix: "orbit".into(),
            node: TEST_HOST.into(),
        };
        let home = tempfile::tempdir().unwrap();
        let host = host_with_policy(home.path().to_path_buf(), Some(acme_policy(false)));
        let zip = build_acme_zip(ZipFixtureOpts::default());
        let mut params = prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip);
        params["input"]["carrier"] = json!("bulk");
        let key = params["input"]["object_key"].as_str().unwrap().to_owned();
        let prepare = || {
            let state_dir = tempfile::tempdir().unwrap();
            run_with_controls(
                &host,
                state_dir.path(),
                Some(&objects),
                &FakeDeliveryTools::new(Some("105")),
                &params,
                &RunControls::default(),
            )
        };

        let missing = prepare().unwrap_err();
        assert_eq!(missing.code(), error_code::UNAVAILABLE, "{missing}");
        let mut other = zip.clone();
        *other.last_mut().unwrap() ^= 1;
        hub.keep(&key, &other);
        let refused = prepare().unwrap_err();
        assert_eq!(refused.code(), error_code::EVIDENCE_INVALID, "{refused}");
        hub.keep(&key, &zip);
        let receipt: IosDeliveryReceipt = serde_json::from_value(prepare().unwrap()).unwrap();
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).unwrap();
        receipt.validate_against(&order).unwrap();
        assert_eq!(objects.lane.received().names().unwrap(), [""; 0]);
    }

    #[test]
    fn prepares_and_delivers_zero_extension_and_multi_extension_apps_with_monotonic_stamping() {
        let _serial = serial_guard();
        for with_extensions in [false, true] {
            let state_dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let host = host_with_policy(
                home.path().to_path_buf(),
                Some(acme_policy(with_extensions)),
            );
            let zip = build_acme_zip(ZipFixtureOpts {
                include_extensions: with_extensions,
                ..Default::default()
            });
            let objects =
                FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
            let tools = FakeDeliveryTools::new(Some("105"));

            let prep_val = run_with_controls(
                &host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
                &RunControls::default(),
            )
            .expect("prepare succeeds");
            let prep: IosDeliveryReceipt = serde_json::from_value(prep_val).unwrap();
            let IosDeliveryReceipt::Prepared {
                target_id,
                device_alias,
                release_id,
                source_commit,
                marketing_version,
                build_number,
                unsigned_sha256,
                evidence_sha256,
                status,
                app_launched,
                ..
            } = prep
            else {
                panic!("expected Prepared receipt");
            };
            assert_eq!(target_id.as_str(), "acme-ios");
            assert_eq!(device_alias, "primary-phone");
            assert_eq!(marketing_version, "2.1.0");
            assert_eq!(build_number, "106"); // > max(baseline=100, installed=105)
            assert_eq!(status, IosDeliveryStatus::Prepared);
            assert!(!app_launched);

            // Verify plutil stamped outer Info.plist AND every declared extension Info.plist.
            let stamped = tools.stamped_plists.borrow();
            let expected_count = if with_extensions { 3 } else { 1 };
            assert_eq!(stamped.len(), expected_count, "stamped plists: {stamped:?}");
            drop(stamped);

            // Verify isolated per-(target_id, device_alias) ledger path.
            let ledger_path = state_dir
                .path()
                .join("ios-delivery/acme-ios/primary-phone/ledger.json");
            assert!(ledger_path.is_file());

            // Deliver using exact prepared bindings.
            let deliver_order = IosDeliveryOrder::Deliver {
                target_id,
                device_alias,
                release_id,
                source_commit,
                ci_run_id: 99,
                ci_run_attempt: 1,
                build_number,
                unsigned_sha256,
                evidence_sha256,
            };
            let deliv_val = run_with_controls(
                &host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &serde_json::to_value(&deliver_order).unwrap(),
                &RunControls::default(),
            )
            .expect("deliver succeeds");
            let deliv: IosDeliveryReceipt = serde_json::from_value(deliv_val).unwrap();
            deliv
                .validate_against(&deliver_order)
                .expect("delivered receipt matches order");

            // Confirm synthesized app-spec.json carried local team_id and extensions.
            let spec = tools.captured_spec.borrow().clone().expect("spec captured");
            assert_eq!(spec["identity"]["team_id"], TEST_TEAM_ID);
            assert_eq!(
                spec["app"]["extensions"].as_array().unwrap().len(),
                if with_extensions { 2 } else { 0 }
            );
        }
    }

    #[test]
    fn zip_validation_rejects_plugins_symlinks_signatures_profiles_macho_unlisted_js_and_dup_xml_keys()
     {
        let _serial = serial_guard();
        let home = tempfile::tempdir().unwrap();

        // 1. Unexpected PlugIns/ when policy declares 0 extensions.
        let host_no_ext = host_with_policy(home.path().to_path_buf(), Some(acme_policy(false)));
        let zip_with_ext = build_acme_zip(ZipFixtureOpts {
            include_extensions: true,
            ..Default::default()
        });
        let run_case = |host: &HostState, zip: Vec<u8>| {
            let state_dir = tempfile::tempdir().unwrap();
            let objects =
                FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
            let tools = FakeDeliveryTools::new(None);
            run_with_controls(
                host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
                &RunControls::default(),
            )
            .unwrap_err()
        };

        assert_eq!(
            run_case(&host_no_ext, zip_with_ext).code(),
            error_code::POLICY_VIOLATION
        );

        let host_ext = host_with_policy(home.path().to_path_buf(), Some(acme_policy(true)));

        // 2. Undeclared .appex inside PlugIns/.
        let err = run_case(
            &host_ext,
            build_acme_zip(ZipFixtureOpts {
                include_extensions: true,
                extra_entry: Some((
                    "Acme.app/PlugIns/Evil.appex/Info.plist".into(),
                    b"plist".to_vec(),
                    0o644,
                )),
                ..Default::default()
            }),
        );
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 3. Embedded .mobileprovision / .provisionprofile / _codesignature (case-insensitive!).
        for bad_path in [
            "Acme.app/embedded.MOBILEPROVISION",
            "Acme.app/PlugIns/AcmeAutoFill.appex/foo.ProvisionProfile",
            "Acme.app/_codesignature/CodeResources",
            "Acme.app/PlugIns/AcmeSafari.appex/_CoDeSiGnAtUrE/CodeResources",
        ] {
            let err = run_case(
                &host_ext,
                build_acme_zip(ZipFixtureOpts {
                    include_extensions: true,
                    extra_entry: Some((bad_path.into(), b"data".to_vec(), 0o644)),
                    ..Default::default()
                }),
            );
            assert_eq!(
                err.code(),
                error_code::POLICY_VIOLATION,
                "{bad_path} must be refused"
            );
        }

        // 4. Symlink inside ZIP.
        let err = run_case(
            &host_ext,
            build_acme_zip(ZipFixtureOpts {
                include_extensions: true,
                add_symlink: Some(("Acme.app/link".into(), "/etc/passwd".into())),
                ..Default::default()
            }),
        );
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 5. Mach-O hidden inside allowed_resource_bundles.
        let err = run_case(
            &host_ext,
            build_acme_zip(ZipFixtureOpts {
                include_extensions: true,
                extra_entry: Some((
                    "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/sneaky.bin".into(),
                    build_arm64_ios_macho(2),
                    0o644,
                )),
                ..Default::default()
            }),
        );
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 6. Unlisted .js inside Safari extension or .js inside non-Safari extension.
        for bad_js in [
            "Acme.app/PlugIns/AcmeSafari.appex/unlisted.js",
            "Acme.app/PlugIns/AcmeSafari.appex/WebAssets.bundle/background.js",
            "Acme.app/PlugIns/AcmeAutoFill.appex/background.js",
        ] {
            let err = run_case(
                &host_ext,
                build_acme_zip(ZipFixtureOpts {
                    include_extensions: true,
                    extra_entry: Some((bad_js.into(), b"alert(1);".to_vec(), 0o644)),
                    ..Default::default()
                }),
            );
            assert_eq!(
                err.code(),
                error_code::POLICY_VIOLATION,
                "{bad_js} must be refused"
            );
        }

        // 7. Pre-plutil raw XML duplicate <key> on outer Info.plist and on extension Info.plist.
        let err = run_case(
            &host_ext,
            build_acme_zip(ZipFixtureOpts {
                include_extensions: true,
                outer_dup_key: true,
                ..Default::default()
            }),
        );
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        let err = run_case(
            &host_ext,
            build_acme_zip(ZipFixtureOpts {
                include_extensions: true,
                ext_dup_key: true,
                ..Default::default()
            }),
        );
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    }

    #[test]
    fn active_delivery_lock_isolates_per_target_and_device_alias() {
        let _serial = serial_guard();
        let g1 = ActiveDeliveryGuard::try_acquire("acme-ios", "primary-phone").expect("first lock");
        let busy = ActiveDeliveryGuard::try_acquire("acme-ios", "primary-phone")
            .err()
            .expect("same target+device must fail busy");
        assert_eq!(busy.code(), error_code::BUSY);
        let _g2 =
            ActiveDeliveryGuard::try_acquire("acme-ios", "spare-phone").expect("other device ok");
        let _g3 =
            ActiveDeliveryGuard::try_acquire("other-ios", "primary-phone").expect("other app ok");
        drop(g1);
        let _g4 =
            ActiveDeliveryGuard::try_acquire("acme-ios", "primary-phone").expect("reacquire ok");
    }

    #[test]
    fn post_stamp_check_rejects_non_string_plist_mutations_on_outer_and_extension() {
        let _serial = serial_guard();
        let home = tempfile::tempdir().unwrap();
        let host = host_with_policy(home.path().to_path_buf(), Some(acme_policy(true)));
        let zip = build_acme_zip(ZipFixtureOpts {
            include_extensions: true,
            ..Default::default()
        });

        let cases = [
            // Boolean flip in outer Info.plist
            (
                "Acme.app/Info.plist",
                "<key>LSRequiresIPhoneOS</key><true/>",
                "<key>LSRequiresIPhoneOS</key><false/>",
            ),
            // Array mutation in outer Info.plist
            (
                "Acme.app/Info.plist",
                "<key>UIDeviceFamily</key><array><integer>1</integer></array>",
                "<key>UIDeviceFamily</key><array><integer>1</integer><integer>2</integer></array>",
            ),
            // Nested dict mutation in outer Info.plist (e.g. ATS weakening)
            (
                "Acme.app/Info.plist",
                "<key>NSAllowsArbitraryLoads</key><false/>",
                "<key>NSAllowsArbitraryLoads</key><true/>",
            ),
            // Extra non-string entry injected into extension Info.plist
            (
                "Acme.app/PlugIns/AcmeAutoFill.appex/Info.plist",
                "</dict></plist>",
                "  <key>UIFileSharingEnabled</key><true/>\n</dict></plist>",
            ),
        ];

        for (suffix, find, replace) in cases {
            let state_dir = tempfile::tempdir().unwrap();
            let objects =
                FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
            let tools =
                FakeDeliveryTools::new(Some("105")).with_stamp_mutation(suffix, find, replace);
            let err = run_with_controls(
                &host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
                &RunControls::default(),
            )
            .expect_err("non-string Info.plist mutation during stamping must fail closed");
            assert_eq!(
                err.code(),
                error_code::POLICY_VIOLATION,
                "mutation on {suffix} ({find} -> {replace}) must return POLICY_VIOLATION"
            );
        }
    }

    #[test]
    fn arm64_ios_macho_accepts_capability_bits_in_cpusubtype() {
        let mut macho = build_arm64_ios_macho(2);
        // Set top capability byte (e.g. CPU_SUBTYPE_LIB64 = 0x8000_0000) while keeping subtype 0.
        macho[8..12].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        assert!(is_arm64_ios_execute(&macho));
        assert!(!is_arm64_ios_dylib(&macho));
        // Non-zero low subtype bits (e.g. arm64e = 2) remain rejected.
        macho[8..12].copy_from_slice(&0x8000_0002u32.to_le_bytes());
        assert!(!is_arm64_ios_execute(&macho));

        let dylib = build_arm64_ios_dylib(2);
        assert!(is_arm64_ios_dylib(&dylib));
        assert!(!is_arm64_ios_execute(&dylib));
    }

    #[test]
    fn embedded_frameworks_and_associated_domains_pass_when_allowlisted_and_fail_closed_otherwise()
    {
        let _serial = serial_guard();
        let home = tempfile::tempdir().unwrap();

        let mut policy_with_fw = acme_policy(false);
        policy_with_fw.apps[0].allowed_embedded_frameworks = vec![
            "RuntimeEngine.framework".to_owned(),
            "OptionalKit.framework".to_owned(),
        ];
        policy_with_fw.apps[0].required_associated_domains = vec![
            "applinks:app.example.com".to_owned(),
            "webcredentials:app.example.com".to_owned(),
        ];

        // 1. Valid archive with allowlisted RuntimeEngine.framework (OptionalKit absent -> allowlist semantics).
        {
            let state_dir = tempfile::tempdir().unwrap();
            let host = host_with_policy(home.path().to_path_buf(), Some(policy_with_fw.clone()));
            let zip = build_acme_zip(ZipFixtureOpts {
                include_framework: true,
                ..Default::default()
            });
            let objects =
                FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
            let tools = FakeDeliveryTools::new(Some("105"));
            run_with_controls(
                &host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
                &RunControls::default(),
            )
            .expect("prepare with allowlisted framework succeeds");

            // Only outer Info.plist was stamped (framework Info.plist stays immutable).
            assert_eq!(tools.stamped_plists.borrow().len(), 1);

            // Synthesized app-spec.json carries both new fields.
            let spec = tools.captured_spec.borrow().clone().expect("spec captured");
            assert_eq!(
                spec["app"]["allowed_embedded_frameworks"],
                json!(["RuntimeEngine.framework", "OptionalKit.framework"])
            );
            assert_eq!(
                spec["app"]["required_associated_domains"],
                json!(["applinks:app.example.com", "webcredentials:app.example.com"])
            );
        }

        // 2. Allowlist semantics: policy allows frameworks, archive has zero frameworks -> still succeeds.
        {
            let state_dir = tempfile::tempdir().unwrap();
            let host = host_with_policy(home.path().to_path_buf(), Some(policy_with_fw.clone()));
            let zip = build_acme_zip(ZipFixtureOpts::default());
            let objects =
                FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
            let tools = FakeDeliveryTools::new(Some("105"));
            run_with_controls(
                &host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
                &RunControls::default(),
            )
            .expect("prepare with empty Frameworks/ when allowlist is non-empty succeeds");
        }

        let run_rejected = |host: &HostState, zip: Vec<u8>, label: &str| {
            let state_dir = tempfile::tempdir().unwrap();
            let objects =
                FakeObjectChannel::with_object("ios-in-acme-0123456789abcdef", zip.clone());
            let tools = FakeDeliveryTools::new(None);
            let err = run_with_controls(
                host,
                state_dir.path(),
                Some(&objects),
                &tools,
                &prepare_params("acme-ios", "primary-phone", "acme/mobile-app", &zip),
                &RunControls::default(),
            )
            .unwrap_err();
            assert_eq!(
                err.code(),
                error_code::POLICY_VIOLATION,
                "{label} must return POLICY_VIOLATION (got {err:?})"
            );
        };

        // 3. Frameworks/ rejected when allowed_embedded_frameworks is empty.
        let host_no_fw = host_with_policy(home.path().to_path_buf(), Some(acme_policy(false)));
        run_rejected(
            &host_no_fw,
            build_acme_zip(ZipFixtureOpts {
                include_framework: true,
                ..Default::default()
            }),
            "Frameworks/ when allowlist is empty",
        );

        let host_fw = host_with_policy(home.path().to_path_buf(), Some(policy_with_fw));

        // 4. Unallowlisted framework, wrong casing, stray file under Frameworks/.
        for (label, path) in [
            (
                "unallowlisted framework",
                "Acme.app/Frameworks/Evil.framework/Info.plist",
            ),
            (
                "case-mismatched framework",
                "Acme.app/Frameworks/runtimeengine.framework/Info.plist",
            ),
            (
                "wrong Frameworks casing",
                "Acme.app/frameworks/RuntimeEngine.framework/Info.plist",
            ),
            (
                "stray file under Frameworks",
                "Acme.app/Frameworks/stray.txt",
            ),
        ] {
            run_rejected(
                &host_fw,
                build_acme_zip(ZipFixtureOpts {
                    extra_entry: Some((path.into(), b"data".to_vec(), 0o644)),
                    ..Default::default()
                }),
                label,
            );
        }

        // 5. Wrong Mach-O filetype (MH_EXECUTE instead of MH_DYLIB), non-iOS platform, and fat Mach-O.
        run_rejected(
            &host_fw,
            build_acme_zip(ZipFixtureOpts {
                include_framework: true,
                framework_binary_override: Some(build_arm64_ios_macho(2)),
                ..Default::default()
            }),
            "MH_EXECUTE inside embedded framework",
        );
        run_rejected(
            &host_fw,
            build_acme_zip(ZipFixtureOpts {
                include_framework: true,
                framework_binary_override: Some(build_arm64_ios_dylib(7)), // PLATFORM_IOSSIMULATOR
                ..Default::default()
            }),
            "simulator MH_DYLIB inside embedded framework",
        );
        let mut fat_macho = vec![0u8; 256];
        fat_macho[0..4].copy_from_slice(&0xcafe_babeu32.to_be_bytes());
        run_rejected(
            &host_fw,
            build_acme_zip(ZipFixtureOpts {
                include_framework: true,
                framework_binary_override: Some(fat_macho),
                ..Default::default()
            }),
            "fat Mach-O inside embedded framework",
        );

        // 6. Extra Mach-O, executable resource, script, mobileprovision, nested code bundle, or symlink inside framework.
        for (label, path, data, mode) in [
            (
                "extra Mach-O inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/sneaky.bin",
                build_arm64_ios_dylib(2),
                0o644,
            ),
            (
                "executable data file inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/data.bin",
                b"plain".to_vec(),
                0o755,
            ),
            (
                "script inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/helper.sh",
                b"echo hi".to_vec(),
                0o644,
            ),
            (
                "mobileprovision inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/embedded.mobileprovision",
                b"profile".to_vec(),
                0o644,
            ),
            (
                "nested framework inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/Nested.framework/Info.plist",
                b"plist".to_vec(),
                0o644,
            ),
            (
                "nested dylib inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/extra.dylib",
                b"data".to_vec(),
                0o644,
            ),
            (
                "_CodeSignature inside framework",
                "Acme.app/Frameworks/RuntimeEngine.framework/_CodeSignature/CodeResources",
                b"sig".to_vec(),
                0o644,
            ),
        ] {
            run_rejected(
                &host_fw,
                build_acme_zip(ZipFixtureOpts {
                    include_framework: true,
                    extra_entry: Some((path.into(), data, mode)),
                    ..Default::default()
                }),
                label,
            );
        }

        run_rejected(
            &host_fw,
            build_acme_zip(ZipFixtureOpts {
                include_framework: true,
                add_symlink: Some((
                    "Acme.app/Frameworks/RuntimeEngine.framework/Current".into(),
                    "Versions/A".into(),
                )),
                ..Default::default()
            }),
            "symlink inside embedded framework",
        );

        // 7. Empty allowlisted framework dir missing Info.plist & dylib.
        run_rejected(
            &host_fw,
            build_acme_zip(ZipFixtureOpts {
                extra_dir: Some("Acme.app/Frameworks/RuntimeEngine.framework/".into()),
                ..Default::default()
            }),
            "empty allowlisted framework dir missing Info.plist/binary",
        );

        // 8. Invalid framework Info.plist (wrong package type, wrong executable, invalid bundle id, NSExtension, non-string DTPlatformName).
        for (label, bad_plist) in [
            (
                "wrong CFBundlePackageType",
                framework_plist_xml("com.example.RuntimeEngine", "RuntimeEngine", "APPL", ""),
            ),
            (
                "wrong CFBundleExecutable",
                framework_plist_xml("com.example.RuntimeEngine", "WrongName", "FMWK", ""),
            ),
            (
                "invalid CFBundleIdentifier",
                framework_plist_xml("not_a_bundle_id", "RuntimeEngine", "FMWK", ""),
            ),
            (
                "all-hyphen segment in CFBundleIdentifier",
                framework_plist_xml("-.ExampleLib", "RuntimeEngine", "FMWK", ""),
            ),
            (
                "NSExtension in framework",
                framework_plist_xml(
                    "com.example.RuntimeEngine",
                    "RuntimeEngine",
                    "FMWK",
                    "  <key>NSExtension</key><dict><key>NSExtensionPointIdentifier</key><string>com.apple.test</string></dict>\n",
                ),
            ),
            (
                "non-string integer DTPlatformName",
                framework_plist_xml(
                    "com.example.RuntimeEngine",
                    "RuntimeEngine",
                    "FMWK",
                    "  <key>DTPlatformName</key><integer>1</integer>\n",
                ),
            ),
            (
                "non-string array DTPlatformName",
                framework_plist_xml(
                    "com.example.RuntimeEngine",
                    "RuntimeEngine",
                    "FMWK",
                    "  <key>DTPlatformName</key><array><string>iphoneos</string></array>\n",
                ),
            ),
        ] {
            run_rejected(
                &host_fw,
                build_acme_zip(ZipFixtureOpts {
                    include_framework: true,
                    framework_plist_override: Some(bad_plist),
                    ..Default::default()
                }),
                label,
            );
        }
    }

    #[test]
    fn framework_info_plist_accepts_hyphen_prefixed_segments_and_rejects_malformed_ids_and_dtplatform()
     {
        // Hyphen-prefixed segments (e.g. CocoaPods/SwiftPM `-pkg.ExampleLib`) are accepted for frameworks.
        for valid_id in [
            "-pkg.ExampleLib",
            "com.example.ExampleKit",
            "org.example.-sub-1._lib2",
        ] {
            assert!(
                is_valid_framework_bundle_identifier(valid_id),
                "{valid_id:?} should be valid"
            );
            let xml = framework_plist_xml(
                valid_id,
                "ExampleKit",
                "FMWK",
                "  <key>DTPlatformName</key><string>iphoneos</string>\n",
            );
            validate_framework_info_plist(&xml, "ExampleKit.framework")
                .expect("valid framework Info.plist must pass");
        }

        // Reject all-hyphen/underscore segments, missing dot, leading/trailing dot, `..`, spaces, non-ASCII, overlong.
        let overlong = format!("com.{}", "a".repeat(252));
        for invalid_id in [
            "",
            "-",
            "-.ExampleLib",
            "--.ExampleLib",
            "__.ExampleLib",
            "com.-.ExampleLib",
            "..",
            ".foo.bar",
            "foo.bar.",
            "foo..bar",
            "singlelabel",
            "foo bar.ExampleLib",
            "com.exämple.ExampleLib",
            "com.example.ExampleLib\n",
            overlong.as_str(),
        ] {
            assert!(
                !is_valid_framework_bundle_identifier(invalid_id),
                "{invalid_id:?} must be rejected"
            );
            let xml = framework_plist_xml(invalid_id, "ExampleKit", "FMWK", "");
            assert_eq!(
                validate_framework_info_plist(&xml, "ExampleKit.framework")
                    .unwrap_err()
                    .code(),
                error_code::POLICY_VIOLATION
            );
        }

        // Reject non-string and wrong-string DTPlatformName values.
        for bad_dt in [
            "  <key>DTPlatformName</key><integer>2</integer>\n",
            "  <key>DTPlatformName</key><array><string>iphoneos</string></array>\n",
            "  <key>DTPlatformName</key><string>iphonesimulator</string>\n",
        ] {
            let xml = framework_plist_xml("-pkg.ExampleLib", "ExampleKit", "FMWK", bad_dt);
            assert_eq!(
                validate_framework_info_plist(&xml, "ExampleKit.framework")
                    .unwrap_err()
                    .code(),
                error_code::POLICY_VIOLATION
            );
        }
    }
}
