//! `macos.polar_release`: fail-closed Conn iOS build preparation and Polar in-place release on
//! physical signing host `nick`.
//!
//! Runs strictly under the root system LaunchDaemon on physical macOS host `nick` (`kern.hv_vmm_present == 0`,
//! `LocalHostName == nick`, `hostname -s == nick`), requires a distinct non-root `primary_user`
//! holding the active GUI Aqua console session, and drops privileges via `/bin/launchctl asuser`
//! and `/usr/bin/sudo -n -H -u #<uid> -- /usr/bin/env -i ...` before running any git, Python, Apple,
//! or VMPal tool.
//!
//! - Embedded trusted `conn/apps/ios/scripts/ios_release.py` is staged into root-owned immutable
//!   `in/ios_release.py` (`0400 root:wheel` + signing-user-only Darwin ACL) and run under `/usr/local/bin/python3 -I`; untrusted
//!   source code is never executed on the host.
//! - `phase = "prepare"` reads live Polar installed version/build and ledger high-water via
//!   `ios_release.py status`, allocates and persists a strictly monotonic decimal build number
//!   (`> max(installed_polar, 144, local_high_water)`), stages clean `git archive` exports of the
//!   exact anonymous public `hardimpactdev/orbit` commit and pinned private `$HOME/apps/design-kit`
//!   `DesignKit/` commit (`74bd1a005da9718a6f100479e91149bcc96822c1`) with zero credentials or
//!   private signing material entering the guest, clones only stopped `nick-vm` under VMPal's
//!   shared mutex and max-2 VM limit (headless, no SSH, no model credentials), copies back the
//!   unsigned `Conn.app.zip`, unconditionally deletes the disposable clone on every exit path,
//!   validates the unsigned iOS arm64 bundle and assembles immutable `evidence.json` on the host,
//!   and privately retains both under `<state_dir>/polar-release/`.
//! - `phase = "deliver"` revalidates the exact retained prepared run (all 7 order bindings plus
//!   on-disk SHA-256 verification), refuses fresh signing after any ambiguous prior delivery, and
//!   executes embedded `ios_release.py release` (`Conn-Release.xcent`, pinned Polar config, strictly
//!   newer build only, `app_launched: false`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_proto::ActionError;
use orbit_proto::macos_signing::Sha256Hex;
use orbit_proto::polar_release::{
    APPROVED_DESIGNKIT_COMMIT, APPROVED_REF, APPROVED_REPOSITORY, CLEANUP_MARGIN, DeliveryStatus,
    MAX_EVIDENCE_BYTES, MAX_RUNNING_VMS, MAX_UNSIGNED_ARCHIVE_BYTES, POLAR_BASELINE_BUILD_NUMBER,
    POLAR_BUNDLE_ID, POLAR_HOST, POLAR_TEMPLATE_VM, PolarOrder, PolarReceipt, error_code,
    is_valid_marketing_version, is_valid_release_id, parse_build_number,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use zip::CompressionMethod;
use zip::read::{ArchiveOffset, Config as ZipConfig, ZipArchive, ZipReadOptions};

#[cfg(target_os = "macos")]
use crate::macos::{app_sign, vmpal};
#[cfg(all(test, not(target_os = "macos")))]
use crate::{mac_app_sign as app_sign, vmpal};

use app_sign::{
    CHMOD_PATH, CP_PATH, LAUNCHCTL_PATH, MKDIR_PATH, PLUTIL_PATH, RunControls, SigningScratch,
    SigningUser, ToolOutput, ToolRunError, ToolRunner, bounded_label, build_tool_argv,
    check_not_fenced, current_effective_uid, hex_digest, is_arm64_macho,
    is_keychain_interaction_refused, is_macho_header, parse_top_level_plist_strings,
    sanitize_error, u32_le,
};
use vmpal::{Host as VmpalHost, VmpalCommand, is_vm_limit_error, parse_list};

/// Fixed system tool paths on `nick`. No `PATH` lookup, no shell, no caller override.
pub(crate) const PYTHON3_PATH: &str = "/usr/local/bin/python3";
pub(crate) const GIT_PATH: &str = "/usr/bin/git";
pub(crate) const SYSCTL_PATH: &str = "/usr/sbin/sysctl";
pub(crate) const SCUTIL_PATH: &str = "/usr/sbin/scutil";
pub(crate) const HOSTNAME_PATH: &str = "/bin/hostname";

/// Embedded trusted `ios_release.py` compiled into `orbit-agent` at deploy time.
pub(crate) const EMBEDDED_IOS_RELEASE_PY: &[u8] =
    include_bytes!("../../../../conn/apps/ios/scripts/ios_release.py");

/// Embedded trusted `ios_guest_build.py` compiled into `orbit-agent` at deploy time.
///
/// Copied into the disposable `nick-vm` clone via `vmpal cp` and executed exclusively inside the
/// guest under an allowlisted isolated Python 3 (`-I`) interpreter (never executed on physical
/// signing host `nick`).
pub(crate) const EMBEDDED_IOS_GUEST_BUILD_PY: &[u8] =
    include_bytes!("../../../../conn/apps/ios/scripts/ios_guest_build.py");

/// Fixed guest interpreter selector: `/usr/local/bin/python3` may be absent inside `nick-vm`
/// even when present on physical `nick`, so fall back only across trusted fixed macOS Python 3
/// paths (stdlib-only `ios_guest_build.py`, always isolated `-I`, never searching `PATH`).
const GUEST_PYTHON_EXEC_SH: &str = "\
for py in /usr/local/bin/python3 /opt/homebrew/bin/python3 /usr/bin/python3; do \
  if [ -x \"$py\" ] && \"$py\" -I -c 'import sys; sys.exit(0 if sys.version_info >= (3, 9) else 1)' >/dev/null 2>&1; then \
    exec \"$py\" -I \"$@\"; \
  fi; \
done; \
echo 'no trusted python3 (>=3.9) interpreter found on guest' >&2; \
exit 127";

const GUEST_REPORT_SCHEMA: &str = "conn-ios-guest-build-report/1";
const MAX_GUEST_ERROR_SCAN_BYTES: usize = 64 * 1024;
const MAX_GUEST_ERROR_CANDIDATES: usize = 64;
const MAX_GUEST_ERROR_CODE_BYTES: usize = 64;
const MAX_GUEST_ERROR_MESSAGE_BYTES: usize = 240;

/// Anonymous public GitHub URL for `hardimpactdev/orbit` (no credentials, no redirects).
const ORBIT_PUBLIC_GIT_URL: &str = "https://github.com/hardimpactdev/orbit.git";

/// Fixed local relative path of the private DesignKit git repo under `primary_user`'s `$HOME`.
const DESIGNKIT_HOME_REL: &str = "apps/design-kit";

/// Bounded timeouts for individual host tool and VMPal copy invocations.
const QUICK_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const STATUS_TIMEOUT: Duration = Duration::from_secs(90);
const VMPAL_COPY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Archive containment bounds matching `conn/apps/ios/scripts/ios_release.py`.
const MAX_UNSIGNED_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_UNSIGNED_ENTRIES: usize = 4096;
const MAX_CENTRAL_DIR_BYTES: u64 = 8 * 1024 * 1024;
const LEDGER_SCHEMA_VERSION: u32 = 1;
const EVIDENCE_SCHEMA: &str = "conn-ios-unsigned-release-evidence/1";
const RESULT_SCHEMA: &str = "conn-ios-polar-release-result/1";
const BUNDLE_NAME: &str = "Conn.app";
const EXECUTABLE_NAME: &str = "Conn";
const MAIN_EXEC_REL: &str = "Conn";
const INFO_PLIST_REL: &str = "Info.plist";
const POLAR_CLONE_PREFIX: &str = "orbit-polar-";
const MAX_CLONE_NAME_LEN: usize = 64;

/// Process-wide non-blocking lock: at most one `macos.polar_release` order runs on `nick` at once.
static POLAR_LOCK: Mutex<()> = Mutex::new(());

/// Host identity and session state inspected before touching host state, VMs, or Apple tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostState {
    node: String,
    is_macos: bool,
    effective_uid: u32,
    console_uid: Option<u32>,
    primary_user: Option<SigningUser>,
    #[cfg(test)]
    simulate_unprivileged_fs: bool,
}

impl HostState {
    /// Snapshots and validates live host state directly from the OS (`geteuid(2)` and
    /// `cfg!(target_os = "macos")`), enforcing actual effective UID 0 on `nick` with a distinct
    /// active non-root `primary_user`.
    pub(crate) fn from_live_host(
        node: String,
        console_uid: Option<u32>,
        primary_user: Option<SigningUser>,
    ) -> Result<Self, ActionError> {
        let state = Self {
            node,
            is_macos: cfg!(target_os = "macos"),
            effective_uid: current_effective_uid(),
            console_uid,
            primary_user,
            #[cfg(test)]
            simulate_unprivileged_fs: false,
        };
        authorize_host(&state)?;
        Ok(state)
    }
}

/// Validates host, node identity (`nick`), actual root daemon execution (`effective_uid == 0`),
/// distinct non-root `primary_user`, and active GUI console session.
pub(crate) fn authorize_host(state: &HostState) -> Result<&SigningUser, ActionError> {
    if !state.is_macos {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.polar_release runs on macOS only",
        ));
    }
    if state.node != POLAR_HOST {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!(
                "macos.polar_release is restricted to physical host {POLAR_HOST}, refusing node {}",
                state.node
            ),
        ));
    }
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
            "configured unprivileged primary_user is required; root Polar signing is refused",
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
    Ok(user)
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

/// Proves the live execution context is physical `nick` (not a VM) inside `primary_user`'s active
/// Aqua GUI session before touching Polar state, git, or VMPal.
fn verify_physical_nick(tools: ToolContext<'_>) -> Result<(), ActionError> {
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
            "primary_user does not have an active Aqua GUI session on nick",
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
    if local_host.stdout.trim() != POLAR_HOST {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!("LocalHostName is not physical host {POLAR_HOST}"),
        ));
    }

    let short_host = tools.run(
        HOSTNAME_PATH,
        &["-s"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "hostname -s",
    )?;
    if short_host.stdout.trim() != POLAR_HOST {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!("hostname -s is not physical host {POLAR_HOST}"),
        ));
    }
    Ok(())
}

// ---- Private host ledger & immutable release retention ----------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PolarLedger {
    schema: u32,
    high_water_build: u64,
    #[serde(default)]
    active_clone: Option<OwnedCloneRecord>,
    #[serde(default)]
    releases: BTreeMap<String, ReleaseRecord>,
}

impl Default for PolarLedger {
    fn default() -> Self {
        Self {
            schema: LEDGER_SCHEMA_VERSION,
            high_water_build: POLAR_BASELINE_BUILD_NUMBER,
            active_clone: None,
            releases: BTreeMap::new(),
        }
    }
}

/// Persisted ownership record written atomically BEFORE any VMPal clone mutation so abrupt
/// termination (SIGKILL, crash, or host reboot) can reconcile ONLY the exact proven owned clone
/// without ever deleting by name prefix or touching template/unrelated VMs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OwnedCloneRecord {
    clone_name: String,
    template_vm: String,
    release_id: String,
    source_commit: String,
    build_number: u64,
    prepare_step: u64,
    phase: CloneLifecyclePhase,
    owner_pid: u32,
    recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CloneLifecyclePhase {
    /// Persisted immediately before `vmpal clone`.
    Cloning,
    /// `vmpal clone` succeeded; `vmpal start` is starting.
    Starting,
    /// `vmpal start` succeeded; guest build is active.
    Running,
}

fn canonical_polar_clone_name(source_commit: &str, build_number: u64, prepare_step: u64) -> String {
    format!(
        "{POLAR_CLONE_PREFIX}{}-{build_number}-s{prepare_step}",
        &source_commit[..8]
    )
}

impl OwnedCloneRecord {
    fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_release_id(&self.release_id) {
            return Err("owned Polar clone record has invalid release_id");
        }
        if self.source_commit.len() != 40
            || !self
                .source_commit
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("owned Polar clone record has invalid source_commit");
        }
        if self.release_id != format!("polar-{}", self.source_commit) {
            return Err("owned Polar clone record release_id disagrees with source_commit");
        }
        if self.build_number <= POLAR_BASELINE_BUILD_NUMBER {
            return Err("owned Polar clone record has invalid build_number");
        }
        if self.prepare_step == 0 {
            return Err("owned Polar clone record has invalid prepare_step");
        }
        if self.template_vm != POLAR_TEMPLATE_VM {
            return Err("owned Polar clone record template_vm does not match nick-vm");
        }
        if self.clone_name == POLAR_TEMPLATE_VM {
            return Err("owned Polar clone record must never target template VM nick-vm");
        }
        let expected =
            canonical_polar_clone_name(&self.source_commit, self.build_number, self.prepare_step);
        if self.clone_name != expected
            || self.clone_name.len() > MAX_CLONE_NAME_LEN
            || !self
                .clone_name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("owned Polar clone record clone_name does not match canonical identity");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReleaseRecord {
    release_id: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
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
    clone_name: String,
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

/// Zero-cost witness proving both the in-process [`POLAR_LOCK`] and the cross-process kernel
/// [`PolarOwnerLock`] are held, so no other active Polar owner exists during reconciliation or
/// VM mutation.
#[derive(Clone, Copy)]
struct PolarOwnershipProof<'a> {
    _polar: &'a MutexGuard<'static, ()>,
    _owner: &'a PolarOwnerLock,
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
) -> Result<PolarStatusSnapshot, ActionError> {
    let script_str = path_str(script_path, error_code::PREPARE_FAILED)?;
    let out = tools.run_raw(
        PYTHON3_PATH,
        &["-I", script_str, "status"],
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
                "ios_release.py refused execution host (requires physical nick)",
            )
        }
        Some(
            "evidence_invalid"
            | "evidence_digest_mismatch"
            | "evidence_stale"
            | "evidence_future"
            | "digest_mismatch"
            | "size_mismatch"
            | "evidence_file_mismatch"
            | "archive_incomplete",
        ) => ActionError::coded(
            error_code::EVIDENCE_INVALID,
            "ios_release.py rejected release evidence or pinned digest",
        ),
        Some(
            "downgrade_refused"
            | "ledger_monotonicity_refused"
            | "source_refused"
            | "checks_refused"
            | "artifact_refused"
            | "entitlements_refused"
            | "profile_refused"
            | "nested_code_refused",
        ) => ActionError::coded(
            error_code::POLICY_VIOLATION,
            "ios_release.py refused release due to signing or release policy violation",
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

// ---- Host git staging (zero secrets, zero local orbit mirror) ---------------

/// Stages verified `git archive` tarballs for anonymous `hardimpactdev/orbit@<source_commit>`
/// (ephemeral scratch bare repo, credential helpers disabled, redirects disabled) and private
/// `$HOME/apps/design-kit@<APPROVED_DESIGNKIT_COMMIT>` (`DesignKit/` subtree only).
fn stage_pinned_git_archives(
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    source_commit: &str,
) -> Result<(PathBuf, PathBuf), ActionError> {
    let stage_dir = scratch.user_dir.join("stage");
    let orbit_bare = stage_dir.join("orbit.git");
    let orbit_tar = stage_dir.join("orbit.tar.gz");
    let dk_tar = stage_dir.join("design-kit.tar.gz");
    let dk_repo = tools.user.home.join(DESIGNKIT_HOME_REL);

    let stage_str = path_str(&stage_dir, error_code::PREPARE_FAILED)?;
    let orbit_bare_str = path_str(&orbit_bare, error_code::PREPARE_FAILED)?;
    let orbit_tar_str = path_str(&orbit_tar, error_code::PREPARE_FAILED)?;
    let dk_tar_str = path_str(&dk_tar, error_code::PREPARE_FAILED)?;
    let dk_repo_str = path_str(&dk_repo, error_code::PREPARE_FAILED)?;

    tools.run(
        MKDIR_PATH,
        &["-m", "0700", stage_str],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "create host git stage directory",
    )?;

    // 1. Ephemeral anonymous fetch of exact public hardimpactdev/orbit commit (no local mirror,
    // no credentials, no redirects, HTTPS protocol only).
    tools.run(
        GIT_PATH,
        &["init", "--bare", "--quiet", orbit_bare_str],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "git init ephemeral orbit bare repo",
    )?;
    tools.run(
        GIT_PATH,
        &[
            "-C",
            orbit_bare_str,
            "-c",
            "credential.helper=",
            "-c",
            "core.askPass=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "fetch",
            "--quiet",
            "--no-tags",
            "--depth=1",
            ORBIT_PUBLIC_GIT_URL,
            source_commit,
        ],
        GIT_FETCH_TIMEOUT,
        error_code::PREPARE_FAILED,
        "git fetch pinned hardimpactdev/orbit commit",
    )?;
    let fetched_sha = tools.run(
        GIT_PATH,
        &[
            "-C",
            orbit_bare_str,
            "rev-parse",
            "--verify",
            "FETCH_HEAD^{commit}",
        ],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "git verify fetched orbit commit",
    )?;
    if fetched_sha.stdout.trim() != source_commit {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "fetched orbit commit did not match pinned source_commit",
        ));
    }
    tools.run(
        GIT_PATH,
        &[
            "-C",
            orbit_bare_str,
            "archive",
            "--format=tar.gz",
            "-o",
            orbit_tar_str,
            source_commit,
        ],
        GIT_FETCH_TIMEOUT,
        error_code::PREPARE_FAILED,
        "git archive pinned orbit commit",
    )?;

    // 2. Export only DesignKit/ subtree from private $HOME/apps/design-kit at exact pinned SHA
    // (no .git history, no remotes, no secrets enter the guest).
    let dk_commit_ref = format!("{APPROVED_DESIGNKIT_COMMIT}^{{commit}}");
    let verified_dk = tools.run(
        GIT_PATH,
        &["-C", dk_repo_str, "rev-parse", "--verify", &dk_commit_ref],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "git verify pinned DesignKit commit",
    )?;
    if verified_dk.stdout.trim() != APPROVED_DESIGNKIT_COMMIT {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "local design-kit commit did not match approved DesignKit pin",
        ));
    }
    tools.run(
        GIT_PATH,
        &[
            "-C",
            dk_repo_str,
            "archive",
            "--format=tar.gz",
            "-o",
            dk_tar_str,
            APPROVED_DESIGNKIT_COMMIT,
            "DesignKit/",
        ],
        GIT_FETCH_TIMEOUT,
        error_code::PREPARE_FAILED,
        "git archive pinned DesignKit subtree",
    )?;

    Ok((orbit_tar, dk_tar))
}

// ---- VMPal disposable clone lifecycle (stopped nick-vm, max 2 VMs) ----------

struct DisposableCloneGuard<'a> {
    vmpal: &'a dyn VmpalHost,
    store: &'a PolarStore,
    clone_name: String,
    cleaned: bool,
}

impl<'a> DisposableCloneGuard<'a> {
    fn new(vmpal: &'a dyn VmpalHost, store: &'a PolarStore, clone_name: String) -> Self {
        Self {
            vmpal,
            store,
            clone_name,
            cleaned: false,
        }
    }

    fn delete_once(&mut self) -> Result<(), String> {
        if self.cleaned {
            return Ok(());
        }
        let vm_lock = vmpal::exclusive_lock();
        self.delete_locked(&vm_lock)
    }

    /// Deletes the owned disposable clone while the caller already holds [`vmpal::exclusive_lock`],
    /// avoiding self-deadlock on rollback paths and clearing the persisted ownership record ONLY
    /// after deletion (or confirmed absence) succeeds.
    fn delete_locked(&mut self, _vm_lock: &MutexGuard<'static, ()>) -> Result<(), String> {
        if self.cleaned {
            return Ok(());
        }
        let del_res = self.vmpal.run(&VmpalCommand::Delete {
            name: self.clone_name.clone(),
        });
        let deleted = match &del_res {
            Ok(out) if out.success => true,
            _ => {
                // Confirm via bounded `list --json` whether the clone is already absent.
                self.vmpal
                    .run(&VmpalCommand::List)
                    .ok()
                    .filter(|o| o.success)
                    .and_then(|o| parse_list(&o.stdout).ok())
                    .is_some_and(|vms| !vms.iter().any(|vm| vm.name == self.clone_name))
            }
        };
        if deleted {
            self.cleaned = true;
            self.clear_ownership_record();
            Ok(())
        } else {
            let detail = match del_res {
                Ok(out) => format!("exit {:?}", out.code),
                Err(err) => err,
            };
            Err(format!(
                "vmpal delete {} failed ({detail})",
                self.clone_name
            ))
        }
    }

    fn clear_ownership_record(&self) {
        match self.store.load_ledger(error_code::PREPARE_FAILED) {
            Ok(mut ledger) => {
                if ledger
                    .active_clone
                    .as_ref()
                    .is_some_and(|owned| owned.clone_name == self.clone_name)
                {
                    ledger.active_clone = None;
                    if let Err(err) = self.store.save_ledger(&ledger, error_code::PREPARE_FAILED) {
                        tracing::warn!(
                            clone = %self.clone_name,
                            err = %err.message(),
                            "failed to clear persisted Polar clone ownership record after deletion"
                        );
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    clone = %self.clone_name,
                    err = %err.message(),
                    "failed to reload Polar ledger when clearing clone ownership record"
                );
            }
        }
    }
}

impl Drop for DisposableCloneGuard<'_> {
    fn drop(&mut self) {
        if !self.cleaned
            && let Err(err) = self.delete_once()
        {
            tracing::warn!(
                clone = %self.clone_name,
                %err,
                "failed to delete disposable Polar build clone during drop"
            );
        }
    }
}

/// Reconciles at most one previously persisted owned disposable clone left behind by an abrupt
/// daemon termination (after `clone`, during `start`, or while `running`).
///
/// Requires [`PolarOwnershipProof`] (both `POLAR_LOCK` and cross-process kernel `owner.lock` held),
/// acquires `vmpal::exclusive_lock()`, validates the exact canonical identity and `nick-vm`
/// template in the ownership record, verifies `nick-vm` is present in VMPal and never targeted,
/// and deletes ONLY the exact proven owned clone via bounded VMPal commands. Never deletes on
/// mere name prefix; clears `ledger.active_clone` ONLY after confirmed removal or absence.
fn reconcile_owned_orphan_clone(
    _ownership: PolarOwnershipProof<'_>,
    controls: &RunControls,
    store: &PolarStore,
    vmpal: &dyn VmpalHost,
    ledger: &mut PolarLedger,
) -> Result<(), ActionError> {
    let Some(owned) = ledger.active_clone.clone() else {
        return Ok(());
    };
    check_not_fenced(controls)?;

    owned
        .validate()
        .map_err(|reason| ActionError::coded(error_code::PREPARE_FAILED, reason))?;

    let _vm_lock = vmpal::exclusive_lock();

    let list_out = vmpal.run(&VmpalCommand::List).map_err(|err| {
        if err == "cancelled" {
            orbit_proto::rpc::cancelled()
        } else {
            ActionError::coded(
                error_code::UNAVAILABLE,
                "vmpal list failed while reconciling owned Polar clone",
            )
        }
    })?;
    if !list_out.success {
        return Err(ActionError::coded(
            error_code::UNAVAILABLE,
            "vmpal list returned non-zero status while reconciling owned Polar clone",
        ));
    }
    let vms = parse_list(&list_out.stdout).map_err(|_| {
        ActionError::coded(
            error_code::UNAVAILABLE,
            "vmpal list output could not be parsed while reconciling owned Polar clone",
        )
    })?;

    if !vms.iter().any(|vm| vm.name == POLAR_TEMPLATE_VM) {
        return Err(ActionError::coded(
            error_code::UNAVAILABLE,
            format!(
                "template VM {POLAR_TEMPLATE_VM} is missing from VMPal; refusing orphan reconciliation"
            ),
        ));
    }

    if let Some(found) = vms.iter().find(|vm| vm.name == owned.clone_name) {
        debug_assert_ne!(found.name, POLAR_TEMPLATE_VM);
        let del_out = vmpal
            .run(&VmpalCommand::Delete {
                name: found.name.clone(),
            })
            .map_err(|err| {
                if err == "cancelled" {
                    orbit_proto::rpc::cancelled()
                } else {
                    ActionError::coded(
                        error_code::PREPARE_FAILED,
                        "vmpal delete failed while reconciling owned Polar clone",
                    )
                }
            })?;
        if !del_out.success {
            let still_present = vmpal
                .run(&VmpalCommand::List)
                .ok()
                .filter(|o| o.success)
                .and_then(|o| parse_list(&o.stdout).ok())
                .is_none_or(|after| after.iter().any(|vm| vm.name == owned.clone_name));
            if still_present {
                return Err(ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "could not delete orphaned owned Polar clone",
                ));
            }
        }
    }

    ledger.active_clone = None;
    store.save_ledger(ledger, error_code::PREPARE_FAILED)?;
    Ok(())
}

/// Clones stopped `nick-vm` into a disposable headless clone under VMPal's shared mutex and
/// Apple's max-2 running VM limit (no SSH, no model credentials, no port forwards).
///
/// Persists the exact [`OwnedCloneRecord`] in `ledger.active_clone` atomically BEFORE issuing
/// `VmpalCommand::Clone`, updates it to `Starting` BEFORE `VmpalCommand::Start` and `Running`
/// after `Start`, and never deletes any unowned VM.
#[allow(clippy::too_many_arguments)]
fn boot_disposable_polar_clone<'a>(
    _ownership: PolarOwnershipProof<'_>,
    controls: &RunControls,
    store: &'a PolarStore,
    vmpal: &'a dyn VmpalHost,
    ledger: &mut PolarLedger,
    release_id: &str,
    source_commit: &str,
    build_number: u64,
    prepare_step: u64,
    clone_name: &str,
) -> Result<DisposableCloneGuard<'a>, ActionError> {
    check_not_fenced(controls)?;
    if ledger.active_clone.is_some() {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "an unresolved owned Polar clone record is still present before clone",
        ));
    }
    let owned = OwnedCloneRecord {
        clone_name: clone_name.to_owned(),
        template_vm: POLAR_TEMPLATE_VM.to_owned(),
        release_id: release_id.to_owned(),
        source_commit: source_commit.to_owned(),
        build_number,
        prepare_step,
        phase: CloneLifecyclePhase::Cloning,
        owner_pid: std::process::id(),
        recorded_at: Utc::now(),
    };
    owned
        .validate()
        .map_err(|reason| ActionError::coded(error_code::PREPARE_FAILED, reason))?;

    // Declare `guard` BEFORE `vm_lock` so Rust's reverse drop order ALWAYS releases `vm_lock`
    // before `DisposableCloneGuard::drop` could ever run.
    let mut guard: Option<DisposableCloneGuard<'a>> = None;
    let vm_lock = vmpal::exclusive_lock();

    let list_out = vmpal.run(&VmpalCommand::List).map_err(|err| {
        if err == "cancelled" {
            orbit_proto::rpc::cancelled()
        } else {
            ActionError::coded(error_code::UNAVAILABLE, "vmpal list failed")
        }
    })?;
    if !list_out.success {
        return Err(ActionError::coded(
            error_code::UNAVAILABLE,
            "vmpal list returned non-zero status",
        ));
    }
    let vms = parse_list(&list_out.stdout).map_err(|_| {
        ActionError::coded(
            error_code::UNAVAILABLE,
            "vmpal list output could not be parsed",
        )
    })?;

    // 1. Refuse (without deleting!) if an unowned running `orbit-polar-*` VM exists.
    if vms
        .iter()
        .any(|vm| vm.name.starts_with(POLAR_CLONE_PREFIX) && vm.is_running())
    {
        return Err(ActionError::coded(
            error_code::BUSY,
            "an unowned Polar VM is already running on nick; refusing to delete or collide",
        ));
    }

    // 2. Template `nick-vm` MUST exist and MUST be stopped before cloning.
    let Some(template) = vms.iter().find(|vm| vm.name == POLAR_TEMPLATE_VM) else {
        return Err(ActionError::coded(
            error_code::UNAVAILABLE,
            format!("template VM {POLAR_TEMPLATE_VM} is missing from VMPal"),
        ));
    };
    if !template.is_stopped() {
        return Err(ActionError::coded(
            error_code::BUSY,
            format!("template VM {POLAR_TEMPLATE_VM} must be stopped before cloning"),
        ));
    }

    // 3. Enforce Apple's 2-VM running capacity strictly before cloning.
    let running_count = vms.iter().filter(|vm| vm.is_running()).count();
    if running_count >= MAX_RUNNING_VMS {
        return Err(ActionError::coded(
            error_code::UNAVAILABLE,
            format!("macOS VM capacity limit ({MAX_RUNNING_VMS}) already reached on nick"),
        ));
    }

    // 4. Refuse (without deleting!) if any unowned VM already occupies this exact unique name.
    if vms.iter().any(|vm| vm.name == clone_name) {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "refusing to overwrite or delete unowned VM occupying Polar clone name",
        ));
    }

    // 5. Persist exact ownership record BEFORE issuing `vmpal clone`.
    ledger.active_clone = Some(owned);
    store.save_ledger(ledger, error_code::PREPARE_FAILED)?;
    guard.replace(DisposableCloneGuard::new(
        vmpal,
        store,
        clone_name.to_owned(),
    ));

    // 6. Clone stopped `nick-vm`.
    let clone_out = match vmpal.run(&VmpalCommand::Clone {
        template: POLAR_TEMPLATE_VM.to_owned(),
        clone: clone_name.to_owned(),
    }) {
        Ok(out) if out.success => out,
        Ok(_) => {
            if let Some(g) = guard.as_mut()
                && g.delete_locked(&vm_lock).is_ok()
            {
                ledger.active_clone = None;
            }
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                "vmpal clone nick-vm returned non-zero status",
            ));
        }
        Err(err) => {
            if let Some(g) = guard.as_mut()
                && g.delete_locked(&vm_lock).is_ok()
            {
                ledger.active_clone = None;
            }
            return Err(if err == "cancelled" {
                orbit_proto::rpc::cancelled()
            } else {
                ActionError::coded(error_code::PREPARE_FAILED, "vmpal clone failed")
            });
        }
    };
    let _ = clone_out;

    // 7. Persist `Starting` transition BEFORE `vmpal start`.
    if let Some(rec) = ledger.active_clone.as_mut() {
        rec.phase = CloneLifecyclePhase::Starting;
    }
    if let Err(err) = store.save_ledger(ledger, error_code::PREPARE_FAILED) {
        if let Some(g) = guard.as_mut()
            && g.delete_locked(&vm_lock).is_ok()
        {
            ledger.active_clone = None;
        }
        return Err(err);
    }

    // 8. Start headless (`--background --wait`), without any SSH, model files, or port forward.
    let start_out = match vmpal.run(&VmpalCommand::Start {
        name: clone_name.to_owned(),
    }) {
        Ok(out) => out,
        Err(err) => {
            if let Some(g) = guard.as_mut()
                && g.delete_locked(&vm_lock).is_ok()
            {
                ledger.active_clone = None;
            }
            return Err(if err == "cancelled" {
                orbit_proto::rpc::cancelled()
            } else {
                ActionError::coded(error_code::PREPARE_FAILED, "vmpal start failed")
            });
        }
    };
    if !start_out.success {
        if let Some(g) = guard.as_mut()
            && g.delete_locked(&vm_lock).is_ok()
        {
            ledger.active_clone = None;
        }
        if is_vm_limit_error(&start_out.stdout, &start_out.stderr) {
            return Err(ActionError::coded(
                error_code::UNAVAILABLE,
                "macOS VM capacity limit reached while starting Polar build clone",
            ));
        }
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "vmpal start disposable Polar clone failed",
        ));
    }

    // 9. Persist `Running` transition after `vmpal start` succeeds.
    if let Some(rec) = ledger.active_clone.as_mut() {
        rec.phase = CloneLifecyclePhase::Running;
    }
    if let Err(err) = store.save_ledger(ledger, error_code::PREPARE_FAILED) {
        if let Some(g) = guard.as_mut()
            && g.delete_locked(&vm_lock).is_ok()
        {
            ledger.active_clone = None;
        }
        return Err(err);
    }

    drop(vm_lock);
    Ok(guard.expect("disposable clone guard armed before clone"))
}

// ---- Host inspection of unsigned iOS `Conn.app.zip` & evidence assembly -----

#[derive(Debug, Clone, Serialize)]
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

/// Strictly inspects immutable `in/unsigned.zip` in Rust directly from ZIP bytes (matching
/// `ios_release.py` containment rules), captures immutable `in/baseline-Info.plist` and
/// `in/baseline-Conn`, and returns the deterministic `artifact.files` inventory for evidence.
fn inspect_unsigned_ios_zip(scratch: &SigningScratch) -> Result<InspectedIosArchive, ActionError> {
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

    let (file, st) = scratch.open_in_file("unsigned.zip").map_err(|_| {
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
                Some("baseline-Info.plist")
            }
            MAIN_EXEC_REL => {
                has_main_exec = true;
                Some("baseline-Conn")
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
        .read_in_file("baseline-Conn", MAX_UNSIGNED_EXTRACTED_BYTES)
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

fn validate_ios_info_plist(xml: &str, expected_build_number: u64) -> Result<String, ActionError> {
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
    let want_build = expected_build_number.to_string();
    check("CFBundleVersion", &want_build)?;
    let marketing = plist
        .get("CFBundleShortVersionString")
        .filter(|v| is_valid_marketing_version(v))
        .ok_or_else(|| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Info.plist CFBundleShortVersionString is missing or invalid",
            )
        })?;
    Ok(marketing.clone())
}

#[allow(clippy::too_many_arguments)]
fn build_evidence_json(
    release_id: &str,
    source_commit: &str,
    ci_run_id: u64,
    clone_name: &str,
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
            "designkit_commit": APPROVED_DESIGNKIT_COMMIT,
            "build_host": clone_name,
        },
        "checks": {
            "ci_verified": true,
            "ci_workflow": ".github/workflows/ci.yml",
            "ci_run_id": ci_run_id,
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
    runner: &dyn ToolRunner,
    vmpal: &dyn VmpalHost,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    run_with_controls_inner(host, state_dir, runner, vmpal, params, controls)
        .map_err(sanitize_error)
}

fn run_with_controls_inner(
    host: &HostState,
    state_dir: &Path,
    runner: &dyn ToolRunner,
    vmpal: &dyn VmpalHost,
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

    let user = authorize_host(host)?;

    let Ok(_polar_guard) = POLAR_LOCK.try_lock() else {
        return Err(ActionError::coded(
            error_code::BUSY,
            "another macos.polar_release operation is already active on nick",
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

    verify_physical_nick(tools)?;

    let store = PolarStore::open(state_dir)?;
    let owner_lock = store.try_acquire_owner_lock()?;
    let ownership = PolarOwnershipProof {
        _polar: &_polar_guard,
        _owner: &owner_lock,
    };

    match order {
        PolarOrder::Prepare {
            release_id,
            source_commit,
            ci_run_id,
            ci_run_attempt,
        } => run_prepare(
            ownership,
            tools,
            &scratch,
            &store,
            vmpal,
            release_id,
            source_commit,
            ci_run_id,
            ci_run_attempt,
        ),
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
    ownership: PolarOwnershipProof<'_>,
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    store: &PolarStore,
    vmpal: &dyn VmpalHost,
    release_id: String,
    source_commit: String,
    ci_run_id: u64,
    ci_run_attempt: u32,
) -> Result<Value, ActionError> {
    // 1. Load ledger and reconcile any proven owned orphaned clone from an abrupt prior crash
    //    (holding POLAR_LOCK + kernel owner.lock + vmpal::exclusive_lock) BEFORE checking VM
    //    capacity or booting a new clone.
    let mut ledger = store.load_ledger(error_code::PREPARE_FAILED)?;
    reconcile_owned_orphan_clone(ownership, tools.controls, store, vmpal, &mut ledger)?;

    // 2. Stage embedded trusted ios_release.py and query live Polar installed version/build +
    //    signing ledger high-water BEFORE allocating a build number.
    let ios_script = stage_embedded_ios_release_py(scratch, error_code::PREPARE_FAILED)?;
    let status = run_ios_release_status(tools, &ios_script)?;

    let status_floor = POLAR_BASELINE_BUILD_NUMBER
        .max(status.installed_build)
        .max(status.ledger_high_water_build.unwrap_or(0))
        .max(status.last_verified_install_build.unwrap_or(0))
        .max(status.last_good_signed_build.unwrap_or(0))
        .max(status.pending_install_build.unwrap_or(0));

    // 3. Preserve delivery ambiguity & completion guards: never overwrite an InProgress or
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

    // 4. Safe idempotent replay: if this exact prepared run already succeeded and retained files
    //    re-hash cleanly and build_number still strictly exceeds installed Polar + baseline +
    //    signing ledger high-water, return the exact receipt without burning a build number or
    //    booting a VM.
    if let Some(existing) = ledger.releases.get(&release_id)
        && existing.source_commit == source_commit
        && existing.ci_run_id == ci_run_id
        && existing.ci_run_attempt == ci_run_attempt
        && existing.build_number > status_floor
        && let Some(prep) = &existing.prepared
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

    // 5. Allocate and persist strictly monotonic build number (> installed Polar, > 144, > high-water),
    //    reusing an interrupted prepare's build_number under a new numbered step without burning
    //    build allocations.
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
            build_number,
            prepare_step,
            prepared: None,
            delivery: DeliveryState::NotStarted,
        },
    );
    store.save_ledger(&ledger, error_code::PREPARE_FAILED)?;

    // 6. Create user work/out directories and stage clean git archives on host as primary_user.
    let work_dir_str = path_str(&scratch.work_dir, error_code::PREPARE_FAILED)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::PREPARE_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &["-m", "0700", work_dir_str, out_dir_str],
        QUICK_TOOL_TIMEOUT,
        error_code::PREPARE_FAILED,
        "create polar prepare directories",
    )?;
    let (orbit_tar, dk_tar) = stage_pinned_git_archives(tools, scratch, &source_commit)?;

    // 7. Boot disposable headless clone of stopped `nick-vm` under VMPal's shared mutex & max-2 cap,
    //    persisting exact ownership record BEFORE mutation.
    let clone_name = canonical_polar_clone_name(&source_commit, build_number, prepare_step);
    let mut clone_guard = boot_disposable_polar_clone(
        ownership,
        tools.controls,
        store,
        vmpal,
        &mut ledger,
        &release_id,
        &source_commit,
        build_number,
        prepare_step,
        &clone_name,
    )?;

    // 6. Stage archives & embedded trusted `ios_guest_build.py` into guest via `vmpal cp`, run
    //    guest build & offscreen simulator tests via `vmpal exec`, verify guest report, and copy
    //    unsigned ZIP back via `vmpal cp`.
    let copy_script = vmpal
        .copy_in(&clone_name, "polar-build.py", EMBEDDED_IOS_GUEST_BUILD_PY)
        .map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "failed to copy guest build script into Polar clone",
            )
        })?;
    if !copy_script.success {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "vmpal cp guest build script failed",
        ));
    }

    let orbit_tar_str = path_str(&orbit_tar, error_code::PREPARE_FAILED)?;
    let dk_tar_str = path_str(&dk_tar, error_code::PREPARE_FAILED)?;
    for (host_src, guest_dst, label) in [
        (orbit_tar_str, "polar-orbit.tar.gz", "orbit archive"),
        (dk_tar_str, "polar-design-kit.tar.gz", "DesignKit archive"),
    ] {
        let timeout = tools.remaining_budget()?.min(VMPAL_COPY_TIMEOUT);
        let cp_out = vmpal
            .run(&VmpalCommand::Copy {
                from: host_src.to_owned(),
                to: format!("{clone_name}:{guest_dst}"),
                timeout,
            })
            .map_err(|_| {
                ActionError::coded(
                    error_code::PREPARE_FAILED,
                    format!("vmpal cp {label} into guest failed"),
                )
            })?;
        if !cp_out.success {
            return Err(ActionError::coded(
                error_code::PREPARE_FAILED,
                format!("vmpal cp {label} into guest returned non-zero status"),
            ));
        }
    }

    let build_budget = tools.remaining_budget()?;
    let guest_work_name = format!("polar-work-{build_number}");
    let build_num_str = build_number.to_string();
    let exec_out = vmpal
        .run(&VmpalCommand::Exec {
            name: clone_name.clone(),
            cwd: None,
            timeout: build_budget,
            command: vec![
                "/bin/sh".into(),
                "-eu".into(),
                "-c".into(),
                GUEST_PYTHON_EXEC_SH.into(),
                "polar-guest-python".into(),
                "polar-build.py".into(),
                "--orbit-archive".into(),
                "polar-orbit.tar.gz".into(),
                "--designkit-archive".into(),
                "polar-design-kit.tar.gz".into(),
                "--build-number".into(),
                build_num_str.clone(),
                "--output-zip".into(),
                "polar-unsigned.zip".into(),
                "--work-dir".into(),
                guest_work_name,
            ],
        })
        .map_err(|err| {
            if err == "cancelled" {
                orbit_proto::rpc::cancelled()
            } else {
                ActionError::coded(
                    error_code::PREPARE_FAILED,
                    "guest unsigned Conn.app build execution failed",
                )
            }
        })?;
    if !exec_out.success {
        return Err(guest_build_failure_error(
            &clone_name,
            exec_out.code,
            &exec_out.stdout,
        ));
    }
    let guest_marketing_version = validate_guest_build_report(&exec_out.stdout, &build_num_str)?;

    let out_zip = scratch.out_dir.join("unsigned.zip");
    let out_zip_str = path_str(&out_zip, error_code::PREPARE_FAILED)?;
    let copy_back_timeout = tools.remaining_budget()?.min(VMPAL_COPY_TIMEOUT);
    let cp_back = vmpal
        .run(&VmpalCommand::Copy {
            from: format!("{clone_name}:polar-unsigned.zip"),
            to: out_zip_str.to_owned(),
            timeout: copy_back_timeout,
        })
        .map_err(|_| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "vmpal cp unsigned Conn.app.zip from guest failed",
            )
        })?;
    if !cp_back.success {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "vmpal cp unsigned Conn.app.zip from guest returned non-zero status",
        ));
    }

    // 8. Unconditionally stop and delete the disposable clone immediately after copying out the ZIP
    //    and ensure the in-memory ledger reflects cleared clone ownership.
    clone_guard.delete_once().map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "failed to delete disposable Polar build clone after build",
        )
    })?;
    ledger.active_clone = None;

    // 8. Seal `user/out/unsigned.zip` into root-owned immutable `in/unsigned.zip`, inspect ZIP +
    //    thin arm64 iOS Mach-O + Info.plist, and assemble immutable `evidence.json` on the host.
    let (unsigned_bytes, unsigned_sha) = scratch
        .seal_user_file_to_in(
            &["out", "unsigned.zip"],
            "unsigned.zip",
            MAX_UNSIGNED_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::PREPARE_FAILED, err))?;

    let inspected = inspect_unsigned_ios_zip(scratch)?;
    let plist_path = scratch.in_file_path("baseline-Info.plist");
    let plist_str = path_str(&plist_path, error_code::POLICY_VIOLATION)?;
    let plist_xml = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::POLICY_VIOLATION,
        "plutil convert Conn.app Info.plist",
    )?;
    let marketing_version = validate_ios_info_plist(&plist_xml.stdout, build_number)?;
    if marketing_version != guest_marketing_version {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Conn.app Info.plist marketing version disagrees with guest build report",
        ));
    }

    let evidence_bytes_vec = build_evidence_json(
        &release_id,
        &source_commit,
        ci_run_id,
        &clone_name,
        &marketing_version,
        build_number,
        &unsigned_sha,
        unsigned_bytes,
        &inspected.files,
    )?;
    let evidence_sha = hex_digest(&Sha256::digest(&evidence_bytes_vec));
    let evidence_len = evidence_bytes_vec.len() as u64;

    // 9. Privately retain immutable `unsigned.zip` + `evidence.json` and update ledger atomically.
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
            clone_name,
            prepared_at: Utc::now(),
        });
    }
    store.save_ledger(&ledger, error_code::PREPARE_FAILED)?;

    let receipt = PolarReceipt::Prepared {
        release_id,
        source_commit,
        marketing_version,
        build_number: build_number.to_string(),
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
            let live = run_ios_release_status(tools, &ios_script)?;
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
    let release_budget = tools.remaining_budget()?;
    let out = tools.run_raw(
        PYTHON3_PATH,
        &[
            "-I",
            script_str,
            "release",
            "--artifact",
            user_zip_str,
            "--evidence",
            user_ev_str,
            "--expected-sha256",
            unsigned_sha256.as_str(),
            "--expected-evidence-sha256",
            evidence_sha256.as_str(),
        ],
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

fn guest_build_failure_error(
    clone_name: &str,
    exit_code: Option<i32>,
    stdout: &str,
) -> ActionError {
    if let Some((guest_code, guest_message)) = extract_guest_build_error(stdout) {
        tracing::warn!(
            clone = %clone_name,
            exit_code = ?exit_code,
            guest_error_code = %guest_code,
            guest_error = %guest_message,
            "guest unsigned Conn.app build failed"
        );
        ActionError::coded(
            error_code::PREPARE_FAILED,
            format!(
                "guest unsigned Conn.app build failed (exit {exit_code:?}): {guest_code}: {guest_message}"
            ),
        )
    } else {
        tracing::warn!(
            clone = %clone_name,
            exit_code = ?exit_code,
            "guest unsigned Conn.app build failed without structured report"
        );
        ActionError::coded(
            error_code::PREPARE_FAILED,
            format!("guest unsigned Conn.app build failed (exit {exit_code:?})"),
        )
    }
}

fn extract_guest_build_error(stdout: &str) -> Option<(String, String)> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(parsed) = parse_guest_error_report(&val)
    {
        return Some(parsed);
    }

    let tail = if stdout.len() > MAX_GUEST_ERROR_SCAN_BYTES {
        let mut start = stdout.len() - MAX_GUEST_ERROR_SCAN_BYTES;
        while !stdout.is_char_boundary(start) {
            start += 1;
        }
        &stdout[start..]
    } else {
        stdout
    };

    for (idx, _) in tail.rmatch_indices('{').take(MAX_GUEST_ERROR_CANDIDATES) {
        let mut stream = serde_json::Deserializer::from_str(&tail[idx..]).into_iter::<Value>();
        if let Some(Ok(val)) = stream.next()
            && let Some(parsed) = parse_guest_error_report(&val)
        {
            return Some(parsed);
        }
    }
    None
}

fn parse_guest_error_report(val: &Value) -> Option<(String, String)> {
    let obj = val.as_object()?;
    if obj.get("schema").and_then(Value::as_str) != Some(GUEST_REPORT_SCHEMA) {
        return None;
    }
    if obj.get("status").and_then(Value::as_str) != Some("failed") {
        return None;
    }
    let raw_code = obj.get("error_code").and_then(Value::as_str)?;
    let raw_message = obj.get("message").and_then(Value::as_str)?;
    let code = sanitize_guest_error_field(raw_code, MAX_GUEST_ERROR_CODE_BYTES);
    let message = sanitize_guest_error_field(raw_message, MAX_GUEST_ERROR_MESSAGE_BYTES);
    if code.is_empty() || message.is_empty() {
        return None;
    }
    Some((code, message))
}

fn sanitize_guest_error_field(raw: &str, max_bytes: usize) -> String {
    let redacted = orbit_redact::redact_credentials(raw);
    let mut clean = String::with_capacity(redacted.len().min(max_bytes));
    let mut last_was_space = false;
    for ch in redacted.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !last_was_space && !clean.is_empty() {
                clean.push(' ');
                last_was_space = true;
            }
        } else {
            clean.push(ch);
            last_was_space = false;
        }
    }
    truncate_utf8_bytes(clean.trim(), max_bytes)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = "...";
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&text[..end]);
    out.push_str(suffix);
    out
}

fn validate_guest_build_report(
    stdout: &str,
    expected_build_number: &str,
) -> Result<String, ActionError> {
    let parsed: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        ActionError::coded(
            error_code::PREPARE_FAILED,
            "ios_guest_build.py did not emit valid JSON report",
        )
    })?;
    if parsed.get("schema").and_then(Value::as_str) != Some(GUEST_REPORT_SCHEMA)
        || parsed.get("status").and_then(Value::as_str) != Some("ok")
        || parsed.get("bundle_id").and_then(Value::as_str) != Some(POLAR_BUNDLE_ID)
        || parsed.get("build_number").and_then(Value::as_str) != Some(expected_build_number)
        || parsed.get("simulator_deleted").and_then(Value::as_bool) != Some(true)
    {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "ios_guest_build.py report failed schema, build, or simulator cleanup check",
        ));
    }
    let tests = parsed
        .get("tests")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "ios_guest_build.py report is missing test summary",
            )
        })?;
    let passed = tests
        .get("passed_tests")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let failed = tests
        .get("failed_tests")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if tests.get("result").and_then(Value::as_str) != Some("Passed") || passed == 0 || failed != 0 {
        return Err(ActionError::coded(
            error_code::PREPARE_FAILED,
            "ios_guest_build.py did not certify passing Xcode simulator tests",
        ));
    }
    let marketing = parsed
        .get("marketing_version")
        .and_then(Value::as_str)
        .filter(|v| is_valid_marketing_version(v))
        .ok_or_else(|| {
            ActionError::coded(
                error_code::PREPARE_FAILED,
                "ios_guest_build.py report has missing or invalid marketing_version",
            )
        })?;
    Ok(marketing.to_owned())
}

fn path_str<'a>(path: &'a Path, code: &'static str) -> Result<&'a str, ActionError> {
    path.to_str()
        .ok_or_else(|| ActionError::coded(code, "workspace path is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::Cursor;

    use orbit_proto::polar_release::release_id_for_commit;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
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

    fn nick_root_host(home: PathBuf) -> HostState {
        HostState {
            node: POLAR_HOST.into(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "nick".into(),
                uid: 501,
                gid: 20,
                home,
            }),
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

    fn ios_info_plist(version: &str, build: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{POLAR_BUNDLE_ID}</string>
  <key>CFBundleExecutable</key><string>Conn</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{build}</string>
</dict></plist>"#
        )
    }

    fn build_unsigned_ios_zip(version: &str, build: &str, platform: u32) -> Vec<u8> {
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
                .write_all(ios_info_plist(version, build).as_bytes())
                .unwrap();
            writer.start_file("Conn.app/Conn", exec_opts).unwrap();
            writer.write_all(&build_arm64_ios_macho(platform)).unwrap();
            writer
                .add_directory("Conn.app/DesignKit_DesignKit.bundle/", dir_opts)
                .unwrap();
            writer
                .start_file("Conn.app/DesignKit_DesignKit.bundle/Assets.car", file_opts)
                .unwrap();
            writer.write_all(b"designkit-assets-bytes").unwrap();
            writer.finish().unwrap();
        }
        cursor.into_inner()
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
        designkit_rev: Option<String>,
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
                            | PLUTIL_PATH
                            | GIT_PATH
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
                    .unwrap_or_else(|| "nick\n".into())),
                HOSTNAME_PATH => ok("nick\n".into()),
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
                PLUTIL_PATH => {
                    let xml = fs::read_to_string(args.last().unwrap()).unwrap();
                    ok(xml)
                }
                GIT_PATH => {
                    if args.first().map(String::as_str) == Some("init") {
                        fs::create_dir_all(args.last().unwrap()).unwrap();
                        return ok(String::new());
                    }
                    if args.iter().any(|a| a == "fetch") {
                        assert!(args.iter().any(|a| a == "credential.helper="));
                        assert!(args.iter().any(|a| a == "http.followRedirects=false"));
                        assert!(args.iter().any(|a| a == ORBIT_PUBLIC_GIT_URL));
                        return ok(String::new());
                    }
                    if args.iter().any(|a| a == "rev-parse") {
                        let target = args.last().unwrap();
                        if target.starts_with(APPROVED_DESIGNKIT_COMMIT) {
                            return ok(format!(
                                "{}\n",
                                self.faults
                                    .designkit_rev
                                    .as_deref()
                                    .unwrap_or(APPROVED_DESIGNKIT_COMMIT)
                            ));
                        }
                        return ok(format!("{SAMPLE_COMMIT}\n"));
                    }
                    if args.iter().any(|a| a == "archive") {
                        let o_pos = args.iter().position(|a| a == "-o").unwrap();
                        fs::write(&args[o_pos + 1], b"fake-git-archive-tar-gz").unwrap();
                        return ok(String::new());
                    }
                    Err(ToolRunError::Failed(format!(
                        "unexpected git args: {args:?}"
                    )))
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
                                "host": POLAR_HOST,
                                "bundle_id": POLAR_BUNDLE_ID,
                                "device_name": "Polar",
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
                                "designkit_commit": ev["source"]["designkit_commit"],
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

    struct FakeVmpal {
        list_json: RefCell<String>,
        commands: RefCell<Vec<VmpalCommand>>,
        built_zip: RefCell<Vec<u8>>,
        fail_exec: bool,
        fail_exec_stdout: Option<String>,
        fail_start_vm_limit: bool,
    }

    impl FakeVmpal {
        fn with_stopped_nick_vm(zip: Vec<u8>) -> Self {
            Self {
                list_json: RefCell::new(
                    json!({"vms": [{"name": "nick-vm", "state": "stopped"}]}).to_string(),
                ),
                commands: RefCell::new(Vec::new()),
                built_zip: RefCell::new(zip),
                fail_exec: false,
                fail_exec_stdout: None,
                fail_start_vm_limit: false,
            }
        }
    }

    impl VmpalHost for FakeVmpal {
        fn run(&self, command: &VmpalCommand) -> Result<vmpal::CmdOutput, String> {
            self.commands.borrow_mut().push(command.clone());
            match command {
                VmpalCommand::List => Ok(vmpal::CmdOutput {
                    success: true,
                    code: Some(0),
                    stdout: self.list_json.borrow().clone(),
                    stderr: String::new(),
                }),
                VmpalCommand::Clone { .. } | VmpalCommand::Delete { .. } => Ok(vmpal::CmdOutput {
                    success: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                }),
                VmpalCommand::Start { .. } => {
                    if self.fail_start_vm_limit {
                        Ok(vmpal::CmdOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: "Two macOS VMs are running already, as many as macOS allows."
                                .into(),
                        })
                    } else {
                        Ok(vmpal::CmdOutput {
                            success: true,
                            code: Some(0),
                            stdout: String::new(),
                            stderr: String::new(),
                        })
                    }
                }
                VmpalCommand::Exec { command, .. } => {
                    if self.fail_exec {
                        return Ok(vmpal::CmdOutput {
                            success: false,
                            code: Some(1),
                            stdout: self.fail_exec_stdout.clone().unwrap_or_default(),
                            stderr: "xcodebuild failed".into(),
                        });
                    }
                    let build_pos = command
                        .iter()
                        .position(|a| a == "--build-number")
                        .expect("--build-number");
                    let build_num = &command[build_pos + 1];
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: json!({
                            "schema": GUEST_REPORT_SCHEMA,
                            "status": "ok",
                            "guest_host": "nick-vm-clone",
                            "bundle_id": POLAR_BUNDLE_ID,
                            "marketing_version": "0.1.0",
                            "build_number": build_num,
                            "deployment_target": "26.0",
                            "output_zip": "polar-unsigned.zip",
                            "simulator_deleted": true,
                            "tests": {
                                "result": "Passed",
                                "total_tests": 42,
                                "passed_tests": 42,
                                "failed_tests": 0,
                                "skipped_tests": 0
                            }
                        })
                        .to_string(),
                        stderr: String::new(),
                    })
                }
                VmpalCommand::Copy { from, to, .. } => {
                    if from.ends_with(":polar-unsigned.zip") {
                        fs::write(to, self.built_zip.borrow().as_slice())
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                other => Err(format!("unexpected vmpal command: {other:?}")),
            }
        }

        fn copy_in(
            &self,
            _name: &str,
            guest_path: &str,
            contents: &[u8],
        ) -> Result<vmpal::CmdOutput, String> {
            assert_eq!(guest_path, "polar-build.py");
            assert!(!contents.is_empty());
            Ok(vmpal::CmdOutput {
                success: true,
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn prepare_and_deliver_end_to_end_allocates_strictly_newer_build_cleans_clone_and_replays() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();

        // Polar has build 144 -> host must allocate build 145.
        let unsigned_zip = build_unsigned_ios_zip("0.1.0", "145", 2);
        let tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("144".into()),
            ..ToolFaults::default()
        });
        let vmpal = FakeVmpal::with_stopped_nick_vm(unsigned_zip);

        let prep_order = PolarOrder::Prepare {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 987_654,
            ci_run_attempt: 1,
        };
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal,
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect("prepare must succeed");
        let prepared: PolarReceipt = serde_json::from_value(prep_val).unwrap();
        prepared
            .validate_against(&prep_order)
            .expect("prepared receipt valid");

        let PolarReceipt::Prepared {
            build_number,
            unsigned_sha256,
            evidence_sha256,
            marketing_version,
            ..
        } = &prepared
        else {
            panic!("expected Prepared receipt");
        };
        assert_eq!(build_number, "145");
        assert_eq!(marketing_version, "0.1.0");

        // Verify disposable clone was cloned from nick-vm, started headless (no Configure forward),
        // and deleted cleanly.
        let cmds = vmpal.commands.borrow();
        assert!(
            cmds.iter().any(
                |c| matches!(c, VmpalCommand::Clone { template, .. } if template == "nick-vm")
            )
        );
        assert!(cmds.iter().any(|c| matches!(c, VmpalCommand::Start { .. })));
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, VmpalCommand::Configure { .. }))
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, VmpalCommand::Delete { .. }))
        );

        // Replaying exact same prepare returns cached Prepared receipt without running VMPal again.
        let count_before_replay = cmds.len();
        drop(cmds);
        let replay_val = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal,
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect("idempotent prepare replay must succeed");
        assert_eq!(
            serde_json::from_value::<PolarReceipt>(replay_val).unwrap(),
            prepared
        );
        assert_eq!(vmpal.commands.borrow().len(), count_before_replay);

        // Deliver phase succeeds and confirms app_launched=false + signed_sha256.
        let deliver_order = PolarOrder::Deliver {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 987_654,
            ci_run_attempt: 1,
            build_number: build_number.clone(),
            unsigned_sha256: unsigned_sha256.clone(),
            evidence_sha256: evidence_sha256.clone(),
        };
        let deliver_val = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal,
            &serde_json::to_value(&deliver_order).unwrap(),
            &RunControls::default(),
        )
        .expect("deliver must succeed");
        let delivered: PolarReceipt = serde_json::from_value(deliver_val).unwrap();
        delivered
            .validate_against(&deliver_order)
            .expect("delivered receipt valid");
        let PolarReceipt::Delivered {
            status,
            signed_sha256,
            app_launched,
            ..
        } = delivered
        else {
            panic!("expected Delivered receipt");
        };
        assert_eq!(status, DeliveryStatus::Installed);
        assert_eq!(
            signed_sha256.as_ref().map(Sha256Hex::as_str),
            Some(SAMPLE_SIGNED_SHA)
        );
        assert!(!app_launched);

        // Second deliver replays Completed state as already_installed without calling ios_release.py release again.
        let calls_before = tools.calls.borrow().len();
        let deliver_replay_val = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal,
            &serde_json::to_value(&deliver_order).unwrap(),
            &RunControls::default(),
        )
        .expect("completed deliver replay must succeed");
        let deliver_replay: PolarReceipt = serde_json::from_value(deliver_replay_val).unwrap();
        deliver_replay
            .validate_against(&deliver_order)
            .expect("completed installed deliver replay receipt must pass proto validation");
        assert!(matches!(
            deliver_replay,
            PolarReceipt::Delivered {
                status: DeliveryStatus::AlreadyInstalled,
                signed_sha256: Some(ref sha),
                app_launched: false,
                ..
            } if sha.as_str() == SAMPLE_SIGNED_SHA
        ));
        assert!(!tools.calls.borrow()[calls_before..].iter().any(|argv| {
            argv.iter().any(|a| a == PYTHON3_PATH) && argv.iter().any(|a| a == "release")
        }));
    }

    #[test]
    fn prepare_deletes_clone_on_guest_build_failure_and_refuses_running_template_or_vm_cap() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();
        let host = nick_root_host(home_dir);
        let prep_order = PolarOrder::Prepare {
            release_id: release_id_for_commit(SAMPLE_COMMIT).unwrap(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 100,
            ci_run_attempt: 1,
        };
        let params = serde_json::to_value(&prep_order).unwrap();
        let tools = FakePolarTools::new(ToolFaults::default());

        // 1. Running `nick-vm` -> polar.busy (never clones a running template).
        let vmpal_running = FakeVmpal::with_stopped_nick_vm(Vec::new());
        *vmpal_running.list_json.borrow_mut() =
            json!({"vms": [{"name": "nick-vm", "state": "running"}]}).to_string();
        let err = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal_running,
            &params,
            &RunControls::default(),
        )
        .expect_err("running nick-vm must be refused");
        assert_eq!(err.code(), error_code::BUSY);

        // 2. Two VMs already running -> polar.unavailable (max-2 VM limit).
        let vmpal_full = FakeVmpal::with_stopped_nick_vm(Vec::new());
        *vmpal_full.list_json.borrow_mut() = json!({"vms": [
            {"name": "nick-vm", "state": "stopped"},
            {"name": "orbit-task-1", "state": "running"},
            {"name": "orbit-task-2", "state": "running"}
        ]})
        .to_string();
        let err = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal_full,
            &params,
            &RunControls::default(),
        )
        .expect_err("full VM capacity must fail");
        assert_eq!(err.code(), error_code::UNAVAILABLE);

        // 3. Guest build failure MUST still delete the owned disposable clone.
        let mut vmpal_fail = FakeVmpal::with_stopped_nick_vm(Vec::new());
        vmpal_fail.fail_exec = true;
        let err = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal_fail,
            &params,
            &RunControls::default(),
        )
        .expect_err("guest build failure must fail prepare");
        assert_eq!(err.code(), error_code::PREPARE_FAILED);
        assert!(
            vmpal_fail
                .commands
                .borrow()
                .iter()
                .any(|c| matches!(c, VmpalCommand::Delete { .. })),
            "disposable clone must be deleted on guest build failure"
        );
    }

    #[test]
    fn refuses_vm_host_simulator_binary_mismatched_deliver_and_ambiguous_prior_delivery() {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();
        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();
        let prep_order = PolarOrder::Prepare {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 200,
            ci_run_attempt: 1,
        };
        let prep_params = serde_json::to_value(&prep_order).unwrap();

        // 1. Inside a VM (`kern.hv_vmm_present == 1`) -> HOST_REFUSED.
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults {
                hv_vmm_present: Some("1\n".into()),
                ..ToolFaults::default()
            }),
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("VM host must be refused");
        assert_eq!(err.code(), error_code::HOST_REFUSED);

        // 2. Simulator Mach-O (PLATFORM_IOSSIMULATOR = 7) -> POLICY_VIOLATION.
        let sim_zip = build_unsigned_ios_zip("0.1.0", "145", 7);
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &FakeVmpal::with_stopped_nick_vm(sim_zip),
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("iOS simulator binary must be refused");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 3. Prepare cleanly (build 145), then test mismatched deliver & ambiguous prior delivery.
        let good_zip = build_unsigned_ios_zip("0.1.0", "145", 2);
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &FakeVmpal::with_stopped_nick_vm(good_zip),
            &prep_params,
            &RunControls::default(),
        )
        .expect("prepare valid");
        let PolarReceipt::Prepared {
            build_number,
            unsigned_sha256,
            evidence_sha256,
            ..
        } = serde_json::from_value::<PolarReceipt>(prep_val).unwrap()
        else {
            panic!("expected Prepared");
        };

        // Wrong ci_run_attempt on deliver -> EVIDENCE_INVALID (non-retryable).
        let wrong_attempt = PolarOrder::Deliver {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 200,
            ci_run_attempt: 2,
            build_number: build_number.clone(),
            unsigned_sha256: unsigned_sha256.clone(),
            evidence_sha256: evidence_sha256.clone(),
        };
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &serde_json::to_value(&wrong_attempt).unwrap(),
            &RunControls::default(),
        )
        .expect_err("wrong ci_run_attempt must fail");
        assert_eq!(err.code(), error_code::EVIDENCE_INVALID);

        // First deliver fails ambiguously AFTER signing/install started -> keeps InProgress.
        let deliver_order = PolarOrder::Deliver {
            release_id,
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 200,
            ci_run_attempt: 1,
            build_number,
            unsigned_sha256,
            evidence_sha256,
        };
        let deliver_params = serde_json::to_value(&deliver_order).unwrap();
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults {
                release_override: Some(ToolOutput {
                    success: false,
                    code: Some(1),
                    stdout: json!({
                        "schema": RESULT_SCHEMA,
                        "status": "refused",
                        "error_code": "post_install_verification_failed",
                        "message": "device disconnected mid-install"
                    })
                    .to_string(),
                    stderr: String::new(),
                }),
                ..ToolFaults::default()
            }),
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &deliver_params,
            &RunControls::default(),
        )
        .expect_err("ambiguous post-install failure must fail");
        assert_eq!(err.code(), error_code::DELIVER_FAILED);

        // Retrying deliver while Polar still reports old build 144 MUST refuse fresh signing!
        let retry_tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("144".into()),
            ..ToolFaults::default()
        });
        let err = run_with_controls(
            &host,
            &state_dir,
            &retry_tools,
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &deliver_params,
            &RunControls::default(),
        )
        .expect_err("ambiguous prior delivery must refuse fresh signing");
        assert_eq!(err.code(), error_code::DELIVER_FAILED);
        assert!(
            !retry_tools
                .calls
                .borrow()
                .iter()
                .any(|argv| argv.iter().any(|a| a == PYTHON3_PATH)
                    && argv.iter().any(|a| a == "release")),
            "ios_release.py release must NEVER be invoked on ambiguous recovery without Polar match"
        );
    }

    #[test]
    fn from_live_host_enforces_physical_nick_and_non_root_primary_user() {
        let err = HostState::from_live_host("mini".into(), Some(501), None)
            .expect_err("non-nick or non-macos live host must be refused");
        assert_eq!(err.code(), error_code::HOST_REFUSED);
    }

    #[test]
    fn concurrent_polar_lock_returns_transient_polar_busy() {
        let _serial = serial_guard();
        let _held = POLAR_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let host = nick_root_host(tmp.path().to_path_buf());
        let prep_order = PolarOrder::Prepare {
            release_id: release_id_for_commit(SAMPLE_COMMIT).unwrap(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 300,
            ci_run_attempt: 1,
        };
        let err = run_with_controls(
            &host,
            tmp.path(),
            &FakePolarTools::new(ToolFaults::default()),
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect_err("concurrent Polar run must return polar.busy");
        assert_eq!(err.code(), error_code::BUSY);
        assert!(error_code::is_transient(err.code()));
    }

    #[test]
    fn allocates_above_status_ledger_high_water_uses_guest_python_allowlist_and_classifies_errors()
    {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();

        // Polar is at 144, but host signing ledger high-water is 149 -> must allocate 150.
        let unsigned_zip = build_unsigned_ios_zip("0.1.0", "150", 2);
        let tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("144".into()),
            ledger_high_water_build: Some("149".into()),
            ..ToolFaults::default()
        });
        let vmpal = FakeVmpal::with_stopped_nick_vm(unsigned_zip);
        let prep_order = PolarOrder::Prepare {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 400,
            ci_run_attempt: 1,
        };
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal,
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect("prepare above ledger_high_water_build must succeed");
        let PolarReceipt::Prepared {
            build_number,
            unsigned_sha256,
            evidence_sha256,
            ..
        } = serde_json::from_value::<PolarReceipt>(prep_val).unwrap()
        else {
            panic!("expected Prepared");
        };
        assert_eq!(build_number, "150");

        // Verify guest exec uses trusted Python allowlist fallback with `-I` and `polar-build.py`.
        let exec_cmd = vmpal
            .commands
            .borrow()
            .iter()
            .find_map(|c| match c {
                VmpalCommand::Exec { command, .. } => Some(command.clone()),
                _ => None,
            })
            .expect("vmpal exec command");
        assert_eq!(exec_cmd[0], "/bin/sh");
        assert_eq!(exec_cmd[1], "-eu");
        assert_eq!(exec_cmd[2], "-c");
        assert!(exec_cmd[3].contains("/usr/local/bin/python3"));
        assert!(exec_cmd[3].contains("/opt/homebrew/bin/python3"));
        assert!(exec_cmd[3].contains("/usr/bin/python3"));
        assert!(exec_cmd[3].contains("exec \"$py\" -I \"$@\""));
        assert_eq!(exec_cmd[5], "polar-build.py");

        // Verify ambiguous InProgress delivery recovers cleanly when Polar matches `pending_install`.
        let deliver_order = PolarOrder::Deliver {
            release_id,
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 400,
            ci_run_attempt: 1,
            build_number: "150".into(),
            unsigned_sha256: unsigned_sha256.clone(),
            evidence_sha256,
        };
        let deliver_params = serde_json::to_value(&deliver_order).unwrap();
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults {
                release_override: Some(ToolOutput {
                    success: false,
                    code: Some(1),
                    stdout: json!({
                        "schema": RESULT_SCHEMA,
                        "status": "refused",
                        "error_code": "post_install_verification_failed",
                    })
                    .to_string(),
                    stderr: String::new(),
                }),
                ..ToolFaults::default()
            }),
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &deliver_params,
            &RunControls::default(),
        )
        .expect_err("ambiguous post-install failure leaves InProgress");
        assert_eq!(err.code(), error_code::DELIVER_FAILED);

        let recover_tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("150".into()),
            pending_install_unsigned_sha: Some(unsigned_sha256.as_str().to_owned()),
            release_override: Some(ToolOutput {
                success: true,
                code: Some(0),
                stdout: json!({
                    "schema": RESULT_SCHEMA,
                    "status": "already_installed",
                    "app_launched": false,
                    "bundle_id": POLAR_BUNDLE_ID,
                    "version": "0.1.0",
                    "build_number": "150",
                    "release_id": deliver_order.release_id(),
                    "commit": SAMPLE_COMMIT,
                    "unsigned_archive_sha256": unsigned_sha256.as_str(),
                    "signed_archive_sha256": SAMPLE_SIGNED_SHA,
                })
                .to_string(),
                stderr: String::new(),
            }),
            ..ToolFaults::default()
        });
        let recovered: PolarReceipt = serde_json::from_value(
            run_with_controls(
                &host,
                &state_dir,
                &recover_tools,
                &FakeVmpal::with_stopped_nick_vm(Vec::new()),
                &deliver_params,
                &RunControls::default(),
            )
            .expect("confirmed pending_install match on Polar must recover cleanly"),
        )
        .unwrap();
        assert!(matches!(
            recovered,
            PolarReceipt::Delivered {
                status: DeliveryStatus::AlreadyInstalled,
                app_launched: false,
                ..
            }
        ));

        // Verify aligned ios_release.py error code classification and pre-sign safety table.
        let cases = [
            ("lock_busy", Some(4), error_code::BUSY, true),
            ("polar_ambiguous", Some(1), error_code::UNAVAILABLE, true),
            (
                "polar_app_not_installed",
                Some(1),
                error_code::UNAVAILABLE,
                true,
            ),
            (
                "keychain_unavailable",
                Some(1),
                error_code::SESSION_UNAVAILABLE,
                true,
            ),
            ("size_mismatch", Some(1), error_code::EVIDENCE_INVALID, true),
            (
                "evidence_file_mismatch",
                Some(1),
                error_code::EVIDENCE_INVALID,
                true,
            ),
            (
                "archive_incomplete",
                Some(1),
                error_code::EVIDENCE_INVALID,
                true,
            ),
            (
                "downgrade_refused",
                Some(3),
                error_code::POLICY_VIOLATION,
                true,
            ),
            (
                "codesign_failed",
                Some(1),
                error_code::DELIVER_FAILED,
                false,
            ),
            (
                "polar_install_failed",
                Some(1),
                error_code::DELIVER_FAILED,
                false,
            ),
            (
                "post_install_verification_failed",
                Some(1),
                error_code::DELIVER_FAILED,
                false,
            ),
        ];
        for (inner, exit_code, expected_code, expected_pre_sign) in cases {
            let out = ToolOutput {
                success: false,
                code: exit_code,
                stdout: json!({"schema": RESULT_SCHEMA, "status": "refused", "error_code": inner})
                    .to_string(),
                stderr: String::new(),
            };
            let mapped = classify_ios_release_failure(&out, error_code::DELIVER_FAILED);
            assert_eq!(mapped.code(), expected_code, "error_code {inner}");
            assert_eq!(
                is_guaranteed_pre_sign_refusal(&out, mapped.code()),
                expected_pre_sign,
                "pre_sign for {inner}"
            );
        }
    }

    /// Stateful VMPal double simulating a real VM inventory across crash/restart boundaries,
    /// with optional ledger-on-disk assertions BEFORE clone/start mutations execute.
    struct StatefulVmpal {
        vms: RefCell<Vec<(String, String)>>,
        commands: RefCell<Vec<VmpalCommand>>,
        built_zip: RefCell<Vec<u8>>,
        ledger_path: Option<PathBuf>,
        observed_clone_phase: RefCell<Option<CloneLifecyclePhase>>,
        observed_start_phase: RefCell<Option<CloneLifecyclePhase>>,
        fail_clone: bool,
        fail_start_vm_limit: bool,
    }

    impl StatefulVmpal {
        fn new(initial: Vec<(&str, &str)>, zip: Vec<u8>) -> Self {
            Self {
                vms: RefCell::new(
                    initial
                        .into_iter()
                        .map(|(n, s)| (n.to_owned(), s.to_owned()))
                        .collect(),
                ),
                commands: RefCell::new(Vec::new()),
                built_zip: RefCell::new(zip),
                ledger_path: None,
                observed_clone_phase: RefCell::new(None),
                observed_start_phase: RefCell::new(None),
                fail_clone: false,
                fail_start_vm_limit: false,
            }
        }

        fn vm_names(&self) -> Vec<(String, String)> {
            self.vms.borrow().clone()
        }

        fn deleted_names(&self) -> Vec<String> {
            self.commands
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    VmpalCommand::Delete { name } => Some(name.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    impl VmpalHost for StatefulVmpal {
        fn run(&self, command: &VmpalCommand) -> Result<vmpal::CmdOutput, String> {
            self.commands.borrow_mut().push(command.clone());
            match command {
                VmpalCommand::List => {
                    let entries: Vec<Value> = self
                        .vms
                        .borrow()
                        .iter()
                        .map(|(name, state)| json!({"name": name, "state": state}))
                        .collect();
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: json!({"vms": entries}).to_string(),
                        stderr: String::new(),
                    })
                }
                VmpalCommand::Clone { clone, .. } => {
                    // Verify ownership record was ALREADY persisted on disk BEFORE `vmpal clone`.
                    if let Some(path) = &self.ledger_path {
                        let bytes = fs::read(path).expect("ledger must exist before vmpal clone");
                        let ledger: PolarLedger =
                            serde_json::from_slice(&bytes).expect("valid ledger json");
                        let owned = ledger
                            .active_clone
                            .expect("active_clone MUST be persisted before vmpal clone");
                        assert_eq!(owned.clone_name, *clone);
                        *self.observed_clone_phase.borrow_mut() = Some(owned.phase);
                    }
                    if self.fail_clone {
                        return Ok(vmpal::CmdOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: "clone failed".into(),
                        });
                    }
                    self.vms
                        .borrow_mut()
                        .push((clone.clone(), "stopped".to_owned()));
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                VmpalCommand::Start { name } => {
                    if let Some(path) = &self.ledger_path {
                        let bytes = fs::read(path).expect("ledger must exist before vmpal start");
                        let ledger: PolarLedger =
                            serde_json::from_slice(&bytes).expect("valid ledger json");
                        let owned = ledger
                            .active_clone
                            .expect("active_clone MUST be persisted before vmpal start");
                        assert_eq!(owned.clone_name, *name);
                        *self.observed_start_phase.borrow_mut() = Some(owned.phase);
                    }
                    if self.fail_start_vm_limit {
                        return Ok(vmpal::CmdOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: "Two macOS VMs are running already, as many as macOS allows."
                                .into(),
                        });
                    }
                    for (vm_name, state) in self.vms.borrow_mut().iter_mut() {
                        if vm_name == name {
                            *state = "running".to_owned();
                        }
                    }
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                VmpalCommand::Delete { name } => {
                    let mut vms = self.vms.borrow_mut();
                    let before = vms.len();
                    vms.retain(|(vm_name, _)| vm_name != name);
                    let removed = vms.len() < before;
                    Ok(vmpal::CmdOutput {
                        success: removed,
                        code: Some(if removed { 0 } else { 1 }),
                        stdout: String::new(),
                        stderr: if removed {
                            String::new()
                        } else {
                            "vm not found".into()
                        },
                    })
                }
                VmpalCommand::Exec { command, .. } => {
                    let build_pos = command
                        .iter()
                        .position(|a| a == "--build-number")
                        .expect("--build-number");
                    let build_num = &command[build_pos + 1];
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: json!({
                            "schema": GUEST_REPORT_SCHEMA,
                            "status": "ok",
                            "guest_host": "nick-vm-clone",
                            "bundle_id": POLAR_BUNDLE_ID,
                            "marketing_version": "0.1.0",
                            "build_number": build_num,
                            "deployment_target": "26.0",
                            "output_zip": "polar-unsigned.zip",
                            "simulator_deleted": true,
                            "tests": {
                                "result": "Passed",
                                "total_tests": 42,
                                "passed_tests": 42,
                                "failed_tests": 0,
                                "skipped_tests": 0
                            }
                        })
                        .to_string(),
                        stderr: String::new(),
                    })
                }
                VmpalCommand::Copy { from, to, .. } => {
                    if from.ends_with(":polar-unsigned.zip") {
                        fs::write(to, self.built_zip.borrow().as_slice())
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(vmpal::CmdOutput {
                        success: true,
                        code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                other => Err(format!("unexpected vmpal command: {other:?}")),
            }
        }

        fn copy_in(
            &self,
            _name: &str,
            guest_path: &str,
            contents: &[u8],
        ) -> Result<vmpal::CmdOutput, String> {
            assert_eq!(guest_path, "polar-build.py");
            assert!(!contents.is_empty());
            Ok(vmpal::CmdOutput {
                success: true,
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn reconciles_owned_running_and_stopped_orphans_after_abrupt_termination_without_burning_build()
    {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();
        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();

        // A. Simulate abrupt termination while an owned clone from step 1 (`build 145`) is still
        //    RUNNING, alongside a running unrelated VM (`orbit-task-7`) and a stopped unowned
        //    `orbit-polar-manual` VM. Without reconciliation this would return `polar.busy` and
        //    saturate Apple's 2-VM cap indefinitely.
        let store = PolarStore::open(&state_dir).unwrap();
        let orphan_running = canonical_polar_clone_name(SAMPLE_COMMIT, 145, 1);
        let mut seeded = PolarLedger {
            schema: LEDGER_SCHEMA_VERSION,
            high_water_build: 145,
            active_clone: Some(OwnedCloneRecord {
                clone_name: orphan_running.clone(),
                template_vm: POLAR_TEMPLATE_VM.into(),
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                build_number: 145,
                prepare_step: 1,
                phase: CloneLifecyclePhase::Running,
                owner_pid: 999_999,
                recorded_at: Utc::now(),
            }),
            releases: BTreeMap::new(),
        };
        seeded.releases.insert(
            release_id.clone(),
            ReleaseRecord {
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 500,
                ci_run_attempt: 1,
                build_number: 145,
                prepare_step: 1,
                prepared: None,
                delivery: DeliveryState::NotStarted,
            },
        );
        store
            .save_ledger(&seeded, error_code::PREPARE_FAILED)
            .unwrap();

        let mut vmpal_a = StatefulVmpal::new(
            vec![
                ("nick-vm", "stopped"),
                (&orphan_running, "running"),
                ("orbit-task-7", "running"),
                ("orbit-polar-manual", "stopped"),
            ],
            build_unsigned_ios_zip("0.1.0", "145", 2),
        );
        vmpal_a.ledger_path = Some(store.ledger_path.clone());

        // Restart interrupted prepare under new attempt -> must reconcile ONLY `orphan_running`,
        // preserve `nick-vm`, `orbit-task-7`, and `orbit-polar-manual`, reuse build 145 without
        // burning 146, and execute under step 2 (`-s2`).
        let restart_order = PolarOrder::Prepare {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 500,
            ci_run_attempt: 2,
        };
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("144".into()),
                ..ToolFaults::default()
            }),
            &vmpal_a,
            &serde_json::to_value(&restart_order).unwrap(),
            &RunControls::default(),
        )
        .expect("restarted prepare must reconcile running orphan and succeed");

        let PolarReceipt::Prepared { build_number, .. } =
            serde_json::from_value::<PolarReceipt>(prep_val).unwrap()
        else {
            panic!("expected Prepared receipt");
        };
        assert_eq!(
            build_number, "145",
            "interrupted prepare restart must not burn build allocations"
        );
        assert_eq!(
            *vmpal_a.observed_clone_phase.borrow(),
            Some(CloneLifecyclePhase::Cloning),
            "ownership record must be persisted in Cloning phase BEFORE vmpal clone"
        );
        assert_eq!(
            *vmpal_a.observed_start_phase.borrow(),
            Some(CloneLifecyclePhase::Starting),
            "ownership record must transition to Starting BEFORE vmpal start"
        );

        let step2_clone = canonical_polar_clone_name(SAMPLE_COMMIT, 145, 2);
        assert_eq!(
            vmpal_a.deleted_names(),
            vec![orphan_running, step2_clone.clone()],
            "must delete ONLY the proven owned orphan and the step-2 clone"
        );
        assert_eq!(
            vmpal_a.vm_names(),
            vec![
                ("nick-vm".into(), "stopped".into()),
                ("orbit-task-7".into(), "running".into()),
                ("orbit-polar-manual".into(), "stopped".into()),
            ],
            "template, unrelated running VM, and unowned prefix VM must stay untouched"
        );
        let ledger_after_a = store.load_ledger(error_code::PREPARE_FAILED).unwrap();
        assert_eq!(ledger_after_a.active_clone, None);
        assert_eq!(ledger_after_a.high_water_build, 145);
        assert_eq!(
            ledger_after_a.releases[&release_id]
                .prepared
                .as_ref()
                .unwrap()
                .clone_name,
            step2_clone
        );

        // B. Simulate abrupt termination right after `vmpal clone` before `vmpal start`
        //    (orphaned STOPPED clone in `Starting` phase).
        let tmp_b = tempfile::tempdir().unwrap();
        let state_b = tmp_b.path().join("state");
        fs::create_dir_all(&state_b).unwrap();
        let store_b = PolarStore::open(&state_b).unwrap();
        let orphan_stopped_s = canonical_polar_clone_name(SAMPLE_COMMIT, 146, 1);
        let mut seeded_b = PolarLedger {
            schema: LEDGER_SCHEMA_VERSION,
            high_water_build: 146,
            active_clone: Some(OwnedCloneRecord {
                clone_name: orphan_stopped_s.clone(),
                template_vm: POLAR_TEMPLATE_VM.into(),
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                build_number: 146,
                prepare_step: 1,
                phase: CloneLifecyclePhase::Starting,
                owner_pid: 777_777,
                recorded_at: Utc::now(),
            }),
            releases: BTreeMap::new(),
        };
        seeded_b.releases.insert(
            release_id.clone(),
            ReleaseRecord {
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 601,
                ci_run_attempt: 1,
                build_number: 146,
                prepare_step: 1,
                prepared: None,
                delivery: DeliveryState::NotStarted,
            },
        );
        store_b
            .save_ledger(&seeded_b, error_code::PREPARE_FAILED)
            .unwrap();

        let vmpal_stopped = StatefulVmpal::new(
            vec![("nick-vm", "stopped"), (&orphan_stopped_s, "stopped")],
            build_unsigned_ios_zip("0.1.0", "146", 2),
        );
        let prep_b = run_with_controls(
            &host,
            &state_b,
            &FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("145".into()),
                ..ToolFaults::default()
            }),
            &vmpal_stopped,
            &serde_json::to_value(PolarOrder::Prepare {
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 601,
                ci_run_attempt: 2,
            })
            .unwrap(),
            &RunControls::default(),
        )
        .expect("restarted prepare must reconcile stopped clone left after clone");
        let PolarReceipt::Prepared { build_number, .. } =
            serde_json::from_value::<PolarReceipt>(prep_b).unwrap()
        else {
            panic!("expected Prepared");
        };
        assert_eq!(build_number, "146");
        assert_eq!(
            vmpal_stopped.deleted_names(),
            vec![
                orphan_stopped_s,
                canonical_polar_clone_name(SAMPLE_COMMIT, 146, 2)
            ]
        );
        assert_eq!(
            store_b
                .load_ledger(error_code::PREPARE_FAILED)
                .unwrap()
                .active_clone,
            None
        );

        // C. Crash persisted `Cloning` BEFORE `vmpal clone` created any VM -> reconcile sees
        //    absence, issues no delete for it, clears ownership, reuses build 146 under step 2.
        let tmp_c = tempfile::tempdir().unwrap();
        let state_c = tmp_c.path().join("state");
        fs::create_dir_all(&state_c).unwrap();
        let store_c = PolarStore::open(&state_c).unwrap();
        let phantom_clone = canonical_polar_clone_name(SAMPLE_COMMIT, 146, 1);
        let mut seeded_c = PolarLedger {
            schema: LEDGER_SCHEMA_VERSION,
            high_water_build: 146,
            active_clone: Some(OwnedCloneRecord {
                clone_name: phantom_clone.clone(),
                template_vm: POLAR_TEMPLATE_VM.into(),
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                build_number: 146,
                prepare_step: 1,
                phase: CloneLifecyclePhase::Cloning,
                owner_pid: 666_666,
                recorded_at: Utc::now(),
            }),
            releases: BTreeMap::new(),
        };
        seeded_c.releases.insert(
            release_id.clone(),
            ReleaseRecord {
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 602,
                ci_run_attempt: 1,
                build_number: 146,
                prepare_step: 1,
                prepared: None,
                delivery: DeliveryState::NotStarted,
            },
        );
        store_c
            .save_ledger(&seeded_c, error_code::PREPARE_FAILED)
            .unwrap();

        let vmpal_c = StatefulVmpal::new(
            vec![("nick-vm", "stopped")],
            build_unsigned_ios_zip("0.1.0", "146", 2),
        );
        let prep_c = run_with_controls(
            &host,
            &state_c,
            &FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("145".into()),
                ..ToolFaults::default()
            }),
            &vmpal_c,
            &serde_json::to_value(PolarOrder::Prepare {
                release_id,
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 602,
                ci_run_attempt: 1,
            })
            .unwrap(),
            &RunControls::default(),
        )
        .expect("reconcile of absent pre-clone ownership must succeed");
        let PolarReceipt::Prepared { build_number, .. } =
            serde_json::from_value::<PolarReceipt>(prep_c).unwrap()
        else {
            panic!("expected Prepared");
        };
        assert_eq!(build_number, "146");
        assert_eq!(
            vmpal_c.deleted_names(),
            vec![canonical_polar_clone_name(SAMPLE_COMMIT, 146, 2)],
            "must NOT issue delete for already-absent phantom clone"
        );
    }

    #[test]
    fn never_deletes_unowned_prefix_template_or_unrelated_vms_and_honors_active_owner_and_ambiguity()
     {
        let _serial = serial_guard();
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();
        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();
        let prep_order = PolarOrder::Prepare {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 700,
            ci_run_attempt: 1,
        };
        let prep_params = serde_json::to_value(&prep_order).unwrap();

        // 1. Unowned running `orbit-polar-*` VM with NO ownership record -> `polar.busy`, ZERO deletes.
        let vmpal_unowned_running = StatefulVmpal::new(
            vec![
                ("nick-vm", "stopped"),
                ("orbit-polar-stranger-145-s1", "running"),
            ],
            Vec::new(),
        );
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &vmpal_unowned_running,
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("unowned running Polar VM must fail closed with polar.busy");
        assert_eq!(err.code(), error_code::BUSY);
        assert!(
            vmpal_unowned_running.deleted_names().is_empty(),
            "must NEVER delete an unowned VM by name prefix"
        );

        // 2. Unowned stopped VM occupying the exact target clone name -> refuse, ZERO deletes.
        let target_name = canonical_polar_clone_name(SAMPLE_COMMIT, 145, 2);
        let vmpal_unowned_exact = StatefulVmpal::new(
            vec![("nick-vm", "stopped"), (&target_name, "stopped")],
            Vec::new(),
        );
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &vmpal_unowned_exact,
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("unowned VM occupying target clone name must be refused");
        assert_eq!(err.code(), error_code::PREPARE_FAILED);
        assert!(
            vmpal_unowned_exact.deleted_names().is_empty(),
            "must NEVER delete an unowned VM even on exact name collision"
        );

        // 3. Tampered ownership record pointing at template `nick-vm` or unrelated `orbit-task-9`
        //    -> refuse before touching VMPal, ZERO deletes.
        let store = PolarStore::open(&state_dir).unwrap();
        for (bad_name, bad_template) in [
            ("nick-vm", "nick-vm"),
            ("orbit-task-9", "nick-vm"),
            (
                &canonical_polar_clone_name(SAMPLE_COMMIT, 145, 1),
                "other-template",
            ),
        ] {
            let mut ledger = store.load_ledger(error_code::PREPARE_FAILED).unwrap();
            ledger.active_clone = Some(OwnedCloneRecord {
                clone_name: bad_name.into(),
                template_vm: bad_template.into(),
                release_id: release_id.clone(),
                source_commit: SAMPLE_COMMIT.into(),
                build_number: 145,
                prepare_step: 1,
                phase: CloneLifecyclePhase::Running,
                owner_pid: 1234,
                recorded_at: Utc::now(),
            });
            store
                .save_ledger(&ledger, error_code::PREPARE_FAILED)
                .unwrap();

            let vmpal_tampered = StatefulVmpal::new(
                vec![("nick-vm", "stopped"), ("orbit-task-9", "running")],
                Vec::new(),
            );
            let err = run_with_controls(
                &host,
                &state_dir,
                &FakePolarTools::new(ToolFaults::default()),
                &vmpal_tampered,
                &prep_params,
                &RunControls::default(),
            )
            .expect_err("invalid ownership record must fail closed");
            assert_eq!(err.code(), error_code::PREPARE_FAILED);
            assert!(
                vmpal_tampered.commands.borrow().is_empty(),
                "tampered ownership record must fail before any VMPal command"
            );
        }

        // 4. Cross-process active owner holding `owner.lock` -> `polar.busy`, ZERO VMPal calls.
        let mut ledger = store.load_ledger(error_code::PREPARE_FAILED).unwrap();
        let active_name = canonical_polar_clone_name(SAMPLE_COMMIT, 145, 1);
        ledger.active_clone = Some(OwnedCloneRecord {
            clone_name: active_name.clone(),
            template_vm: POLAR_TEMPLATE_VM.into(),
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            build_number: 145,
            prepare_step: 1,
            phase: CloneLifecyclePhase::Running,
            owner_pid: std::process::id(),
            recorded_at: Utc::now(),
        });
        store
            .save_ledger(&ledger, error_code::PREPARE_FAILED)
            .unwrap();
        let held_owner_lock = store.try_acquire_owner_lock().unwrap();
        let vmpal_active = StatefulVmpal::new(
            vec![("nick-vm", "stopped"), (&active_name, "running")],
            Vec::new(),
        );
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &vmpal_active,
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("active cross-process owner lock must return polar.busy");
        assert_eq!(err.code(), error_code::BUSY);
        assert!(
            vmpal_active.commands.borrow().is_empty(),
            "must NEVER inspect or reconcile VMs while another active owner holds owner.lock"
        );
        drop(held_owner_lock);

        // 5a. `vmpal clone` failure rolls back and clears `active_clone` without deadlocking.
        let mut ledger = store.load_ledger(error_code::PREPARE_FAILED).unwrap();
        ledger.active_clone = None;
        store
            .save_ledger(&ledger, error_code::PREPARE_FAILED)
            .unwrap();
        let mut vmpal_clone_fail = StatefulVmpal::new(vec![("nick-vm", "stopped")], Vec::new());
        vmpal_clone_fail.fail_clone = true;
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &vmpal_clone_fail,
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("failed vmpal clone must return polar.prepare_failed");
        assert_eq!(err.code(), error_code::PREPARE_FAILED);
        assert_eq!(
            store
                .load_ledger(error_code::PREPARE_FAILED)
                .unwrap()
                .active_clone,
            None,
            "failed clone rollback must clear active_clone when VM is absent"
        );

        // 5b. `vmpal start` VM-limit failure cleans up the created clone atomically without
        //     deadlocking on `vmpal::exclusive_lock()` and clears `active_clone`.
        let mut vmpal_start_fail = StatefulVmpal::new(vec![("nick-vm", "stopped")], Vec::new());
        vmpal_start_fail.fail_start_vm_limit = true;
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &vmpal_start_fail,
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("VM limit during start must fail with polar.unavailable");
        assert_eq!(err.code(), error_code::UNAVAILABLE);
        assert_eq!(
            vmpal_start_fail.vm_names(),
            vec![("nick-vm".into(), "stopped".into())],
            "failed start must roll back its clone without deadlocking"
        );
        assert_eq!(
            store
                .load_ledger(error_code::PREPARE_FAILED)
                .unwrap()
                .active_clone,
            None,
            "failed start rollback must clear active_clone after deletion"
        );

        // 6. Delivery ambiguity guard: `prepare` must refuse to overwrite `DeliveryState::InProgress`.
        let mut ledger = store.load_ledger(error_code::PREPARE_FAILED).unwrap();
        ledger.releases.get_mut(&release_id).unwrap().delivery = DeliveryState::InProgress {
            started_at: Utc::now(),
            build_number: 145,
            unsigned_sha256: "a".repeat(64),
            evidence_sha256: "b".repeat(64),
        };
        store
            .save_ledger(&ledger, error_code::PREPARE_FAILED)
            .unwrap();
        let vmpal_ambiguous = StatefulVmpal::new(vec![("nick-vm", "stopped")], Vec::new());
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults::default()),
            &vmpal_ambiguous,
            &prep_params,
            &RunControls::default(),
        )
        .expect_err("prepare must refuse to overwrite DeliveryState::InProgress");
        assert_eq!(err.code(), error_code::DELIVER_FAILED);
        assert!(matches!(
            store
                .load_ledger(error_code::PREPARE_FAILED)
                .unwrap()
                .releases[&release_id]
                .delivery,
            DeliveryState::InProgress { .. }
        ));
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

        // Duplicate the underlying descriptor onto the SAME kernel open file description,
        // deterministically modeling a concurrent thread's `fork()` prior to `O_CLOEXEC`
        // closing the descriptor at `execve()`.
        let inherited_dup = guard1.file.try_clone().expect("dup owner lock fd");

        // True contention while `guard1` is held must still fail closed with `polar.busy`.
        let err = store
            .try_acquire_owner_lock()
            .err()
            .expect("concurrent acquire while guard1 is held must fail");
        assert_eq!(err.code(), error_code::BUSY);

        // Dropping `guard1` must explicitly release `flock` (`LOCK_UN`) so an immediate fresh
        // acquire succeeds even while `inherited_dup` is still open.
        drop(guard1);
        let guard2 = store
            .try_acquire_owner_lock()
            .expect("fresh owner lock must succeed after guard1 drop even with duplicate fd open");

        // True contention while `guard2` is held must fail closed with `polar.busy`.
        let err = store
            .try_acquire_owner_lock()
            .err()
            .expect("concurrent acquire while guard2 is held must fail");
        assert_eq!(err.code(), error_code::BUSY);

        // Closing the stale duplicate descriptor from the earlier open file description must NOT
        // weaken or release `guard2`'s distinct lock.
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
        let unsigned_zip = build_unsigned_ios_zip("0.1.0", "145", 2);
        let prep_tools = FakePolarTools::new(ToolFaults {
            polar_installed_build: Some("144".into()),
            ..ToolFaults::default()
        });
        let prep_vmpal = FakeVmpal::with_stopped_nick_vm(unsigned_zip);
        let prep_order = PolarOrder::Prepare {
            release_id: release_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 801,
            ci_run_attempt: 1,
        };
        let prep_val = run_with_controls(
            &host,
            &state_dir,
            &prep_tools,
            &prep_vmpal,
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
                    "designkit_commit": APPROVED_DESIGNKIT_COMMIT,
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
            &first_deliver_tools,
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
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

        // 3. Replaying deliver repeatedly must stay truthful (`skipped_equal`, no signed digest),
        //    pass `PolarReceipt::validate_against`, and perform zero signing/install/launch/claim
        //    or build allocation.
        for replay_attempt in 1..=2 {
            let replay_tools = FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("145".into()),
                ..ToolFaults::default()
            });
            let replay_vmpal = FakeVmpal::with_stopped_nick_vm(Vec::new());
            let replay_val = run_with_controls(
                &host,
                &state_dir,
                &replay_tools,
                &replay_vmpal,
                &deliver_params,
                &RunControls::default(),
            )
            .unwrap_or_else(|err| panic!("skipped_equal replay #{replay_attempt} failed: {err}"));
            let replay_receipt: PolarReceipt = serde_json::from_value(replay_val).unwrap();
            replay_receipt
                .validate_against(&deliver_order)
                .unwrap_or_else(|err| {
                    panic!(
                        "skipped_equal replay #{replay_attempt} receipt rejected by proto: {err}"
                    )
                });
            assert_eq!(
                replay_receipt, first_receipt,
                "replay #{replay_attempt} must preserve exact skipped_equal receipt"
            );
            assert!(
                !replay_tools.calls.borrow().iter().any(|argv| {
                    argv.iter().any(|a| {
                        matches!(
                            a.as_str(),
                            PYTHON3_PATH | MKDIR_PATH | CP_PATH | CHMOD_PATH | GIT_PATH
                        )
                    })
                }),
                "replay #{replay_attempt} must not stage files or invoke ios_release.py"
            );
            assert!(
                replay_vmpal.commands.borrow().is_empty(),
                "replay #{replay_attempt} must not touch VMPal"
            );
            assert_eq!(
                store.load_ledger(error_code::DELIVER_FAILED).unwrap(),
                ledger_after_first,
                "replay #{replay_attempt} must not mutate ledger or allocate builds"
            );
        }

        // 4. Completed `skipped_equal` release still blocks `prepare` from overwriting or burning a build.
        let reprep_vmpal = FakeVmpal::with_stopped_nick_vm(Vec::new());
        let err = run_with_controls(
            &host,
            &state_dir,
            &FakePolarTools::new(ToolFaults {
                polar_installed_build: Some("145".into()),
                ..ToolFaults::default()
            }),
            &reprep_vmpal,
            &serde_json::to_value(&prep_order).unwrap(),
            &RunControls::default(),
        )
        .expect_err("prepare must refuse to overwrite completed skipped_equal release");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(
            store
                .load_ledger(error_code::DELIVER_FAILED)
                .unwrap()
                .high_water_build,
            145
        );

        // 5. Fail closed on inconsistent completed ledger records (signed digest invariants).
        for (bad_status, bad_signed, label) in [
            (
                DeliveryStatus::SkippedEqual,
                Some(SAMPLE_SIGNED_SHA.to_owned()),
                "skipped_equal with signed_sha256",
            ),
            (
                DeliveryStatus::Installed,
                None,
                "installed without signed_sha256",
            ),
            (
                DeliveryStatus::AlreadyInstalled,
                None,
                "already_installed without signed_sha256",
            ),
        ] {
            let mut tampered = ledger_after_first.clone();
            tampered.releases.get_mut(&release_id).unwrap().delivery = DeliveryState::Completed {
                status: bad_status,
                marketing_version: "0.1.0".into(),
                build_number: 145,
                unsigned_sha256: unsigned_sha256.as_str().to_owned(),
                evidence_sha256: evidence_sha256.as_str().to_owned(),
                signed_sha256: bad_signed,
                completed_at: Utc::now(),
            };
            store
                .save_ledger(&tampered, error_code::DELIVER_FAILED)
                .unwrap();

            let tools = FakePolarTools::new(ToolFaults::default());
            let err = run_with_controls(
                &host,
                &state_dir,
                &tools,
                &FakeVmpal::with_stopped_nick_vm(Vec::new()),
                &deliver_params,
                &RunControls::default(),
            )
            .expect_err(&format!("must fail closed for {label}"));
            assert_eq!(err.code(), error_code::DELIVER_FAILED, "{label}");
            assert!(
                !tools
                    .calls
                    .borrow()
                    .iter()
                    .any(|argv| argv.iter().any(|a| a == PYTHON3_PATH)),
                "must not invoke ios_release.py for {label}"
            );
        }

        // 6. Unverifiable equal build on Polar under `DeliveryState::InProgress` (no matching
        //    retained artifact digest in status) must still fail closed without invoking release.
        let mut ambiguous = ledger_after_first.clone();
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
            &unverifiable_tools,
            &FakeVmpal::with_stopped_nick_vm(Vec::new()),
            &deliver_params,
            &RunControls::default(),
        )
        .expect_err("unverifiable equal install under InProgress must fail closed");
        assert_eq!(err.code(), error_code::DELIVER_FAILED);
        assert!(
            !unverifiable_tools.calls.borrow().iter().any(|argv| {
                argv.iter().any(|a| a == PYTHON3_PATH) && argv.iter().any(|a| a == "release")
            }),
            "unverifiable equal install must never invoke ios_release.py release"
        );
    }

    #[test]
    fn surfaces_sanitized_structured_guest_build_error_and_falls_back_on_non_json() {
        let _serial = serial_guard();

        // 1. Pretty-printed conn-ios-guest-build-report/1 JSON with surrounding non-JSON lines.
        let report = serde_json::to_string_pretty(&json!({
            "schema": GUEST_REPORT_SCHEMA,
            "status": "failed",
            "error_code": "tool_unsafe",
            "message": "xcodegen Cellar directory is writable by group or others"
        }))
        .unwrap();
        let noisy_stdout = format!("warning: stale cache\n{report}\ntrailing diagnostic line\n");
        let err = guest_build_failure_error("orbit-polar-test-145", Some(1), &noisy_stdout);
        assert_eq!(err.code(), error_code::PREPARE_FAILED);
        assert_eq!(
            err.message(),
            "polar.prepare_failed: guest unsigned Conn.app build failed (exit Some(1)): tool_unsafe: xcodegen Cellar directory is writable by group or others"
        );

        // 2. Sanitization: strips control chars, redacts credentials, and bounds message length.
        let long_tail = "é".repeat(200);
        let secret_report = json!({
            "schema": GUEST_REPORT_SCHEMA,
            "status": "failed",
            "error_code": "tests_failed\n\t",
            "message": format!(
                "xcodebuild\r\n\x00failed with Bearer supersecrettoken1234 and ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345 {long_tail}"
            )
        })
        .to_string();
        let (code, msg) = extract_guest_build_error(&secret_report).expect("must extract error");
        assert_eq!(code, "tests_failed");
        assert!(
            !msg.chars().any(char::is_control),
            "message must not contain control chars: {msg:?}"
        );
        assert!(
            !msg.contains("supersecrettoken1234"),
            "Bearer token must be redacted: {msg}"
        );
        assert!(
            !msg.contains("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345"),
            "GitHub token must be redacted: {msg}"
        );
        assert!(msg.contains("Bearer [REDACTED]"), "{msg}");
        assert!(
            msg.len() <= MAX_GUEST_ERROR_MESSAGE_BYTES,
            "message length {} exceeded cap {}",
            msg.len(),
            MAX_GUEST_ERROR_MESSAGE_BYTES
        );
        assert!(
            msg.ends_with("..."),
            "truncated message should end with ...: {msg}"
        );

        // 3. Fallback when stdout is empty, non-JSON, or wrong schema/status.
        for bad_stdout in [
            "",
            "plain text failure without json\n",
            r#"{"schema":"other/1","status":"failed","error_code":"x","message":"y"}"#,
            r#"{"schema":"conn-ios-guest-build-report/1","status":"ok","error_code":"x","message":"y"}"#,
        ] {
            let fallback = guest_build_failure_error("orbit-polar-test-145", Some(1), bad_stdout);
            assert_eq!(fallback.code(), error_code::PREPARE_FAILED);
            assert_eq!(
                fallback.message(),
                "polar.prepare_failed: guest unsigned Conn.app build failed (exit Some(1))"
            );
        }

        // 4. End-to-end prepare surfaces structured error in ActionError and still deletes clone.
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();
        let host = nick_root_host(home_dir);
        let release_id = release_id_for_commit(SAMPLE_COMMIT).unwrap();
        let params = serde_json::to_value(PolarOrder::Prepare {
            release_id,
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 301,
            ci_run_attempt: 1,
        })
        .unwrap();
        let tools = FakePolarTools::new(ToolFaults::default());
        let mut vmpal_fail = FakeVmpal::with_stopped_nick_vm(Vec::new());
        vmpal_fail.fail_exec = true;
        vmpal_fail.fail_exec_stdout = Some(format!(
            "preface\n{}",
            serde_json::to_string_pretty(&json!({
                "schema": GUEST_REPORT_SCHEMA,
                "status": "failed",
                "error_code": "simulator_create_failed",
                "message": "xcrun simctl create failed\nfor Bearer supersecrettoken1234"
            }))
            .unwrap()
        ));
        let err = run_with_controls(
            &host,
            &state_dir,
            &tools,
            &vmpal_fail,
            &params,
            &RunControls::default(),
        )
        .expect_err("structured guest build failure must fail prepare");
        assert_eq!(err.code(), error_code::PREPARE_FAILED);
        assert!(
            err.message().contains(
                "simulator_create_failed: xcrun simctl create failed for Bearer [REDACTED]"
            ),
            "unexpected error message: {}",
            err.message()
        );
        assert!(!err.message().contains("supersecrettoken1234"));
        assert!(
            vmpal_fail
                .commands
                .borrow()
                .iter()
                .any(|c| matches!(c, VmpalCommand::Delete { .. })),
            "disposable clone must still be deleted on structured guest build failure"
        );
    }
}
