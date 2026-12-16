//! Borrowed assignment types, slot identities, receipt semantics, and errors for native macOS
//! GitHub Actions Scale Set execution.
//!
//! This module intentionally defines **no wire `Serialize`/`Deserialize` request or response
//! types** and **no Incus container/image identity**. The central integration layer owns shared
//! `orbit_proto` wire contracts and constructs [`JobAssignment`] by borrowing the common
//! platform-neutral fields (`order_id`, `run_id`, `runner_name`, protected JIT config, and
//! timeouts).

use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
pub use orbit_proto::rpc::CancelOrderReply;
pub use orbit_proto::scaleset::{
    CleanupAttestation, CleanupDisposition, CommonAssignment, CommonCleanupEvidence,
    CommonRunResult, DEFAULT_CLEANUP_TIMEOUT_SECONDS, DEFAULT_JOB_TIMEOUT_SECONDS,
    JIT_CONFIG_ENV_VAR, JobTimeouts, MAX_CLEANUP_TIMEOUT_SECONDS, MAX_JIT_CONFIG_BYTES,
    MAX_JOB_TIMEOUT_SECONDS, MAX_OUTPUT_TAIL_BYTES, MIN_CLEANUP_TIMEOUT_SECONDS,
    MIN_JOB_TIMEOUT_SECONDS, MacosCleanupEvidence, MacosRunRequest, MacosRunResult,
    ProtectedJitConfig, RunAssignment, RunOutcome, RunTarget, TARGET_MISMATCH_CODE, TimeoutBounds,
    valid_jit_config, valid_run_id, valid_runner_name,
};
use orbit_proto::{ActionError, is_order_id, rpc};

/// Fixed host-wide native macOS Scale Set slot count across all projects, irrespective of VM count.
pub const HOST_SLOT_COUNT: usize = 2;

/// Required dedicated unprivileged macOS runner account name (no additional accounts are created).
pub const RUNNER_USER: &str = "ci-runner";

/// Required dedicated unprivileged macOS runner account UID.
pub const RUNNER_UID: u32 = 503;

/// Reference protected root-owned macOS bootstrap script contract.
///
/// The root controller stages a private per-job copy of the pinned root-owned runner bundle into
/// `ORBIT_CI_RUNNER_DIR` (`<jobs_root>/<slot>/<run_id>/runner`) with absolute executable
/// `ORBIT_CI_RUNNER_EXEC` (`<runner>/run.sh`). The controller never places the JIT config in
/// `argv`, initial bootstrap `envp`, or any file on disk; instead it writes the single-line JIT
/// config over an anonymous stdin pipe to this entrypoint, which reads stdin, exports
/// [`JIT_CONFIG_ENV_VAR`], closes stdin, changes into the private staged runner directory, and
/// `exec`s the absolute staged runner executable.
///
/// # Secret Exposure Limits
///
/// Because GitHub Actions Runner 2.339.0 reads `ACTIONS_RUNNER_INPUT_JITCONFIG` from the process
/// environment, exporting it before `exec "$runner_exec"` places the token in the environment of
/// `run.sh` and any non-`exec` wrapper shell processes (such as `run-helper.sh`) for their entire
/// lifetime—not merely until `Runner.Listener` unsets its own in-process variable (and the
/// initial exec environment block may also retain it). Because both host-wide slots run under the
/// same UID (`ci-runner`, UID 503), concurrent jobs and any other same-UID 503 processes share an
/// OS security boundary and can observe wrapper/runner environments throughout their lifetime.
pub const MACOS_BOOTSTRAP_CONTRACT: &str = r#"#!/bin/sh
set -eu
umask 077
runner_dir="${ORBIT_CI_RUNNER_DIR:?missing ORBIT_CI_RUNNER_DIR}"
runner_exec="${ORBIT_CI_RUNNER_EXEC:?missing ORBIT_CI_RUNNER_EXEC}"
case "$runner_dir" in
    /*) ;;
    *)
        echo "orbit-ci-macos-bootstrap: ORBIT_CI_RUNNER_DIR must be absolute" >&2
        exit 66
        ;;
esac
case "$runner_exec" in
    "$runner_dir"/*) ;;
    *)
        echo "orbit-ci-macos-bootstrap: runner executable outside staged runner dir" >&2
        exit 66
        ;;
esac
if [ ! -f "$runner_exec" ] || [ ! -x "$runner_exec" ]; then
    echo "orbit-ci-macos-bootstrap: staged runner executable missing or not executable" >&2
    exit 65
fi
IFS= read -r jit_config || [ -n "${jit_config:-}" ]
if [ -z "${jit_config:-}" ]; then
    echo "orbit-ci-macos-bootstrap: missing jit config" >&2
    exit 64
fi
export ACTIONS_RUNNER_INPUT_JITCONFIG="$jit_config"
unset jit_config
cd "$runner_dir"
exec "$runner_exec" </dev/null
"#;

/// One of the two fixed host-wide native macOS Scale Set slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotId {
    /// First host-wide slot (`slot-0`).
    Slot0,
    /// Second host-wide slot (`slot-1`).
    Slot1,
}

impl SlotId {
    /// Both fixed host-wide slots in canonical order.
    pub const ALL: [Self; HOST_SLOT_COUNT] = [Self::Slot0, Self::Slot1];

    /// Zero-based slot index (`0` or `1`).
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Slot0 => 0,
            Self::Slot1 => 1,
        }
    }

    /// Stable filesystem label (`slot-0` or `slot-1`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Slot0 => "slot-0",
            Self::Slot1 => "slot-1",
        }
    }
}

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Borrowed common assignment subset consumed by the native macOS Scale Set executor.
///
/// Central integration constructs this from [`CommonAssignment`] borrowed from
/// [`orbit_proto::scaleset::RunAssignment`] without duplicating wire types or inventing Incus
/// container/image identity.
#[derive(Debug, Clone, Copy)]
pub struct JobAssignment<'a> {
    /// JetStream order identifier used as the cancellation key and replay-fence key.
    pub order_id: &'a str,
    /// Unique identifier for this CI run (`1..=64` ASCII `[A-Za-z0-9_-]`, starting alphanumeric).
    pub run_id: &'a str,
    /// Ephemeral GitHub Actions runner name (`1..=63` ASCII `[A-Za-z0-9_.-]`, starting alphanumeric).
    pub runner_name: &'a str,
    /// Protected one-use GitHub Actions encoded JIT configuration.
    pub jit_config: ProtectedJitConfig<'a>,
    /// Execution and verified-cleanup timeout budgets.
    pub timeouts: JobTimeouts,
}

impl<'a> JobAssignment<'a> {
    /// Builds a [`JobAssignment`] by combining the JetStream `order_id` with a borrowed
    /// platform-neutral [`CommonAssignment`].
    #[must_use]
    pub const fn from_common(order_id: &'a str, common: CommonAssignment<'a>) -> Self {
        Self {
            order_id,
            run_id: common.run_id,
            runner_name: common.runner_name,
            jit_config: common.jit_config,
            timeouts: common.timeouts,
        }
    }

    /// Borrows this job's platform-neutral [`CommonAssignment`] projection.
    #[must_use]
    pub const fn common(&self) -> CommonAssignment<'a> {
        CommonAssignment {
            run_id: self.run_id,
            runner_name: self.runner_name,
            jit_config: self.jit_config,
            timeouts: self.timeouts,
        }
    }

    /// Validates every borrowed assignment field before any host probe or slot acquisition.
    ///
    /// # Errors
    ///
    /// Returns a concise validation description for the first invalid field.
    pub fn validate(&self, bounds: &TimeoutBounds) -> Result<(), &'static str> {
        if !is_order_id(self.order_id) {
            return Err("order_id must be a valid JetStream order identifier");
        }
        self.common().validate(bounds)
    }
}

/// Secret-free execution outcome for one native macOS Scale Set job.
///
/// Mirrors the common receipt semantics (`exit_code` + `cleanup_verified` + bounded redacted
/// `output_tail`) so central integration can build the shared wire receipt directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOutcome {
    /// Host-wide slot that executed the job (already verified clean and released).
    pub slot: SlotId,
    /// Exit code of the unprivileged runner process (`0` on normal completion).
    pub exit_code: i64,
    /// Always `true` on `Ok(JobOutcome)`: a slot is never released until process-group, pipe, and
    /// directory absence are verified.
    pub cleanup_verified: bool,
    /// Bounded, secret-redacted tail of runner stdout and stderr diagnostics.
    pub output_tail: String,
}

impl JobOutcome {
    /// Converts this local slot execution outcome into the shared wire [`MacosRunResult`].
    #[must_use]
    pub fn into_macos_result(self, run_id: &str, runner_name: &str) -> MacosRunResult {
        MacosRunResult {
            run_id: run_id.to_owned(),
            runner_name: runner_name.to_owned(),
            slot: self.slot.label().to_owned(),
            exit_code: self.exit_code,
            cleanup_verified: self.cleanup_verified,
            output_tail: self.output_tail,
        }
    }
}

/// Read-only view of one host-wide slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotStatus {
    /// Slot is clean, verified empty, and ready for the next assignment.
    Free,
    /// Slot is currently initializing or running a job.
    Active {
        order_id: String,
        run_id: String,
        runner_name: String,
        pgid: Option<i32>,
        started_at: DateTime<Utc>,
    },
    /// Slot had uncertain teardown, escaped-pipe, or crash state and is durably quarantined until
    /// positive absence verification clears it.
    Quarantined {
        order_id: Option<String>,
        run_id: Option<String>,
        pgid: Option<i32>,
        job_dir: Option<PathBuf>,
        reason: String,
        quarantined_at: DateTime<Utc>,
    },
}

/// Point-in-time snapshot of both fixed host-wide slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSlotSnapshot {
    pub slots: [(SlotId, SlotStatus); HOST_SLOT_COUNT],
}

impl HostSlotSnapshot {
    /// Number of currently free slots (`0..=2`).
    #[must_use]
    pub fn free_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|(_, status)| matches!(status, SlotStatus::Free))
            .count()
    }

    /// Number of currently active slots (`0..=2`).
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|(_, status)| matches!(status, SlotStatus::Active { .. }))
            .count()
    }

    /// Number of durably quarantined slots (`0..=2`).
    #[must_use]
    pub fn quarantined_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|(_, status)| matches!(status, SlotStatus::Quarantined { .. }))
            .count()
    }

    /// Looks up the status of `slot`.
    #[must_use]
    pub fn get(&self, slot: SlotId) -> &SlotStatus {
        &self.slots[slot.index()].1
    }

    /// Returns distinct human-readable diagnostics for every currently quarantined slot.
    #[must_use]
    pub fn quarantine_diagnostics(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (slot, status) in &self.slots {
            if let SlotStatus::Quarantined {
                order_id,
                run_id,
                pgid,
                job_dir,
                reason,
                quarantined_at,
            } = status
            {
                let mut parts = vec![format!("{slot}: {reason}")];
                if let Some(run_id) = run_id {
                    parts.push(format!("run_id={run_id}"));
                }
                if let Some(order_id) = order_id {
                    parts.push(format!("order_id={order_id}"));
                }
                if let Some(pgid) = pgid {
                    parts.push(format!("pgid={pgid}"));
                }
                if let Some(job_dir) = job_dir {
                    parts.push(format!("job_dir={}", job_dir.display()));
                }
                parts.push(format!("quarantined_at={}", quarantined_at.to_rfc3339()));
                out.push(parts.join(", "));
            }
        }
        out
    }
}

/// Action taken for one slot during [`super::runtime::NativeRunner::recover_on_startup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotRecoveryOutcome {
    /// Slot had no durable record and remains free.
    Clean,
    /// Slot was already quarantined before restart and remains quarantined because positive
    /// absence or directory cleanup could not be verified.
    RemainedQuarantined { reason: String },
    /// Slot had an active record whose leftover process group and directory were safely verified
    /// absent and removed; slot is now free.
    RecoveredToFree { run_id: String },
    /// Slot was previously quarantined (or had an interrupted `Starting`/corrupt record) and was
    /// cleared to free after positively verifying process absence and removing/confirming empty
    /// slot directories without signalling unrelated processes.
    ClearedQuarantine { run_id: Option<String> },
    /// Slot had uncertain startup/process/cleanup/corrupt state and was durably quarantined.
    Quarantined { reason: String },
}

/// Summary of startup reconciliation across both fixed host-wide slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupRecoveryReport {
    pub slots: [(SlotId, SlotRecoveryOutcome); HOST_SLOT_COUNT],
}

/// Separate per-job directories created under `<jobs_root>/<slot>/<run_id>` (mode `0700`).
///
/// These directories prevent workspace/temp/cache/diagnostic collisions between jobs; they do not
/// provide OS security isolation between concurrent jobs running under the same UID 503 account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobDirs {
    pub root: PathBuf,
    pub work: PathBuf,
    pub home: PathBuf,
    pub tmp: PathBuf,
    pub cache: PathBuf,
    /// Private per-job staged copy of the pinned root-owned runner bundle (`runner/run.sh`).
    pub runner: PathBuf,
}

/// Typed failure returned by native macOS Scale Set execution, cancellation, or recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScalesetError {
    /// Borrowed assignment failed syntactic or timeout validation.
    InvalidInput(String),
    /// Native macOS runner execution is disabled by default or by configuration.
    Disabled,
    /// Host is not explicitly marked trusted for native execution.
    UntrustedHost,
    /// Host node name is not explicitly permitted for native macOS execution (`nick` only).
    UntrustedNode(String),
    /// Production macOS Runner 2.339.0 bootstrap or pinned runner bundle integrity check failed.
    UnsupportedProductionBootstrap(String),
    /// Canonical host-wide exclusive lock is already held by another controller instance or cannot
    /// be acquired safely.
    HostLockContended(String),
    /// One-time startup recovery was already executed or jobs have already been admitted.
    RecoveryRefused(String),
    /// Host OS is not macOS.
    UnsupportedOs(String),
    /// Host architecture is not Apple Silicon ARM64.
    UnsupportedArch(String),
    /// Host is not headless (interactive console session active or console state unreadable).
    NotHeadless(String),
    /// Dedicated `ci-runner` UID 503 account or root controller check failed.
    InvalidRunnerAccount(String),
    /// Personal home directory is accessible under `ci-runner`'s actual reduced execution identity
    /// or effective isolation could not be verified safely.
    PersonalHomeNotIsolated(String),
    /// Configured runner entrypoint, runner source bundle, or jobs path failed trust verification.
    UntrustedRunnerInstall(String),
    /// Both host-wide slots are occupied with at least one active job; next job waits upstream.
    SlotsFull { active: usize, quarantined: usize },
    /// All host-wide slots remain durably quarantined even after pre-admission positive-absence
    /// verification; carries distinct per-slot diagnostics and safe operator recovery guidance.
    SlotsQuarantined { quarantined: usize, detail: String },
    /// The order or run ID is already active or was already started previously (at-most-once).
    ReplayRefused { code: &'static str, detail: String },
    /// Order was cancelled before or during execution.
    Cancelled {
        cleanup_verified: bool,
        disposition: Option<CleanupDisposition>,
        quarantined_slot: Option<SlotId>,
        detail: String,
    },
    /// Runner process exceeded its execution timeout budget.
    TimedOut {
        timeout: Duration,
        cleanup_verified: bool,
        quarantined_slot: Option<SlotId>,
        cleanup_detail: Option<String>,
        output_tail: String,
    },
    /// Runner process failed to start (e.g. spawn error or directory/staging preparation failure).
    StartupFailed {
        cleanup_verified: bool,
        quarantined_slot: Option<SlotId>,
        detail: String,
    },
    /// Runner process failed unexpectedly while running or being waited on.
    ExecutionFailed {
        cleanup_verified: bool,
        quarantined_slot: Option<SlotId>,
        detail: String,
    },
    /// Runner finished, but process-group, open-pipe, or directory absence could not be verified;
    /// slot is durably quarantined.
    CleanupUnverified {
        slot: SlotId,
        exit_code: Option<i64>,
        detail: String,
    },
    /// Durable state or host probe failed unexpectedly.
    StateError(String),
}

impl ScalesetError {
    /// Machine-readable Orbit error code (`ci.*` or `operation.cancelled`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "ci.scaleset_input_invalid",
            Self::Disabled => "ci.macos_native_disabled",
            Self::UntrustedHost | Self::UntrustedNode(_) => "ci.macos_untrusted_host",
            Self::UnsupportedProductionBootstrap(_) => "ci.macos_bootstrap_unsupported",
            Self::HostLockContended(_) => "ci.scaleset_lock_held",
            Self::RecoveryRefused(_) => "ci.scaleset_recovery_refused",
            Self::UnsupportedOs(_) => "ci.macos_unsupported_host",
            Self::UnsupportedArch(_) => "ci.macos_unsupported_arch",
            Self::NotHeadless(_) => "ci.macos_not_headless",
            Self::InvalidRunnerAccount(_) => "ci.macos_runner_account_invalid",
            Self::PersonalHomeNotIsolated(_) => "ci.macos_personal_home_not_isolated",
            Self::UntrustedRunnerInstall(_) => "ci.macos_runner_install_untrusted",
            Self::SlotsFull { .. } => "ci.slots_exhausted",
            Self::SlotsQuarantined { .. } => "ci.scaleset_quarantined",
            Self::ReplayRefused { code, .. } => code,
            Self::Cancelled {
                quarantined_slot: None,
                ..
            } => rpc::CANCELLED,
            Self::Cancelled {
                quarantined_slot: Some(_),
                ..
            } => "ci.runner_cleanup_unverified",
            Self::TimedOut {
                cleanup_verified: true,
                ..
            } => "ci.runner_timeout",
            Self::TimedOut {
                cleanup_verified: false,
                ..
            } => "ci.runner_cleanup_unverified",
            Self::StartupFailed {
                cleanup_verified: true,
                ..
            } => "ci.runner_start_failed",
            Self::StartupFailed {
                cleanup_verified: false,
                ..
            } => "ci.runner_cleanup_unverified",
            Self::ExecutionFailed {
                cleanup_verified: true,
                ..
            } => "ci.runner_exec_failed",
            Self::ExecutionFailed {
                cleanup_verified: false,
                ..
            } => "ci.runner_cleanup_unverified",
            Self::CleanupUnverified { .. } => "ci.runner_cleanup_unverified",
            Self::StateError(_) => "ci.scaleset_state_failed",
        }
    }

    /// Whether this error itself carries positive verified-cleanup evidence.
    ///
    /// Returns `true` only when [`Self::cleanup_disposition`] is `Some(_)`. Pre-admission
    /// refusals (`Disabled`, `UntrustedHost`, `NotHeadless`, `SlotsFull`, etc.) do not carry
    /// durable absence proof inside the error variant alone and return `false` here; callers must
    /// rely on runtime evidence-based attestation rather than error variants.
    #[must_use]
    pub const fn cleanup_verified(&self) -> bool {
        self.cleanup_disposition().is_some()
    }

    /// Shared [`CleanupDisposition`] when this error variant itself positively established absence
    /// of all resources for this assignment during verified teardown or verified pre-start
    /// cancellation (`NotCreated` or `RemovedAndAbsent`).
    ///
    /// Never infers `NotCreated` from bare preflight, `SlotsFull`, lock, replay, or state error
    /// variants. Pre-claim `NotCreated` attestation is produced exclusively by the runtime after
    /// proving durable absence under canonical host ownership and the runtime state lock.
    #[must_use]
    pub const fn cleanup_disposition(&self) -> Option<CleanupDisposition> {
        match self {
            Self::Cancelled {
                cleanup_verified: true,
                quarantined_slot: None,
                disposition,
                ..
            } => *disposition,
            Self::TimedOut {
                cleanup_verified: true,
                ..
            }
            | Self::StartupFailed {
                cleanup_verified: true,
                ..
            }
            | Self::ExecutionFailed {
                cleanup_verified: true,
                ..
            } => Some(CleanupDisposition::RemovedAndAbsent),
            Self::InvalidInput(_)
            | Self::Disabled
            | Self::UntrustedHost
            | Self::UntrustedNode(_)
            | Self::UnsupportedProductionBootstrap(_)
            | Self::HostLockContended(_)
            | Self::RecoveryRefused(_)
            | Self::UnsupportedOs(_)
            | Self::UnsupportedArch(_)
            | Self::NotHeadless(_)
            | Self::InvalidRunnerAccount(_)
            | Self::PersonalHomeNotIsolated(_)
            | Self::UntrustedRunnerInstall(_)
            | Self::SlotsFull { .. }
            | Self::SlotsQuarantined { .. }
            | Self::ReplayRefused { .. }
            | Self::StateError(_)
            | Self::CleanupUnverified { .. }
            | Self::Cancelled { .. }
            | Self::TimedOut {
                cleanup_verified: false,
                ..
            }
            | Self::StartupFailed {
                cleanup_verified: false,
                ..
            }
            | Self::ExecutionFailed {
                cleanup_verified: false,
                ..
            } => None,
        }
    }

    /// Slot that was durably quarantined as a result of this failure, if any.
    #[must_use]
    pub const fn quarantined_slot(&self) -> Option<SlotId> {
        match self {
            Self::Cancelled {
                quarantined_slot, ..
            }
            | Self::TimedOut {
                quarantined_slot, ..
            }
            | Self::StartupFailed {
                quarantined_slot, ..
            }
            | Self::ExecutionFailed {
                quarantined_slot, ..
            } => *quarantined_slot,
            Self::CleanupUnverified { slot, .. } => Some(*slot),
            _ => None,
        }
    }

    /// Converts this typed error into an Orbit [`ActionError`].
    #[must_use]
    pub fn into_action_error(self) -> ActionError {
        if matches!(
            self,
            Self::Cancelled {
                quarantined_slot: None,
                ..
            }
        ) {
            return rpc::cancelled();
        }
        let code = self.code();
        ActionError::coded(code, self)
    }
}

impl From<ScalesetError> for ActionError {
    fn from(error: ScalesetError) -> Self {
        error.into_action_error()
    }
}

impl fmt::Display for ScalesetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid assignment: {msg}"),
            Self::Disabled => f.write_str("native macOS CI Scale Set runner is disabled"),
            Self::UntrustedHost => {
                f.write_str("native macOS CI Scale Set runner requires a trusted host")
            }
            Self::UntrustedNode(detail) => {
                write!(
                    f,
                    "native macOS CI Scale Set runner node policy refused: {detail}"
                )
            }
            Self::UnsupportedProductionBootstrap(detail) => {
                write!(
                    f,
                    "native macOS CI runner production bootstrap unsupported: {detail}"
                )
            }
            Self::HostLockContended(detail) => {
                write!(
                    f,
                    "canonical host-wide CI runner lock unavailable: {detail}"
                )
            }
            Self::RecoveryRefused(detail) => {
                write!(f, "CI runner startup recovery refused: {detail}")
            }
            Self::UnsupportedOs(os) => {
                write!(f, "native macOS CI runner requires macOS host (found {os})")
            }
            Self::UnsupportedArch(arch) => {
                write!(
                    f,
                    "native macOS CI runner requires ARM64 host (found {arch})"
                )
            }
            Self::NotHeadless(detail) => {
                write!(
                    f,
                    "native macOS CI runner requires a headless host: {detail}"
                )
            }
            Self::InvalidRunnerAccount(detail) => {
                write!(
                    f,
                    "native macOS CI runner requires root controller and dedicated {RUNNER_USER} UID {RUNNER_UID}: {detail}"
                )
            }
            Self::PersonalHomeNotIsolated(detail) => {
                write!(
                    f,
                    "native macOS CI runner personal home isolation not enforced: {detail}"
                )
            }
            Self::UntrustedRunnerInstall(detail) => {
                write!(f, "native macOS CI runner installation untrusted: {detail}")
            }
            Self::SlotsFull {
                active,
                quarantined,
            } => write!(
                f,
                "all {HOST_SLOT_COUNT} host-wide CI runner slots are unavailable (active={active}, quarantined={quarantined}); wait upstream"
            ),
            Self::SlotsQuarantined {
                quarantined,
                detail,
            } => write!(
                f,
                "all {HOST_SLOT_COUNT} host-wide CI runner slots are quarantined (quarantined={quarantined}): {detail}"
            ),
            Self::ReplayRefused { detail, .. } => f.write_str(detail),
            Self::Cancelled {
                quarantined_slot: None,
                detail,
                ..
            } => write!(f, "CI runner order cancelled ({detail})"),
            Self::Cancelled {
                quarantined_slot: Some(slot),
                detail,
                ..
            } => write!(
                f,
                "CI runner order cancelled but cleanup was not verified (slot={slot:?}): {detail}"
            ),
            Self::TimedOut {
                timeout,
                cleanup_verified: true,
                ..
            } => write!(
                f,
                "CI runner exceeded its {}ms execution budget",
                timeout.as_millis()
            ),
            Self::TimedOut {
                timeout,
                cleanup_verified: false,
                quarantined_slot,
                cleanup_detail,
                ..
            } => match cleanup_detail {
                Some(detail) => write!(
                    f,
                    "CI runner exceeded its {}ms execution budget and cleanup was not verified (slot={quarantined_slot:?}): {detail}",
                    timeout.as_millis()
                ),
                None => write!(
                    f,
                    "CI runner exceeded its {}ms execution budget and cleanup was not verified (slot={quarantined_slot:?})",
                    timeout.as_millis()
                ),
            },
            Self::StartupFailed {
                cleanup_verified: true,
                detail,
                ..
            } => write!(f, "CI runner failed to start: {detail}"),
            Self::StartupFailed {
                cleanup_verified: false,
                quarantined_slot,
                detail,
            } => write!(
                f,
                "CI runner failed to start and cleanup was not verified (slot={quarantined_slot:?}): {detail}"
            ),
            Self::ExecutionFailed {
                cleanup_verified: true,
                detail,
                ..
            } => write!(f, "CI runner execution failed: {detail}"),
            Self::ExecutionFailed {
                cleanup_verified: false,
                quarantined_slot,
                detail,
            } => write!(
                f,
                "CI runner execution failed and cleanup was not verified (slot={quarantined_slot:?}): {detail}"
            ),
            Self::CleanupUnverified {
                slot,
                exit_code,
                detail,
            } => write!(
                f,
                "CI runner cleanup could not be verified for {slot} (exit_code={exit_code:?}); slot quarantined: {detail}"
            ),
            Self::StateError(detail) => write!(f, "CI runner state error: {detail}"),
        }
    }
}

impl Error for ScalesetError {}
