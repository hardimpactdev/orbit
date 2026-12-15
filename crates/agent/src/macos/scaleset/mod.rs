//! Native macOS Technician module for bounded opt-in GitHub Actions Scale Set execution.
//!
//! Enforces disabled-by-default admission on trusted headless Apple Silicon (`arm64`) hosts under
//! the dedicated unprivileged `ci-runner` (UID 503) account, with fixed two host-wide slots across
//! all projects irrespective of VM count (a third job fails immediately with `ci.slots_exhausted`
//! so it waits upstream).
//!
//! This module owns no shared wire types, no Incus identity, and no secondary scheduler or GitHub
//! registration. Central integration constructs [`JobAssignment`] by borrowing the common wire
//! subset (`order_id`, `run_id`, `runner_name`, [`ProtectedJitConfig`], [`JobTimeouts`]), calls
//! [`NativeRunner::execute`], routes `operation.cancel` to [`NativeRunner::cancel_order`], and
//! runs [`NativeRunner::recover_on_startup`] when the macOS daemon starts.

// On Linux this module builds only for its offline tests, leaving macOS-only entry points unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod host;
mod policy;
mod runtime;
mod state;
mod system;
#[cfg(test)]
mod tests;
mod types;

pub use host::{Host, ProcessGroupState, ProcessSignal, SignalOutcome, SpawnSpec, SpawnedProcess};
pub use policy::{
    HostArch, HostOs, HostProfile, HostTrust, NativeExecution, NativeRunnerConfig, RunnerAccount,
    SessionMode,
};
pub use runtime::NativeRunner;
pub use system::{RUNNER_PATH, SystemHost};
pub use types::{
    CancelOutcome, DEFAULT_CLEANUP_TIMEOUT_SECONDS, DEFAULT_JOB_TIMEOUT_SECONDS, HOST_SLOT_COUNT,
    HostSlotSnapshot, JIT_CONFIG_ENV_VAR, JobAssignment, JobDirs, JobOutcome, JobTimeouts,
    MACOS_BOOTSTRAP_CONTRACT, MAX_CLEANUP_TIMEOUT_SECONDS, MAX_JIT_CONFIG_BYTES,
    MAX_JOB_TIMEOUT_SECONDS, MAX_OUTPUT_TAIL_BYTES, MIN_CLEANUP_TIMEOUT_SECONDS,
    MIN_JOB_TIMEOUT_SECONDS, ProtectedJitConfig, RUNNER_UID, RUNNER_USER, ScalesetError, SlotId,
    SlotRecoveryOutcome, SlotStatus, StartupRecoveryReport, TimeoutBounds, valid_jit_config,
    valid_run_id, valid_runner_name,
};
