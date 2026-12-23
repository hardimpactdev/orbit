//! `macos.polar_release`: fail-closed Conn iOS artifact preparation and pinned-device in-place
//! release on a configured physical macOS delivery host.
//!
//! Runs strictly under the root system LaunchDaemon on a physical Mac with a valid root-owned
//! `ios-delivery.toml` policy (`kern.hv_vmm_present == 0`, consistent `LocalHostName` and
//! `hostname -s`), requires a distinct non-root `primary_user` holding the active GUI Aqua
//! console session, and drops privileges via `/bin/launchctl asuser` and
//! `/usr/bin/sudo -n -H -u #<uid> -- /usr/bin/env -i ...` before running any Python or Apple tool.
//!
//! - Embedded trusted `conn/apps/ios/scripts/ios_release.py` is staged into root-owned immutable
//!   `in/ios_release.py` (`0400 root:wheel` + signing-user-only Darwin ACL) and run under
//!   `/usr/local/bin/python3 -I`; untrusted source code is never executed on the host.
//! - `phase = "prepare"` reads live device installed version/build and ledger high-water via
//!   `ios_release.py status`, streams the Hub-staged CI-attested unsigned iOS `Conn.app` ZIP from
//!   the delivery host's JetStream in-bucket, verifies `(sha256, bytes)`, validates ZIP
//!   containment + `Info.plist` (`OrbitAppCommit == source_commit`) + thin arm64 iOS Mach-O,
//!   allocates and persists a strictly monotonic decimal build number (`> max(installed, 144,
//!   local_high_water)`), extracts with `/usr/bin/ditto`, stamps ONLY `CFBundleVersion` via
//!   `/usr/bin/plutil`, repacks with `/usr/bin/ditto`, verifies all non-`Info.plist` files are
//!   byte-identical and all other `Info.plist` keys are unchanged, assembles immutable v2
//!   `evidence.json` on the host, and privately retains both under `<state_dir>/polar-release/`
//!   with zero VMPal VMs.
//! - `phase = "deliver"` revalidates the exact retained prepared run (all 7 order bindings plus
//!   on-disk SHA-256 verification), refuses fresh signing after any ambiguous prior delivery, and
//!   executes embedded `ios_release.py release` (`Conn-Release.xcent`, pinned device config,
//!   strictly newer build only, `app_launched: false`).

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
use orbit_proto::ActionError;
use orbit_proto::macos_signing::Sha256Hex;
use orbit_proto::polar_release::{
    APPROVED_REF, APPROVED_REPOSITORY, CLEANUP_MARGIN, DeliveryStatus, MAX_EVIDENCE_BYTES,
    MAX_UNSIGNED_ARCHIVE_BYTES, POLAR_BASELINE_BUILD_NUMBER, POLAR_BUNDLE_ID, PolarObjectInput,
    PolarOrder, PolarReceipt, error_code, is_valid_marketing_version, is_valid_release_id,
    parse_build_number,
};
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
    is_keychain_interaction_refused, is_macho_header, parse_top_level_plist_strings,
    sanitize_error, u32_le,
};

/// Fixed system tool paths on the delivery Mac. No `PATH` lookup, no shell, no caller override.
pub(crate) const PYTHON3_PATH: &str = "/usr/local/bin/python3";
pub(crate) const SYSCTL_PATH: &str = "/usr/sbin/sysctl";
pub(crate) const SCUTIL_PATH: &str = "/usr/sbin/scutil";
pub(crate) const HOSTNAME_PATH: &str = "/bin/hostname";

/// Embedded trusted `ios_release.py` compiled into `orbit-agent` at deploy time.
pub(crate) const EMBEDDED_IOS_RELEASE_PY: &[u8] =
    include_bytes!("../../../../conn/apps/ios/scripts/ios_release.py");

/// Bounded timeouts for individual host tool invocations.
const QUICK_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const STATUS_TIMEOUT: Duration = Duration::from_secs(90);
const DITTO_TIMEOUT: Duration = Duration::from_secs(120);

/// Archive containment bounds matching `conn/apps/ios/scripts/ios_release.py`.
const MAX_UNSIGNED_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_UNSIGNED_ENTRIES: usize = 4096;
const MAX_CENTRAL_DIR_BYTES: u64 = 8 * 1024 * 1024;
const LEDGER_SCHEMA_VERSION: u32 = 1;
const EVIDENCE_SCHEMA: &str = "conn-ios-unsigned-release-evidence/2";
const RESULT_SCHEMA: &str = "conn-ios-polar-release-result/1";
const BUNDLE_NAME: &str = "Conn.app";
const EXECUTABLE_NAME: &str = "Conn";
const MAIN_EXEC_REL: &str = "Conn";
const INFO_PLIST_REL: &str = "Info.plist";
const INFO_PLIST_BUNDLE_PATH: &str = "Conn.app/Info.plist";

/// Process-wide non-blocking lock: at most one `macos.polar_release` order runs on the host at once.
static POLAR_LOCK: Mutex<()> = Mutex::new(());

/// Host identity and session state inspected before touching host state or Apple tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostState {
    node: String,
    is_macos: bool,
    effective_uid: u32,
    console_uid: Option<u32>,
    primary_user: Option<SigningUser>,
    delivery_policy: Option<policy_config::IosDeliveryPolicy>,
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
) -> Result<(&SigningUser, &policy_config::IosDeliveryPolicy), ActionError> {
    if !state.is_macos {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.polar_release runs on macOS only",
        ));
    }
    if state.node.trim().is_empty() {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.polar_release requires an enrolled node name",
        ));
    }
    let Some(policy) = state.delivery_policy.as_ref() else {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!(
                "macos.polar_release requires a root-owned ios-delivery.toml policy on node {}",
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
                    "macos.polar_release requires the root LaunchDaemon (effective uid 0), refusing agent uid {actual_euid}"
                ),
            ));
        }
    }
    if state.effective_uid != 0 {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            format!(
                "macos.polar_release requires the root LaunchDaemon (effective uid 0), refusing agent uid {}",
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
                    "polar release order reached cleanup margin before completion",
                ));
            }
            let local = self.work_deadline.saturating_duration_since(Instant::now());
            let capped = local.min(remaining_wall);
            if capped.is_zero() {
                return Err(ActionError::coded(
                    "operation.expired",
                    "polar release phase work budget exhausted",
                ));
            }
            return Ok(capped);
        }
        let local = self.work_deadline.saturating_duration_since(Instant::now());
        if local.is_zero() {
            return Err(ActionError::coded(
                "operation.expired",
                "polar release phase work budget exhausted",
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
            "macos.polar_release refuses to execute inside a virtual machine",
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

// ---- Private host ledger & immutable release retention ----------------------

/// Persistent host ledger stored under `<state_dir>/polar-release/ledger.json`.
///
/// Deliberately tolerates legacy v1 fields (`active_clone`, `PreparedRecord::clone_name`) so
/// existing host state upgrades cleanly with zero manual migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PolarLedger {
    schema: u32,
    high_water_build: u64,
    #[serde(default)]
    releases: BTreeMap<String, ReleaseRecord>,
}

impl Default for PolarLedger {
    fn default() -> Self {
        Self {
            schema: LEDGER_SCHEMA_VERSION,
            high_water_build: POLAR_BASELINE_BUILD_NUMBER,
            releases: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReleaseRecord {
    release_id: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
    #[serde(default)]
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
    #[serde(default)]
    ci_unsigned_sha256: String,
    #[serde(default)]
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
        status: DeliveryStatus,
        marketing_version: String,
        build_number: u64,
        unsigned_sha256: String,
        evidence_sha256: String,
        signed_sha256: Option<String>,
        completed_at: DateTime<Utc>,
    },
}

/// Cross-process non-blocking kernel `flock` guard proving no other active Polar worker process
/// owns `<state_dir>/polar-release/` (released automatically by the OS kernel on crash/SIGKILL).
struct PolarOwnerLock {
    file: fs::File,
}

impl Drop for PolarOwnerLock {
    fn drop(&mut self) {
        // SAFETY: `self.file` is a valid open file descriptor exclusively owned by `self`.
        // Explicitly issuing `LOCK_UN` before `close` releases the kernel `flock` associated
        // with this open file description immediately, even if another thread's concurrent
        // `fork()` briefly duplicated the descriptor before `O_CLOEXEC` closes it on `execve()`.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Private root-owned storage under `<state_dir>/polar-release/` holding the monotonic build
/// ledger, cross-process owner lock, and immutable per-release `unsigned.zip` + `evidence.json`.
struct PolarStore {
    root: PathBuf,
    releases_dir: PathBuf,
    ledger_path: PathBuf,
    owner_lock_path: PathBuf,
}

impl PolarStore {
    fn open(state_dir: &Path) -> Result<Self, ActionError> {
        let root = state_dir.join("polar-release");
        let releases_dir = root.join("releases");
        let ledger_path = root.join("ledger.json");
        let owner_lock_path = root.join("owner.lock");
        ensure_private_dir(&root, error_code::PREPARE_FAILED)?;
        ensure_private_dir(&releases_dir, error_code::PREPARE_FAILED)?;
        Ok(Self {
            root,
            releases_dir,
            ledger_path,
            owner_lock_path,
        })
    }

    /// Acquires a non-blocking exclusive kernel `flock(2)` on `<state_dir>/polar-release/owner.lock`.
    /// Returns transient [`error_code::BUSY`] if another active process holds the lock.
    fn try_acquire_owner_lock(&self) -> Result<PolarOwnerLock, ActionError> {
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
                    "failed to open private polar owner lock file",
                )
            })?;
        let meta = file.metadata().map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to stat polar owner lock file",
            )
        })?;
        if !meta.file_type().is_file() || meta.nlink() != 1 {
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "refused unsafe polar owner lock file",
            ));
        }
        app_sign::fchmod_fd(file.as_fd(), 0o600).map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to lock down polar owner lock file",
            )
        })?;
        // SAFETY: `file` is a valid open file descriptor owned by this function.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Err(ActionError::coded(
                    error_code::BUSY,
                    "another active macos.polar_release owner holds the host lock on nick",
                ));
            }
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to acquire host Polar ownership lock",
            ));
        }
        Ok(PolarOwnerLock { file })
    }

    fn load_ledger(&self, err_code: &'static str) -> Result<PolarLedger, ActionError> {
        match open_regular_nofollow(&self.ledger_path, 4 * 1024 * 1024) {
            Ok(bytes) => {
                let mut ledger: PolarLedger = serde_json::from_slice(&bytes).map_err(|_| {
                    ActionError::coded(err_code, "polar release ledger is corrupted")
                })?;
                if ledger.schema != LEDGER_SCHEMA_VERSION {
                    return Err(ActionError::coded(
                        err_code,
                        "polar release ledger schema version is unsupported",
                    ));
                }
                if ledger.high_water_build < POLAR_BASELINE_BUILD_NUMBER {
                    ledger.high_water_build = POLAR_BASELINE_BUILD_NUMBER;
                }
                Ok(ledger)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PolarLedger::default()),
            Err(_) => Err(ActionError::coded(
                err_code,
                "failed to read polar release ledger safely",
            )),
        }
    }

    fn save_ledger(&self, ledger: &PolarLedger, err_code: &'static str) -> Result<(), ActionError> {
        let bytes = serde_json::to_vec_pretty(ledger)
            .map_err(|_| ActionError::coded(err_code, "failed to serialize polar ledger"))?;
        write_atomic_file(&self.root, &self.ledger_path, &bytes, 0o600)
            .map_err(|_| ActionError::coded(err_code, "failed to persist polar release ledger"))
    }

    fn release_dir(&self, release_id: &str) -> Result<PathBuf, ActionError> {
        if !is_valid_release_id(release_id) {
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
        unsigned_zip: &[u8],
        evidence_json: &[u8],
    ) -> Result<(), ActionError> {
        let dir = self.release_dir(release_id)?;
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
        expected_unsigned_sha256: &str,
        expected_unsigned_bytes: u64,
        expected_evidence_sha256: &str,
        expected_evidence_bytes: u64,
    ) -> Result<(Vec<u8>, Vec<u8>), ActionError> {
        let dir = self.release_dir(release_id)?;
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
                ActionError::coded(err_code, "failed to create private polar directory")
            })?;
    }
    let fd = app_sign::open_dir_nofollow(path)
        .map_err(|_| ActionError::coded(err_code, "refused symlinked polar state directory"))?;
    app_sign::fchmod_fd(fd.as_fd(), 0o700)
        .map_err(|_| ActionError::coded(err_code, "failed to lock down polar state directory"))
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
        .prefix(".polar-tmp-")
        .tempfile_in(dir)?;
    tmp.as_file().write_all(data)?;
    tmp.as_file().sync_all()?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
    // Allow replacing an existing 0400 retained file cleanly by unlinking target only after sync.
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

/// Verifies `Conn.app` is a real directory (not a symlink) and `Conn.app/Info.plist` is a real
/// single-link regular file (not a symlink) inside `work_dir`.
fn verify_extracted_plist_path(work_dir: &Path) -> Result<(PathBuf, PathBuf), ActionError> {
    let app_dir = work_dir.join(BUNDLE_NAME);
    let app_meta = fs::symlink_metadata(&app_dir).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "extracted unsigned archive is missing Conn.app directory",
        )
    })?;
    if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "refused symlinked or non-directory Conn.app in prepare workdir",
        ));
    }

    let plist_path = app_dir.join(INFO_PLIST_REL);
    let plist_meta = fs::symlink_metadata(&plist_path).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "extracted Conn.app is missing Info.plist",
        )
    })?;
    if plist_meta.file_type().is_symlink() || !plist_meta.is_file() || plist_meta.nlink() != 1 {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "refused symlinked or non-regular Conn.app/Info.plist in prepare workdir",
        ));
    }
    Ok((app_dir, plist_path))
}

// ---- Embedded `ios_release.py` invocation & output parsing ------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PolarStatusSnapshot {
    installed_version: String,
    installed_build: u64,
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
    file.write_all(EMBEDDED_IOS_RELEASE_PY)
        .map_err(|_| ActionError::coded(err_code, "failed to stage embedded ios_release.py"))?;
    scratch
        .seal_in_file_fd(&file)
        .map_err(|err| ActionError::coded(err_code, err))?;
    Ok(scratch.in_file_path("ios_release.py"))
}

fn run_ios_release_status(
    tools: ToolContext<'_>,
    script_path: &Path,
    policy: &policy_config::IosDeliveryPolicy,
) -> Result<PolarStatusSnapshot, ActionError> {
    let script_str = path_str(script_path, error_code::PREPARE_FAILED)?;
    let (_, device) = policy.primary_device().ok_or_else(|| {
        ActionError::coded(
            error_code::HOST_REFUSED,
            "ios-delivery.toml defines no target device",
        )
    })?;
    let team_id_arg = format!("--team-id={}", policy.identity.team_id);
    let device_name_arg = format!("--device-name={}", device.name);
    let config_dir_arg = format!("--config-dir={}", policy.identity.config_dir);
    let expected_udid_arg = device
        .udid
        .as_deref()
        .map(|udid| format!("--expected-udid={udid}"));
    let mut args = vec![
        "-I",
        script_str,
        "status",
        team_id_arg.as_str(),
        device_name_arg.as_str(),
        config_dir_arg.as_str(),
    ];
    if let Some(udid_arg) = expected_udid_arg.as_deref() {
        args.push(udid_arg);
    }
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
    let installed_version = parsed
        .get("polar_installed_version")
        .and_then(Value::as_str)
        .filter(|v| is_valid_marketing_version(v))
        .ok_or_else(|| {
            ActionError::coded(
                error_code::UNAVAILABLE,
                "ios_release.py status missing valid polar_installed_version",
            )
        })?
        .to_owned();
    let installed_build = parsed
        .get("polar_installed_build")
        .and_then(Value::as_str)
        .and_then(parse_build_number)
        .ok_or_else(|| {
            ActionError::coded(
                error_code::UNAVAILABLE,
                "ios_release.py status missing valid polar_installed_build",
            )
        })?;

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

    Ok(PolarStatusSnapshot {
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

/// Classifies a non-zero `ios_release.py` exit into Orbit's stable Polar error codes.
///
/// Never echoes raw stdout/stderr or sensitive tokens; classifies pre-sign transient vs
/// non-retryable policy/evidence/host errors strictly by exit code and redacted `error_code`.
fn classify_ios_release_failure(out: &ToolOutput, default_code: &'static str) -> ActionError {
    if is_keychain_interaction_refused(out) {
        return ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "non-interactive keychain access unavailable on nick",
        );
    }
    if out.code == Some(4) {
        return ActionError::coded(
            error_code::BUSY,
            "another Conn iOS Polar release holds the signing lock on nick",
        );
    }
    if out.code == Some(3) {
        return ActionError::coded(
            error_code::POLICY_VIOLATION,
            "candidate build refused as downgrade or non-monotonic against Polar/ledger",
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
            "another Conn iOS Polar release holds the signing lock on nick",
        ),
        Some(
            "polar_not_found"
            | "polar_unavailable"
            | "polar_disconnected"
            | "polar_ambiguous"
            | "device_not_found"
            | "devicectl_list_failed"
            | "devicectl_info_failed"
            | "polar_app_not_installed",
        ) => ActionError::coded(
            error_code::UNAVAILABLE,
            "Polar device is unavailable or unreadable from nick",
        ),
        Some(
            "keychain_locked"
            | "keychain_unavailable"
            | "keychain_interaction_refused"
            | "identity_unavailable"
            | "session_unavailable",
        ) => ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "non-interactive signing session or Apple Development identity unavailable on nick",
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
            | "nested_code_refused"),
        ) => ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "ios_release.py refused release due to signing or release policy violation ({})",
                bounded_label(code, 48)
            ),
        ),
        Some(code) => ActionError::coded(
            default_code,
            format!(
                "ios_release.py refused release ({})",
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

/// Returns `true` only when an `ios_release.py release` refusal is guaranteed to have occurred
/// strictly BEFORE `sign_and_verify_bundle` (step 9), making it safe to clear `InProgress`.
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
                | "entitlements_refused"
                | "nested_code_refused"
                | "lock_busy"
                | "polar_not_found"
                | "polar_unavailable"
                | "polar_disconnected"
                | "polar_ambiguous"
                | "polar_app_not_installed"
                | "device_not_found"
                | "devicectl_list_failed"
                | "devicectl_info_failed"
                | "keychain_locked"
                | "keychain_unavailable"
                | "identity_unavailable"
                | "session_unavailable"
                | "host_refused"
                | "vm_refused"
        )
    )
}

// ---- Host inspection of unsigned iOS `Conn.app.zip` & evidence assembly -----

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
}

/// Verifies thin 64-bit little-endian arm64 iOS `MH_EXECUTE` Mach-O (refuses macOS, iOS
/// Simulator, x86_64, fat Mach-O, dylibs, or scripts), matching `ios_release.py`.
fn is_arm64_ios_execute(bytes: &[u8]) -> bool {
    const LC_BUILD_VERSION: u32 = 0x32;
    const LC_VERSION_MIN_IPHONEOS: u32 = 0x25;
    const PLATFORM_IOS: u32 = 2;

    if bytes.len() < 32
        || !is_arm64_macho(bytes)
        || u32_le(bytes, 8) != Some(0) // CPU_SUBTYPE_ARM64_ALL
        || u32_le(bytes, 12) != Some(2)
    // MH_EXECUTE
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

/// Strictly inspects an immutable root-owned unsigned iOS ZIP in `scratch.in_dir` directly from
/// ZIP bytes (matching `ios_release.py` containment rules), captures immutable `Info.plist` and
/// `Conn` executable into `scratch.in_dir`, and returns the deterministic `artifact.files`
/// inventory.
fn inspect_unsigned_ios_zip(
    scratch: &SigningScratch,
    zip_in_name: &str,
    plist_capture_name: &str,
    exec_capture_name: &str,
) -> Result<InspectedIosArchive, ActionError> {
    const FORBIDDEN_TOP_DIRS: &[&str] = &[
        "plugins",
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
    const FORBIDDEN_BUNDLE_SUFFIXES: &[&str] = &[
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

    let bundle_prefix = format!("{BUNDLE_NAME}/");
    let mut seen_lower = BTreeSet::new();
    let mut total_uncompressed = 0u64;
    let mut files_map: BTreeMap<String, EvidenceFileEntry> = BTreeMap::new();
    let mut has_plist = false;
    let mut has_main_exec = false;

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
        if segments.first().copied() != Some(BUNDLE_NAME)
            || segments
                .iter()
                .any(|seg| matches!(*seg, "" | "." | ".." | "__MACOSX") || seg.starts_with("._"))
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "entry outside Conn.app or AppleDouble member refused",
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

        if trimmed == BUNDLE_NAME {
            if !is_dir {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Conn.app root must be a directory",
                ));
            }
            continue;
        }

        let Some(rel) = trimmed.strip_prefix(&bundle_prefix) else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "entry sits outside Conn.app/",
            ));
        };
        let top_seg = rel.split('/').next().unwrap_or(rel).to_ascii_lowercase();
        if FORBIDDEN_TOP_DIRS.contains(&top_seg.as_str()) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "forbidden directory inside Conn.app",
            ));
        }
        for seg in rel.split('/') {
            let lower = seg.to_ascii_lowercase();
            if FORBIDDEN_BUNDLE_SUFFIXES
                .iter()
                .any(|suf| lower.ends_with(suf))
            {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "nested code bundle refused inside Conn.app",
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
                "forbidden file suffix inside Conn.app",
            ));
        }

        let capture_name = match rel {
            INFO_PLIST_REL => {
                has_plist = true;
                Some(plist_capture_name)
            }
            MAIN_EXEC_REL => {
                has_main_exec = true;
                Some(exec_capture_name)
            }
            _ => None,
        };
        let mut capture = match capture_name {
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
        if rel == MAIN_EXEC_REL {
            if (perm & 0o777) != 0o755 {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Conn.app/Conn executable must have mode 0755",
                ));
            }
        } else if (perm & 0o111) != 0 || is_macho_header(head_slice) || is_elf_or_script {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "unexpected executable or binary payload inside Conn.app",
            ));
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

    if !has_plist || !has_main_exec {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Conn.app is missing required Info.plist or Conn executable",
        ));
    }

    let main_bytes = scratch
        .read_in_file(exec_capture_name, MAX_UNSIGNED_EXTRACTED_BYTES)
        .map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to read captured Conn executable",
            )
        })?;
    if !is_arm64_ios_execute(&main_bytes) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Conn.app/Conn is not a thin arm64 iOS MH_EXECUTE binary",
        ));
    }

    Ok(InspectedIosArchive {
        files: files_map.into_values().collect(),
    })
}

/// Verifies every non-`Info.plist` file in the stamped archive matches the CI archive byte-for-byte
/// (same file set, SHA-256, byte size, and Unix permissions).
fn verify_only_info_plist_changed(
    before: &[EvidenceFileEntry],
    after: &[EvidenceFileEntry],
) -> Result<(), ActionError> {
    if before.len() != after.len() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "repacked Conn.app file count differs from verified CI archive",
        ));
    }
    for (orig, stamped) in before.iter().zip(after.iter()) {
        if orig.path != stamped.path {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "repacked Conn.app file list differs from verified CI archive",
            ));
        }
        if orig.path == INFO_PLIST_BUNDLE_PATH {
            if orig.mode != stamped.mode {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "repacked Conn.app/Info.plist permissions changed during version stamping",
                ));
            }
            continue;
        }
        if orig != stamped {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "repacked Conn.app altered a non-Info.plist file during version stamping",
            ));
        }
    }
    Ok(())
}

/// Validates required `Conn.app/Info.plist` keys (including `OrbitAppCommit == expected_commit`
/// and optional `CFBundleVersion`) and returns `(marketing_version, parsed_top_level_strings)`.
fn validate_ios_info_plist(
    xml: &str,
    expected_source_commit: &str,
    expected_build_number: Option<u64>,
) -> Result<(String, BTreeMap<String, String>), ActionError> {
    let plist = parse_top_level_plist_strings(xml)
        .map_err(|err| err.with_code(error_code::POLICY_VIOLATION))?;
    let check = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            _ => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("Info.plist {key} does not match expected Conn iOS release policy"),
            )),
        }
    };
    check("CFBundleIdentifier", POLAR_BUNDLE_ID)?;
    check("CFBundleExecutable", EXECUTABLE_NAME)?;
    check("CFBundlePackageType", "APPL")?;
    check("OrbitAppCommit", expected_source_commit)?;
    if let Some(build_number) = expected_build_number {
        let want_build = build_number.to_string();
        check("CFBundleVersion", &want_build)?;
    }
    let marketing = plist
        .get("CFBundleShortVersionString")
        .filter(|v| is_valid_marketing_version(v))
        .ok_or_else(|| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Info.plist CFBundleShortVersionString is missing or invalid",
            )
        })?
        .clone();
    Ok((marketing, plist))
}

#[allow(clippy::too_many_arguments)]
fn build_evidence_json(
    release_id: &str,
    source_commit: &str,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
    ci_unsigned_sha256: &str,
    build_host: &str,
    marketing_version: &str,
    build_number: u64,
    unsigned_sha256: &str,
    unsigned_bytes: u64,
    files: &[EvidenceFileEntry],
) -> Result<Vec<u8>, ActionError> {
    let filename = format!("Conn-{marketing_version}-{build_number}-unsigned.zip");
    let doc = json!({
        "schema": EVIDENCE_SCHEMA,
        "release_id": release_id,
        "created_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "source": {
            "repository": APPROVED_REPOSITORY,
            "ref": APPROVED_REF,
            "commit": source_commit,
            "scheme": "Conn",
            "configuration": "Release",
            "project_path": "conn/apps/ios/Conn.xcodeproj",
            "ci_artifact_id": ci_artifact_id,
            "ci_unsigned_sha256": ci_unsigned_sha256,
            "build_host": build_host,
        },
        "checks": {
            "ci_verified": true,
            "ci_workflow": ".github/workflows/ci.yml",
            "ci_run_id": ci_run_id,
            "ci_run_attempt": ci_run_attempt,
            "ci_head_sha": source_commit,
            "xcode_tests_passed": true,
            "required_checks_passed": true,
        },
        "artifact": {
            "filename": filename,
            "bundle_name": BUNDLE_NAME,
            "bundle_id": POLAR_BUNDLE_ID,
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

/// Executes one sealed `macos.polar_release` order end-to-end with cancellation/expiry fencing
/// and returns its serialized [`PolarReceipt`]. Every diagnostic is sanitized and strictly
/// bounded before leaving this boundary.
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

    let order: PolarOrder = serde_json::from_value(params.clone()).map_err(|_| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            "invalid macos.polar_release order parameters",
        )
    })?;
    order
        .validate()
        .map_err(|err| ActionError::coded(error_code::VALIDATION_FAILED, err))?;

    let (user, policy) = authorize_host(host)?;

    let Ok(_polar_guard) = POLAR_LOCK.try_lock() else {
        return Err(ActionError::coded(
            error_code::BUSY,
            "another macos.polar_release operation is already active on this host",
        ));
    };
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

    let store = PolarStore::open(state_dir)?;
    let _owner_lock = store.try_acquire_owner_lock()?;

    match order {
        PolarOrder::Prepare {
            release_id,
            source_commit,
            ci_run_id,
            ci_run_attempt,
            ci_artifact_id,
            input,
        } => {
            let objects = objects.ok_or_else(|| {
                ActionError::coded(
                    error_code::UNAVAILABLE,
                    "object channel unavailable for macos.polar_release prepare",
                )
            })?;
            run_prepare(
                tools,
                &scratch,
                &store,
                objects,
                policy,
                release_id,
                source_commit,
                ci_run_id,
                ci_run_attempt,
                ci_artifact_id,
                input,
            )
        }
        PolarOrder::Deliver {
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

#[allow(clippy::too_many_arguments)]
fn run_prepare(
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    store: &PolarStore,
    objects: &dyn ObjectChannel,
    policy: &policy_config::IosDeliveryPolicy,
    release_id: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
    input: PolarObjectInput,
) -> Result<Value, ActionError> {
    // 1. Load ledger and query live target device installed version/build + signing ledger high-water
    //    BEFORE downloading or allocating a build number.
    let mut ledger = store.load_ledger(error_code::PREPARE_FAILED)?;

    let ios_script = stage_embedded_ios_release_py(scratch, error_code::PREPARE_FAILED)?;
    let status = run_ios_release_status(tools, &ios_script, policy)?;

    let status_floor = POLAR_BASELINE_BUILD_NUMBER
        .max(status.installed_build)
        .max(status.ledger_high_water_build.unwrap_or(0))
        .max(status.last_verified_install_build.unwrap_or(0))
        .max(status.last_good_signed_build.unwrap_or(0))
        .max(status.pending_install_build.unwrap_or(0));

    // 2. Preserve delivery ambiguity & completion guards: never overwrite an InProgress or
    //    Completed delivery record for this release_id.
    if let Some(existing) = ledger.releases.get(&release_id) {
        if matches!(existing.delivery, DeliveryState::InProgress { .. }) {
            return Err(ActionError::coded(
                error_code::DELIVER_FAILED,
                "prior Polar delivery for this release_id is in an ambiguous in-progress state; refusing to overwrite or re-prepare",
            ));
        }
        if matches!(existing.delivery, DeliveryState::Completed { .. }) {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Polar release for this release_id is already completed; refusing to overwrite delivery record",
            ));
        }
    }

    // 3. Safe idempotent replay: if this exact prepared run already succeeded for the exact same
    //    CI artifact/digest, retained files re-hash cleanly, and build_number still strictly
    //    exceeds installed Polar + baseline + signing ledger high-water, return the exact receipt
    //    without burning a build number or re-downloading.
    if let Some(existing) = ledger.releases.get(&release_id)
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
                &prep.unsigned_sha256,
                prep.unsigned_bytes,
                &prep.evidence_sha256,
                prep.evidence_bytes,
            )
            .is_ok()
    {
        let receipt = PolarReceipt::Prepared {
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
            unsigned_bytes: prep.unsigned_bytes,
        };
        return serde_json::to_value(receipt).map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to serialize prepared receipt",
            )
        });
    }

    // 4. Stream the CI-verified unsigned ZIP from the host's JetStream in-bucket into root-owned
    //    immutable `in/input.zip` and verify exact `(bytes, sha256)` against the sealed order.
    check_not_fenced(tools.controls)?;
    let in_zip_path = scratch.in_file_path("input.zip");
    let (downloaded_bytes, downloaded_sha) = objects
        .download(input.object.as_str(), &in_zip_path, input.bytes)
        .map_err(|err| {
            ActionError::coded(
                error_code::UNAVAILABLE,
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

    // 5. Inspect immutable `in/input.zip` directly from ZIP bytes (containment, thin arm64 iOS
    //    Mach-O, and Info.plist including `OrbitAppCommit == source_commit`) BEFORE extracting or
    //    allocating a build number.
    let ci_inspected = inspect_unsigned_ios_zip(scratch, "input.zip", "ci-Info.plist", "ci-Conn")?;
    let ci_plist_path = scratch.in_file_path("ci-Info.plist");
    let ci_plist_str = path_str(&ci_plist_path, error_code::POLICY_VIOLATION)?;
    let ci_plist_xml = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", ci_plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::POLICY_VIOLATION,
        "plutil convert CI Conn.app Info.plist",
    )?;
    let (ci_marketing_version, mut ci_plist_strings) =
        validate_ios_info_plist(&ci_plist_xml.stdout, &source_commit, None)?;

    // 6. Allocate and persist strictly monotonic build number (> installed Polar, > 144,
    //    > high-water), reusing an interrupted prepare's build_number under a new numbered step
    //    without burning build allocations.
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

    // 7. Create isolated `0700` work/out directories as `primary_user`, extract CI unsigned ZIP
    //    via `/usr/bin/ditto`, stamp ONLY `CFBundleVersion` via `/usr/bin/plutil`, and repack via
    //    `/usr/bin/ditto`.
    let work_dir_str = path_str(&scratch.work_dir, error_code::PREPARE_FAILED)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::PREPARE_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &["-m", "0700", work_dir_str, out_dir_str],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "create polar prepare directories",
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
        "ditto extract CI unsigned Conn.app",
    )?;

    let (app_dir, extracted_plist_path) = verify_extracted_plist_path(&scratch.work_dir)?;
    let extracted_plist_str = path_str(&extracted_plist_path, error_code::PREPARE_FAILED)?;
    let build_num_str = build_number.to_string();
    tools.run(
        PLUTIL_PATH,
        &[
            "-replace",
            "CFBundleVersion",
            "-string",
            &build_num_str,
            extracted_plist_str,
        ],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "plutil stamp CFBundleVersion",
    )?;
    verify_extracted_plist_path(&scratch.work_dir)?;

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
        "ditto repack stamped Conn.app",
    )?;

    // 8. Seal repacked `user/out/unsigned.zip` into root-owned immutable `in/unsigned.zip`,
    //    re-inspect ZIP + Mach-O + Info.plist, and prove ONLY `CFBundleVersion` changed.
    let (unsigned_bytes, unsigned_sha) = scratch
        .seal_user_file_to_in(
            &["out", "unsigned.zip"],
            "unsigned.zip",
            MAX_UNSIGNED_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;

    let inspected = inspect_unsigned_ios_zip(
        scratch,
        "unsigned.zip",
        "baseline-Info.plist",
        "baseline-Conn",
    )?;
    verify_only_info_plist_changed(&ci_inspected.files, &inspected.files)?;

    let plist_path = scratch.in_file_path("baseline-Info.plist");
    let plist_str = path_str(&plist_path, error_code::POLICY_VIOLATION)?;
    let plist_xml = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::POLICY_VIOLATION,
        "plutil convert stamped Conn.app Info.plist",
    )?;
    let (marketing_version, mut stamped_plist_strings) =
        validate_ios_info_plist(&plist_xml.stdout, &source_commit, Some(build_number))?;
    if marketing_version != ci_marketing_version {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "stamped Conn.app Info.plist marketing version differs from verified CI archive",
        ));
    }
    ci_plist_strings.remove("CFBundleVersion");
    stamped_plist_strings.remove("CFBundleVersion");
    if ci_plist_strings != stamped_plist_strings {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "stamping CFBundleVersion unexpectedly altered other Info.plist keys",
        ));
    }

    // 9. Assemble immutable v2 `evidence.json`, privately retain both, and persist ledger.
    let build_host = format!("ci-run-{ci_run_id}-attempt-{ci_run_attempt}");
    let evidence_bytes_vec = build_evidence_json(
        &release_id,
        &source_commit,
        ci_run_id,
        ci_run_attempt,
        ci_artifact_id,
        input.sha256.as_str(),
        &build_host,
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
    store.retain_prepared(&release_id, &unsigned_bytes_vec, &evidence_bytes_vec)?;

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

    let receipt = PolarReceipt::Prepared {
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
        unsigned_bytes,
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
    store: &PolarStore,
    policy: &policy_config::IosDeliveryPolicy,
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

    // 1. Revalidate the exact same successful prepared run from host ledger + retained files.
    let mut ledger = store.load_ledger(error_code::EVIDENCE_INVALID)?;
    let Some(record) = ledger.releases.get(&release_id).cloned() else {
        return Err(ActionError::coded(
            error_code::EVIDENCE_INVALID,
            "no prepared Polar release exists for release_id",
        ));
    };
    let Some(prep) = record.prepared.clone() else {
        return Err(ActionError::coded(
            error_code::EVIDENCE_INVALID,
            "Polar release has not completed prepare phase",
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
            "deliver order does not match the exact prepared Polar release run",
        ));
    }

    let (retained_zip, retained_evidence) = store.load_retained_verified(
        &release_id,
        unsigned_sha256.as_str(),
        prep.unsigned_bytes,
        evidence_sha256.as_str(),
        prep.evidence_bytes,
    )?;

    // 2. Stage embedded trusted `ios_release.py` into root-owned immutable `in/ios_release.py`.
    let ios_script = stage_embedded_ios_release_py(scratch, error_code::DELIVER_FAILED)?;

    // 3. Enforce idempotent replay and NO fresh signing on ambiguous prior delivery.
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
                DeliveryStatus::Installed | DeliveryStatus::AlreadyInstalled => {
                    if signed_parsed.is_none() {
                        return Err(ActionError::coded(
                            error_code::DELIVER_FAILED,
                            "completed installed delivery record is missing signed_sha256",
                        ));
                    }
                    DeliveryStatus::AlreadyInstalled
                }
                DeliveryStatus::SkippedEqual => {
                    if signed_parsed.is_some() {
                        return Err(ActionError::coded(
                            error_code::DELIVER_FAILED,
                            "completed skipped_equal delivery record must not carry signed_sha256",
                        ));
                    }
                    DeliveryStatus::SkippedEqual
                }
            };
            let receipt = PolarReceipt::Delivered {
                release_id,
                source_commit,
                marketing_version: marketing_version.clone(),
                build_number: build_number_str,
                unsigned_sha256,
                status: replay_status,
                signed_sha256: signed_parsed,
                app_launched: false,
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
            // Ambiguous prior delivery: inspect Polar read-only via `status`. Proceed to
            // `ios_release.py release` ONLY when Polar ALREADY reports this exact build installed
            // matching our artifact (guaranteed idempotent recovery with ZERO fresh signing).
            let live = run_ios_release_status(tools, &ios_script, policy)?;
            let polar_has_exact_build = live.installed_build == build_number
                && live.installed_version == prep.marketing_version;
            let matches_retained_artifact = live.last_verified_install_unsigned_sha.as_deref()
                == Some(unsigned_sha256.as_str())
                || live.last_good_signed_unsigned_sha.as_deref() == Some(unsigned_sha256.as_str())
                || live.pending_install_unsigned_sha.as_deref() == Some(unsigned_sha256.as_str());
            if !(polar_has_exact_build && matches_retained_artifact) {
                return Err(ActionError::coded(
                    error_code::DELIVER_FAILED,
                    "prior Polar delivery ended ambiguously without confirmed install; refusing fresh signing",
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

    // 4. Stage retained immutable bytes into root-owned `in/`, then copy as `primary_user` into
    //    `user/deliver/` (`0400` owned by `primary_user` so `ios_release.py` ownership/private-mode
    //    checks pass while `--expected-sha256` / `--expected-evidence-sha256` pin exact bytes).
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

    // 5. Execute embedded `ios_release.py release` under `/usr/local/bin/python3 -I` as `primary_user`.
    let script_str = path_str(&ios_script, error_code::DELIVER_FAILED)?;
    let (_, device) = policy.primary_device().ok_or_else(|| {
        ActionError::coded(
            error_code::HOST_REFUSED,
            "ios-delivery.toml defines no target device",
        )
    })?;
    let release_budget = tools.remaining_budget()?;
    let team_id_arg = format!("--team-id={}", policy.identity.team_id);
    let device_name_arg = format!("--device-name={}", device.name);
    let config_dir_arg = format!("--config-dir={}", policy.identity.config_dir);
    let expected_udid_arg = device
        .udid
        .as_deref()
        .map(|udid| format!("--expected-udid={udid}"));
    let mut release_args = vec![
        "-I",
        script_str,
        "release",
        team_id_arg.as_str(),
        device_name_arg.as_str(),
        config_dir_arg.as_str(),
        "--artifact",
        user_zip_str,
        "--evidence",
        user_ev_str,
        "--expected-sha256",
        unsigned_sha256.as_str(),
        "--expected-evidence-sha256",
        evidence_sha256.as_str(),
    ];
    if let Some(udid_arg) = expected_udid_arg.as_deref() {
        release_args.push(udid_arg);
    }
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

    // 6. Strictly validate redacted JSON result from `ios_release.py`.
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
        Some("installed") => DeliveryStatus::Installed,
        Some("already_installed") => DeliveryStatus::AlreadyInstalled,
        Some("skipped_equal") => DeliveryStatus::SkippedEqual,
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
    if parsed.get("bundle_id").and_then(Value::as_str) != Some(POLAR_BUNDLE_ID)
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
        DeliveryStatus::Installed | DeliveryStatus::AlreadyInstalled
    ) && signed_sha256.is_none()
    {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py omitted signed_archive_sha256 for installed release",
        ));
    }
    if status == DeliveryStatus::SkippedEqual && signed_sha256.is_some() {
        return Err(ActionError::coded(
            error_code::DELIVER_FAILED,
            "ios_release.py returned unexpected signed_archive_sha256 for skipped_equal",
        ));
    }

    // 7. Atomically record completed delivery in private ledger and return receipt.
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

    let receipt = PolarReceipt::Delivered {
        release_id,
        source_commit,
        marketing_version: prep.marketing_version,
        build_number: build_number_str,
        unsigned_sha256,
        status,
        signed_sha256,
        app_launched: false,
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

    use orbit_proto::macos_signing::ObjectKey;
    use orbit_proto::polar_release::release_id_for_commit;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_ARTIFACT_ID: u64 = 777_888;
    const SAMPLE_SIGNED_SHA: &str =
        "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    /// Serializes `mac_polar_release` tests so parallel `cargo test` threads do not trip over
    /// the process-wide non-blocking [`POLAR_LOCK`].
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    const TEST_DELIVERY_HOST: &str = "workstation-mac";
    const TEST_TEAM_ID: &str = "TEAMID1234";
    const TEST_DEVICE_NAME: &str = "dev-iphone";

    fn test_ios_policy() -> policy_config::IosDeliveryPolicy {
        let mut devices = BTreeMap::new();
        devices.insert(
            "primary".to_owned(),
            policy_config::IosDeliveryDevice {
                name: TEST_DEVICE_NAME.to_owned(),
                udid: None,
                coredevice_id: None,
            },
        );
        policy_config::IosDeliveryPolicy {
            schema: 1,
            identity: policy_config::IosDeliveryIdentity {
                team_id: TEST_TEAM_ID.to_owned(),
                certificate_class: "Apple Development".to_owned(),
                config_dir: "ios-signing".to_owned(),
            },
            devices,
            apps: Vec::new(),
        }
    }

    fn nick_root_host(home: PathBuf) -> HostState {
        HostState {
            node: TEST_DELIVERY_HOST.into(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "operator".into(),
                uid: 501,
                gid: 20,
                home,
            }),
            delivery_policy: Some(test_ios_policy()),
            simulate_unprivileged_fs: true,
        }
    }

    fn build_arm64_ios_macho(platform: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        buf[8..12].copy_from_slice(&0u32.to_le_bytes()); // CPU_SUBTYPE_ARM64_ALL
        buf[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        buf[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        buf[20..24].copy_from_slice(&24u32.to_le_bytes()); // sizeofcmds = 24
        // LC_BUILD_VERSION (0x32, size 24)
        buf[32..36].copy_from_slice(&0x32u32.to_le_bytes());
        buf[36..40].copy_from_slice(&24u32.to_le_bytes());
        buf[40..44].copy_from_slice(&platform.to_le_bytes());
        buf
    }

    fn ios_info_plist(version: &str, build: &str, commit: Option<&str>) -> String {
        let commit_entry = commit
            .map(|sha| format!("  <key>OrbitAppCommit</key><string>{sha}</string>\n"))
            .unwrap_or_default();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{POLAR_BUNDLE_ID}</string>
  <key>CFBundleExecutable</key><string>Conn</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleDisplayName</key><string>Conn</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{build}</string>
{commit_entry}</dict></plist>"#
        )
    }

    fn build_unsigned_ios_zip(
        version: &str,
        build: &str,
        commit: Option<&str>,
        platform: u32,
    ) -> Vec<u8> {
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

            writer.add_directory("Conn.app/", dir_opts).unwrap();
            writer.start_file("Conn.app/Info.plist", file_opts).unwrap();
            writer
                .write_all(ios_info_plist(version, build, commit).as_bytes())
                .unwrap();
            writer.start_file("Conn.app/Conn", exec_opts).unwrap();
            writer.write_all(&build_arm64_ios_macho(platform)).unwrap();
            writer
                .add_directory("Conn.app/Assets.bundle/", dir_opts)
                .unwrap();
            writer
                .start_file("Conn.app/Assets.bundle/Assets.car", file_opts)
                .unwrap();
            writer.write_all(b"ios-assets-bytes").unwrap();
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    struct FakeObjectChannel {
        objects: HashMap<String, Vec<u8>>,
        download_calls: RefCell<Vec<String>>,
        download_error: Option<String>,
        corrupt_sha: bool,
    }

    impl FakeObjectChannel {
        fn with_object(key: &str, bytes: Vec<u8>) -> Self {
            let mut objects = HashMap::new();
            objects.insert(key.to_owned(), bytes);
            Self {
                objects,
                download_calls: RefCell::new(Vec::new()),
                download_error: None,
                corrupt_sha: false,
            }
        }
    }

    impl ObjectChannel for FakeObjectChannel {
        fn out_bucket(&self) -> String {
            "orbit-out-nick".into()
        }

        fn download(&self, object: &str, dest: &Path, limit: u64) -> Result<(u64, String), String> {
            self.download_calls.borrow_mut().push(object.to_owned());
            if let Some(err) = &self.download_error {
                return Err(err.clone());
            }
            let data = self
                .objects
                .get(object)
                .ok_or_else(|| format!("missing object {object}"))?;
            if data.len() as u64 > limit {
                return Err("object exceeds limit".into());
            }
            fs::write(dest, data).map_err(|err| format!("write dest: {err}"))?;
            let sha = if self.corrupt_sha {
                "f".repeat(64)
            } else {
                hex_digest(&Sha256::digest(data))
            };
            Ok((data.len() as u64, sha))
        }

        fn upload(&self, _object: &str, _src: &Path, _limit: u64) -> Result<(u64, String), String> {
            Err("polar_release does not upload to out-bucket".into())
        }
    }

    fn prepare_order_for(
        commit: &str,
        ci_run_id: u64,
        ci_run_attempt: u32,
        object_key: &str,
        zip_bytes: &[u8],
    ) -> PolarOrder {
        let sha = Sha256Hex::parse(&hex_digest(&Sha256::digest(zip_bytes))).unwrap();
        PolarOrder::Prepare {
            release_id: release_id_for_commit(commit).unwrap(),
            source_commit: commit.into(),
            ci_run_id,
            ci_run_attempt,
            ci_artifact_id: SAMPLE_ARTIFACT_ID,
            input: PolarObjectInput {
                object: ObjectKey::parse(object_key).unwrap(),
                sha256: sha,
                bytes: zip_bytes.len() as u64,
            },
        }
    }

    #[derive(Default)]
    struct ToolFaults {
        hv_vmm_present: Option<String>,
        local_host_name: Option<String>,
        managername: Option<String>,
        polar_installed_build: Option<String>,
        ledger_high_water_build: Option<String>,
        pending_install_unsigned_sha: Option<String>,
        status_override: Option<ToolOutput>,
        release_override: Option<ToolOutput>,
        tamper_non_plist_on_repack: bool,
        tamper_extra_plist_key_on_stamp: bool,
    }

    struct FakePolarTools {
        calls: RefCell<Vec<Vec<String>>>,
        faults: ToolFaults,
    }

    impl FakePolarTools {
        fn new(faults: ToolFaults) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                faults,
            }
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

    impl ToolRunner for FakePolarTools {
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
                .expect("known system tool");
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
                LAUNCHCTL_PATH => ok(self
                    .faults
                    .managername
                    .clone()
                    .unwrap_or_else(|| "Aqua\n".into())),
                SYSCTL_PATH => ok(self
                    .faults
                    .hv_vmm_present
                    .clone()
                    .unwrap_or_else(|| "0\n".into())),
                SCUTIL_PATH => ok(self
                    .faults
                    .local_host_name
                    .clone()
                    .unwrap_or_else(|| format!("{TEST_DELIVERY_HOST}\n"))),
                HOSTNAME_PATH => ok(format!("{TEST_DELIVERY_HOST}\n")),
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
                    let data = fs::read(&args[0]).unwrap();
                    fs::write(&args[1], data).unwrap();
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
                        let src = Path::new(&args[args.len() - 2]);
                        let dst = Path::new(&args[args.len() - 1]);
                        fake_ditto_extract(src, dst);
                        ok(String::new())
                    } else if args.first().map(String::as_str) == Some("-c") {
                        let src = Path::new(&args[args.len() - 2]);
                        let dst = Path::new(&args[args.len() - 1]);
                        if self.faults.tamper_non_plist_on_repack {
                            let assets = src.join("Assets.bundle/Assets.car");
                            fs::write(&assets, b"tampered-assets-bytes").unwrap();
                        }
                        fake_ditto_pack(src, dst);
                        ok(String::new())
                    } else {
                        Err(ToolRunError::Failed(format!(
                            "unexpected ditto args: {args:?}"
                        )))
                    }
                }
                PLUTIL_PATH => {
                    if args.first().map(String::as_str) == Some("-convert") {
                        let xml = fs::read_to_string(args.last().unwrap()).unwrap();
                        ok(xml)
                    } else if args.first().map(String::as_str) == Some("-replace") {
                        let key = &args[1];
                        assert_eq!(args[2], "-string");
                        let val = &args[3];
                        let plist_path = Path::new(&args[4]);
                        let mut xml = fs::read_to_string(plist_path).unwrap();
                        let start_marker = format!("<key>{key}</key><string>");
                        if let Some(start) = xml.find(&start_marker) {
                            let val_start = start + start_marker.len();
                            let end_rel = xml[val_start..].find("</string>").unwrap();
                            xml.replace_range(val_start..val_start + end_rel, val);
                        } else {
                            xml = xml.replace(
                                "</dict>",
                                &format!("  <key>{key}</key><string>{val}</string>\n</dict>"),
                            );
                        }
                        if self.faults.tamper_extra_plist_key_on_stamp {
                            xml = xml.replace(
                                "<key>CFBundleDisplayName</key><string>Conn</string>",
                                "<key>CFBundleDisplayName</key><string>Tampered</string>",
                            );
                        }
                        fs::write(plist_path, xml).unwrap();
                        ok(String::new())
                    } else {
                        Err(ToolRunError::Failed(format!(
                            "unexpected plutil args: {args:?}"
                        )))
                    }
                }
                PYTHON3_PATH => {
                    assert_eq!(args.first().map(String::as_str), Some("-I"));
                    let subcmd = args[2].as_str();
                    match subcmd {
                        "status" => {
                            if let Some(ov) = &self.faults.status_override {
                                return Ok(ov.clone());
                            }
                            let build = self
                                .faults
                                .polar_installed_build
                                .as_deref()
                                .unwrap_or("144");
                            let pending =
                                self.faults
                                    .pending_install_unsigned_sha
                                    .as_deref()
                                    .map(|sha| {
                                        json!({
                                            "build_number": build,
                                            "unsigned_archive_sha256": sha,
                                        })
                                    });
                            ok(json!({
                                "schema": RESULT_SCHEMA,
                                "status": "ok",
                                "host": TEST_DELIVERY_HOST,
                                "bundle_id": POLAR_BUNDLE_ID,
                                "device_name": TEST_DEVICE_NAME,
                                "polar_installed_version": "0.1.0",
                                "polar_installed_build": build,
                                "ledger_high_water_build": self.faults.ledger_high_water_build,
                                "last_verified_install": null,
                                "last_good_signed": null,
                                "pending_install": pending
                            })
                            .to_string())
                        }
                        "release" => {
                            if let Some(ov) = &self.faults.release_override {
                                return Ok(ov.clone());
                            }
                            let ev_pos = args.iter().position(|a| a == "--evidence").unwrap();
                            let ev_raw = fs::read_to_string(&args[ev_pos + 1]).unwrap();
                            let ev: Value = serde_json::from_str(&ev_raw).unwrap();
                            assert_eq!(ev["schema"], EVIDENCE_SCHEMA);
                            assert_eq!(ev["source"]["ci_artifact_id"], SAMPLE_ARTIFACT_ID);
                            let sha_pos =
                                args.iter().position(|a| a == "--expected-sha256").unwrap();
                            let expected_sha = &args[sha_pos + 1];
                            let ev_sha_pos = args
                                .iter()
                                .position(|a| a == "--expected-evidence-sha256")
                                .unwrap();
                            assert_eq!(
                                hex_digest(&Sha256::digest(ev_raw.as_bytes())),
                                args[ev_sha_pos + 1]
                            );
                            ok(json!({
                                "schema": RESULT_SCHEMA,
                                "status": "installed",
                                "installed": true,
                                "skipped": false,
                                "idempotent_replay": false,
                                "app_launched": false,
                                "bundle_id": POLAR_BUNDLE_ID,
                                "device_name": "Polar",
                                "version": ev["artifact"]["marketing_version"],
                                "build_number": ev["artifact"]["build_number"],
                                "release_id": ev["release_id"],
                                "commit": ev["source"]["commit"],
                                "ci_artifact_id": ev["source"]["ci_artifact_id"],
                                "ci_unsigned_sha256": ev["source"]["ci_unsigned_sha256"],
                                "unsigned_archive_sha256": expected_sha,
                                "signed_archive_sha256": SAMPLE_SIGNED_SHA,
                            })
                            .to_string())
                        }
                        other => Err(ToolRunError::Failed(format!(
                            "unexpected python subcmd {other}"
                        ))),
                    }
                }
                other => Err(ToolRunError::Failed(format!("unexpected tool {other}"))),
            }
        }
    }

    #[test]
    fn happy_path_ci_artifact_prepare_stamps_build_and_delivers_idempotently() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let host = nick_root_host(home_dir);
        let ci_zip = build_unsigned_ios_zip("0.1.0", "1", Some(SAMPLE_COMMIT), 2);
        let obj_key = "polar-in-0123456789ab-testobject000001-a0";
        let objects = FakeObjectChannel::with_object(obj_key, ci_zip.clone());
        let prep_order = prepare_order_for(SAMPLE_COMMIT, 9001, 2, obj_key, &ci_zip);
        let prep_params = serde_json::to_value(&prep_order).unwrap();

        let tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("196".into()),
            ..ToolFaults::default()
        });
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            Some(&objects),
            &tools,
            &prep_params,
            &RunControls::default(),
        )
        .expect("prepare must succeed");
        let prep_receipt: PolarReceipt = serde_json::from_value(prep_val).unwrap();
        prep_receipt
            .validate_against(&prep_order)
            .expect("prepared receipt valid");
        let PolarReceipt::Prepared {
            release_id,
            marketing_version,
            build_number,
            unsigned_sha256,
            evidence_sha256,
            unsigned_bytes,
            ..
        } = prep_receipt.clone()
        else {
            panic!("expected Prepared receipt");
        };
        assert_eq!(marketing_version, "0.1.0");
        assert_eq!(build_number, "197");
        assert!(unsigned_bytes > 0);
        assert_eq!(objects.download_calls.borrow().as_slice(), &[obj_key]);

        // Verify v2 evidence.json retained on disk.
        let ev_path = state_dir
            .join("polar-release/releases")
            .join(&release_id)
            .join("evidence.json");
        let ev: Value = serde_json::from_slice(&fs::read(&ev_path).unwrap()).unwrap();
        assert_eq!(ev["schema"], EVIDENCE_SCHEMA);
        assert_eq!(ev["source"]["ci_artifact_id"], SAMPLE_ARTIFACT_ID);
        assert_eq!(
            ev["source"]["ci_unsigned_sha256"],
            hex_digest(&Sha256::digest(&ci_zip))
        );
        assert_eq!(ev["source"]["build_host"], "ci-run-9001-attempt-2");
        assert_eq!(ev["checks"]["ci_run_id"], 9001);
        assert_eq!(ev["checks"]["ci_run_attempt"], 2);
        assert_eq!(ev["artifact"]["build_number"], "197");
        assert!(ev["source"].get("designkit_commit").is_none());

        // Replaying identical prepare returns exact same receipt without re-downloading or burning build 198.
        let replay_objects = FakeObjectChannel::with_object(obj_key, ci_zip);
        let replay_val = run_with_controls(
            &host,
            &state_dir,
            Some(&replay_objects),
            &tools,
            &prep_params,
            &RunControls::default(),
        )
        .expect("idempotent prepare replay must succeed");
        assert_eq!(
            serde_json::from_value::<PolarReceipt>(replay_val).unwrap(),
            prep_receipt
        );
        assert!(
            replay_objects.download_calls.borrow().is_empty(),
            "idempotent prepare replay must not re-download object"
        );

        // Deliver phase succeeds without needing an object channel.
        let deliver_order = PolarOrder::Deliver {
            release_id,
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 9001,
            ci_run_attempt: 2,
            build_number: "197".into(),
            unsigned_sha256,
            evidence_sha256,
        };
        let deliver_params = serde_json::to_value(&deliver_order).unwrap();
        let deliv_val = run_with_controls(
            &host,
            &state_dir,
            None,
            &tools,
            &deliver_params,
            &RunControls::default(),
        )
        .expect("deliver must succeed");
        let deliv_receipt: PolarReceipt = serde_json::from_value(deliv_val).unwrap();
        deliv_receipt
            .validate_against(&deliver_order)
            .expect("delivered receipt valid");
        assert!(matches!(
            deliv_receipt,
            PolarReceipt::Delivered {
                status: DeliveryStatus::Installed,
                app_launched: false,
                ..
            }
        ));

        // Replaying deliver returns AlreadyInstalled without re-running ios_release.py.
        let replay_tools = FakePolarTools::new(ToolFaults::default());
        let replay_deliv = run_with_controls(
            &host,
            &state_dir,
            None,
            &replay_tools,
            &deliver_params,
            &RunControls::default(),
        )
        .expect("deliver replay must succeed");
        assert!(matches!(
            serde_json::from_value::<PolarReceipt>(replay_deliv).unwrap(),
            PolarReceipt::Delivered {
                status: DeliveryStatus::AlreadyInstalled,
                app_launched: false,
                ..
            }
        ));
        assert!(
            !replay_tools
                .calls
                .borrow()
                .iter()
                .any(|argv| argv.iter().any(|a| a == PYTHON3_PATH)),
            "deliver replay must not re-invoke ios_release.py"
        );
    }

    #[test]
    fn refuses_non_nick_host_vm_missing_commit_bad_digest_and_tampered_repack() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let host = nick_root_host(home_dir.clone());
        let good_zip = build_unsigned_ios_zip("0.1.0", "1", Some(SAMPLE_COMMIT), 2);
        let obj_key = "polar-in-0123456789ab-testobject000002-a0";
        let order = prepare_order_for(SAMPLE_COMMIT, 100, 1, obj_key, &good_zip);
        let params = serde_json::to_value(&order).unwrap();

        // 1. Missing ios-delivery.toml policy refused.
        let mut missing_policy = host.clone();
        missing_policy.delivery_policy = None;
        let err = run_with_controls(
            &missing_policy,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, good_zip.clone())),
            &FakePolarTools::new(ToolFaults::default()),
            &params,
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::HOST_REFUSED);

        // 2. VM refused (`kern.hv_vmm_present == 1`).
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, good_zip.clone())),
            &FakePolarTools::new(ToolFaults {
                hv_vmm_present: Some("1\n".into()),
                ..ToolFaults::default()
            }),
            &params,
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::HOST_REFUSED);

        // 3. Transient object download error maps to UNAVAILABLE.
        let mut failing_objects = FakeObjectChannel::with_object(obj_key, good_zip.clone());
        failing_objects.download_error = Some("nats relay timeout".into());
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&failing_objects),
            &FakePolarTools::new(ToolFaults::default()),
            &params,
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::UNAVAILABLE);

        // 4. Digest mismatch maps to EVIDENCE_INVALID.
        let mut bad_sha_objects = FakeObjectChannel::with_object(obj_key, good_zip.clone());
        bad_sha_objects.corrupt_sha = true;
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&bad_sha_objects),
            &FakePolarTools::new(ToolFaults::default()),
            &params,
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::EVIDENCE_INVALID);

        // 5. Missing or mismatched OrbitAppCommit in CI zip refused with POLICY_VIOLATION.
        for bad_commit in [None, Some("ffffffffffffffffffffffffffffffffffffffff")] {
            let bad_zip = build_unsigned_ios_zip("0.1.0", "1", bad_commit, 2);
            let bad_order = prepare_order_for(SAMPLE_COMMIT, 100, 1, obj_key, &bad_zip);
            let err = run_with_controls(
                &host,
                &state_dir,
                Some(&FakeObjectChannel::with_object(obj_key, bad_zip)),
                &FakePolarTools::new(ToolFaults::default()),
                &serde_json::to_value(&bad_order).unwrap(),
                &RunControls::default(),
            )
            .unwrap_err();
            assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        }

        // 6. Non-iOS (macOS/simulator) Mach-O refused with POLICY_VIOLATION.
        let sim_zip = build_unsigned_ios_zip("0.1.0", "1", Some(SAMPLE_COMMIT), 7);
        let sim_order = prepare_order_for(SAMPLE_COMMIT, 100, 1, obj_key, &sim_zip);
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, sim_zip)),
            &FakePolarTools::new(ToolFaults::default()),
            &serde_json::to_value(&sim_order).unwrap(),
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 7. Repack tampering with non-Info.plist file refused with POLICY_VIOLATION.
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, good_zip.clone())),
            &FakePolarTools::new(ToolFaults {
                tamper_non_plist_on_repack: true,
                ..ToolFaults::default()
            }),
            &params,
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 8. Stamping mutating another Info.plist key refused with POLICY_VIOLATION.
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, good_zip)),
            &FakePolarTools::new(ToolFaults {
                tamper_extra_plist_key_on_stamp: true,
                ..ToolFaults::default()
            }),
            &params,
            &RunControls::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    }

    #[test]
    fn loads_legacy_ledger_with_vmpal_fields_cleanly() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let polar_dir = state_dir.join("polar-release");
        fs::create_dir_all(polar_dir.join("releases")).unwrap();
        fs::set_permissions(&polar_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(
            polar_dir.join("releases"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();

        let legacy_ledger = json!({
            "schema": 1,
            "high_water_build": 196,
            "active_clone": null,
            "releases": {
                "polar-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                    "release_id": "polar-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "source_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "ci_run_id": 500,
                    "ci_run_attempt": 1,
                    "build_number": 196,
                    "prepare_step": 1,
                    "prepared": {
                        "marketing_version": "0.1.0",
                        "unsigned_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                        "unsigned_bytes": 12345,
                        "evidence_sha256": "2222222222222222222222222222222222222222222222222222222222222222",
                        "evidence_bytes": 678,
                        "clone_name": "orbit-polar-aaaaaaaa-196-s1",
                        "prepared_at": "2026-12-19T12:00:00Z"
                    },
                    "delivery": {
                        "state": "completed",
                        "status": "installed",
                        "marketing_version": "0.1.0",
                        "build_number": 196,
                        "unsigned_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                        "evidence_sha256": "2222222222222222222222222222222222222222222222222222222222222222",
                        "signed_sha256": "3333333333333333333333333333333333333333333333333333333333333333",
                        "completed_at": "2026-12-19T12:05:00Z"
                    }
                }
            }
        });
        fs::write(
            polar_dir.join("ledger.json"),
            serde_json::to_vec_pretty(&legacy_ledger).unwrap(),
        )
        .unwrap();

        let store = PolarStore::open(&state_dir).unwrap();
        let loaded = store.load_ledger(error_code::PREPARE_FAILED).unwrap();
        assert_eq!(loaded.high_water_build, 196);
        assert!(
            loaded
                .releases
                .contains_key("polar-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn classify_ios_release_failure_includes_inner_policy_code() {
        let out = ToolOutput {
            success: false,
            code: Some(1),
            stdout: json!({
                "schema": RESULT_SCHEMA,
                "status": "refused",
                "error_code": "entitlements_refused",
                "message": "disallowed entitlement"
            })
            .to_string(),
            stderr: String::new(),
        };
        let err = classify_ios_release_failure(&out, error_code::DELIVER_FAILED);
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(
            err.message().contains("(entitlements_refused)"),
            "expected inner code in message: {}",
            err.message()
        );
    }

    #[test]
    fn owner_lock_drop_unlocks_with_inherited_duplicate_fd_and_preserves_true_contention() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let store = PolarStore::open(&state_dir).unwrap();

        let guard1 = store
            .try_acquire_owner_lock()
            .expect("initial owner lock must succeed");
        let inherited_dup = guard1.file.try_clone().expect("dup owner lock fd");

        let err = store
            .try_acquire_owner_lock()
            .err()
            .expect("concurrent acquire while guard1 is held must fail");
        assert_eq!(err.code(), error_code::BUSY);

        drop(guard1);
        let guard2 = store
            .try_acquire_owner_lock()
            .expect("fresh owner lock must succeed after guard1 drop even with duplicate fd open");

        let err = store
            .try_acquire_owner_lock()
            .err()
            .expect("concurrent acquire while guard2 is held must fail");
        assert_eq!(err.code(), error_code::BUSY);

        drop(inherited_dup);
        let err = store
            .try_acquire_owner_lock()
            .err()
            .expect("closing stale duplicate fd must not release guard2");
        assert_eq!(err.code(), error_code::BUSY);

        drop(guard2);
        let _guard3 = store
            .try_acquire_owner_lock()
            .expect("fresh owner lock must succeed after guard2 drop");
    }

    #[test]
    fn completed_skipped_equal_delivery_replays_truthfully_and_preserves_fail_closed_guards() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();

        // 1. Prepare build 145 above Polar's installed build 144.
        let ci_zip = build_unsigned_ios_zip("0.1.0", "1", Some(SAMPLE_COMMIT), 2);
        let obj_key = "polar-in-0123456789ab-testobject000003-a0";
        let prep_tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("144".into()),
            ..ToolFaults::default()
        });
        let prep_order = prepare_order_for(SAMPLE_COMMIT, 801, 1, obj_key, &ci_zip);
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, ci_zip.clone())),
            &prep_tools,
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect("prepare must succeed");
        let PolarReceipt::Prepared {
            build_number,
            unsigned_sha256,
            evidence_sha256,
            ..
        } = serde_json::from_value::<PolarReceipt>(prep_val).unwrap()
        else {
            panic!("expected Prepared receipt");
        };
        assert_eq!(build_number, "145");

        // 2. First deliver hits Polar equal-build Case C (`skipped_equal`, no signed_archive_sha256).
        let deliver_order = PolarOrder::Deliver {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 801,
            ci_run_attempt: 1,
            build_number: build_number.clone(),
            unsigned_sha256: unsigned_sha256.clone(),
            evidence_sha256: evidence_sha256.clone(),
        };
        let deliver_params = serde_json::to_value(&deliver_order).unwrap();
        let first_deliver_tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("145".into()),
            release_override: Some(ToolOutput {
                success: true,
                code: Some(0),
                stdout: json!({
                    "schema": RESULT_SCHEMA,
                    "status": "skipped_equal",
                    "reason": "equal_build_already_installed",
                    "installed": false,
                    "skipped": true,
                    "idempotent_replay": false,
                    "app_launched": false,
                    "bundle_id": POLAR_BUNDLE_ID,
                    "device_name": "Polar",
                    "version": "0.1.0",
                    "build_number": "145",
                    "previous_version": "0.1.0",
                    "previous_build_number": "145",
                    "release_id": release_id,
                    "commit": SAMPLE_COMMIT,
                    "ci_artifact_id": SAMPLE_ARTIFACT_ID,
                    "ci_unsigned_sha256": hex_digest(&Sha256::digest(&ci_zip)),
                    "unsigned_archive_sha256": unsigned_sha256.as_str(),
                })
                .to_string(),
                stderr: String::new(),
            }),
            ..ToolFaults::default()
        });
        let first_val = run_with_controls(
            &host,
            &state_dir,
            None,
            &first_deliver_tools,
            &deliver_params,
            &RunControls::default(),
        )
        .expect("initial skipped_equal deliver must succeed");
        let first_receipt: PolarReceipt = serde_json::from_value(first_val).unwrap();
        first_receipt
            .validate_against(&deliver_order)
            .expect("initial skipped_equal receipt must pass proto validation");
        assert!(matches!(
            first_receipt,
            PolarReceipt::Delivered {
                status: DeliveryStatus::SkippedEqual,
                signed_sha256: None,
                app_launched: false,
                ..
            }
        ));

        let store = PolarStore::open(&state_dir).unwrap();
        let ledger_after_first = store.load_ledger(error_code::DELIVER_FAILED).unwrap();
        assert_eq!(ledger_after_first.high_water_build, 145);

        // 3. Replaying deliver repeatedly stays truthful (`skipped_equal`, no signed digest).
        for replay_attempt in 1..=2 {
            let replay_tools = FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("145".into()),
                ..ToolFaults::default()
            });
            let replay_val = run_with_controls(
                &host,
                &state_dir,
                None,
                &replay_tools,
                &deliver_params,
                &RunControls::default(),
            )
            .unwrap_or_else(|err| panic!("skipped_equal replay #{replay_attempt} failed: {err}"));
            let replay_receipt: PolarReceipt = serde_json::from_value(replay_val).unwrap();
            replay_receipt
                .validate_against(&deliver_order)
                .expect("replay receipt valid");
            assert_eq!(replay_receipt, first_receipt);
            assert!(
                !replay_tools.calls.borrow().iter().any(|argv| {
                    argv.iter().any(|a| {
                        matches!(
                            a.as_str(),
                            PYTHON3_PATH | MKDIR_PATH | CP_PATH | CHMOD_PATH | DITTO_PATH
                        )
                    })
                }),
                "replay #{replay_attempt} must not stage files or invoke ios_release.py"
            );
        }

        // 4. Completed `skipped_equal` release blocks `prepare` from overwriting.
        let err = run_with_controls(
            &host,
            &state_dir,
            Some(&FakeObjectChannel::with_object(obj_key, ci_zip)),
            &FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("145".into()),
                ..ToolFaults::default()
            }),
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect_err("prepare must refuse to overwrite completed skipped_equal release");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 5. Unverifiable equal build on Polar under `DeliveryState::InProgress` fails closed.
        let mut ambiguous = ledger_after_first;
        ambiguous.releases.get_mut(&release_id).unwrap().delivery = DeliveryState::InProgress {
            started_at: Utc::now(),
            build_number: 145,
            unsigned_sha256: unsigned_sha256.as_str().to_owned(),
            evidence_sha256: evidence_sha256.as_str().to_owned(),
        };
        store
            .save_ledger(&ambiguous, error_code::DELIVER_FAILED)
            .unwrap();
        let unverifiable_tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("145".into()),
            ..ToolFaults::default()
        });
        let err = run_with_controls(
            &host,
            &state_dir,
            None,
            &unverifiable_tools,
            &deliver_params,
            &RunControls::default(),
        )
        .expect_err("unverifiable equal install under InProgress must fail closed");
        assert_eq!(err.code(), error_code::DELIVER_FAILED);
    }
}
