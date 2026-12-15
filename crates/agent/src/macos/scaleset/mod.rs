//! Native macOS Technician module for bounded opt-in GitHub Actions Scale Set execution.
//!
//! Enforces disabled-by-default admission on trusted headless Apple Silicon (`arm64`) hosts under
//! a root (`euid 0`) controller spawning jobs exclusively as the dedicated unprivileged `ci-runner`
//! (UID 503) account, with fixed two host-wide slots across all projects irrespective of VM count
//! (a third job fails immediately with `ci.slots_exhausted` so it waits upstream).
//!
//! # Security Boundaries & Limits
//!
//! - **Single unprivileged account (`ci-runner`, UID 503):** No additional accounts are created.
//!   Because both host-wide slots execute as UID 503, there is **no OS security boundary or
//!   isolation between concurrent jobs** on the same host. Per-job `work`, `home`, `tmp`, `cache`,
//!   and staged `runner` directories prevent accidental workspace/cache/diagnostic collisions only;
//!   bare-host execution is strictly restricted to trusted workloads on a dedicated trusted host.
//! - **Secret exposure limits:** The one-use JIT configuration is handed from the root controller
//!   to the bootstrap entrypoint solely over an anonymous stdin pipe (never in `argv`, initial
//!   bootstrap `envp`, Orbit logs, or durable Orbit files). However, GitHub Actions Runner 2.339.0
//!   reads `ACTIONS_RUNNER_INPUT_JITCONFIG` from the environment, so once exported by the
//!   bootstrap before `exec`ing `run.sh`, the variable remains in the environment of non-`exec`
//!   wrapper shell processes (such as `run.sh` / `run-helper.sh`) for their entire lifetime (and
//!   may remain in the process's initial exec environment block even if `Runner.Listener` unsets
//!   its own in-process variable). Because both host-wide slots execute under the same UID
//!   (`ci-runner`, UID 503), concurrent jobs and any other same-UID 503 processes on the host can
//!   observe or access these wrapper and runner environments throughout their lifetime.
//! - **Disabled / fail-closed production bootstrap:** Production macOS Runner 2.339.0 bootstrap has
//!   not been verified on Apple Silicon macOS hardware yet. Actual macOS activation has no runtime
//!   wiring AND [`SystemHost::verify_production_bootstrap`] fails closed unconditionally.
//!
//! This module owns no shared wire types, no Incus identity, and no secondary scheduler or GitHub
//! registration.

// Module is kept disabled with no runtime activation path on macOS and builds for offline tests on Linux.
#![allow(dead_code, unused_imports)]

mod host;
mod policy;
mod runtime;
mod state;
mod system;
#[cfg(test)]
mod tests;
mod types;

pub use host::{
    Host, HostLock, ProcessGroupState, ProcessSignal, RunnerProcessesState, SignalOutcome,
    SpawnSpec, SpawnedProcess,
};
pub use policy::{
    HostArch, HostOs, HostProfile, HostTrust, NativeExecution, NativeRunnerConfig, RunnerAccount,
    SessionMode,
};
pub use runtime::NativeRunner;
pub use system::{CANONICAL_HOST_LOCK_PATH, RUNNER_PATH, SystemHost};
pub use types::{
    CancelOrderReply, CleanupAttestation, CleanupDisposition, CommonAssignment,
    CommonCleanupEvidence, CommonRunResult, DEFAULT_CLEANUP_TIMEOUT_SECONDS,
    DEFAULT_JOB_TIMEOUT_SECONDS, HOST_SLOT_COUNT, HostSlotSnapshot, JIT_CONFIG_ENV_VAR,
    JobAssignment, JobDirs, JobOutcome, JobTimeouts, MACOS_BOOTSTRAP_CONTRACT,
    MAX_CLEANUP_TIMEOUT_SECONDS, MAX_JIT_CONFIG_BYTES, MAX_JOB_TIMEOUT_SECONDS,
    MAX_OUTPUT_TAIL_BYTES, MIN_CLEANUP_TIMEOUT_SECONDS, MIN_JOB_TIMEOUT_SECONDS,
    MacosCleanupEvidence, MacosRunRequest, MacosRunResult, ProtectedJitConfig, RUNNER_UID,
    RUNNER_USER, RunAssignment, RunOutcome, RunTarget, ScalesetError, SlotId, SlotRecoveryOutcome,
    SlotStatus, StartupRecoveryReport, TARGET_MISMATCH_CODE, TimeoutBounds, valid_jit_config,
    valid_run_id, valid_runner_name,
};
