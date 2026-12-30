//! Native macOS Orbit Agent module for bounded opt-in GitHub Actions Scale Set execution.
//!
//! Enforces disabled-by-default admission restricted to explicit opt-in on `nick` (trusted Apple
//! Silicon `arm64` host under a root `euid 0` controller spawning jobs exclusively as the
//! dedicated unprivileged headless `ci-runner` UID 503 account, while allowing Nick's own normal
//! console login without interaction), with fixed two host-wide slots across all projects
//! irrespective of VM count (a third job fails immediately with `ci.slots_exhausted` so it waits
//! upstream).
//!
//! # Security Boundaries & Limits
//!
//! - **Single unprivileged account (`ci-runner`, UID 503):** No additional accounts are created.
//!   Because both host-wide slots execute as UID 503, there is **no OS security boundary or
//!   isolation between concurrent jobs** on the same host. Per-job `work`, `home`, `tmp`, `cache`,
//!   and staged `runner` directories prevent accidental workspace/cache/diagnostic collisions only;
//!   bare-host execution is strictly restricted to trusted private workloads on `nick`.
//! - **Dedicated root-owned locked controller location (`/opt/orbit-ci`):** Avoids `/private/var/run`
//!   (group-writable `0775 root:daemon` on macOS) and personal `/Users/...` paths. The host lock
//!   lives inside `/opt/orbit-ci/lock/scaleset.lock` (`0700 root:wheel` parent), the bootstrap
//!   entrypoint lives at `/opt/orbit-ci/libexec/orbit-ci-macos-bootstrap`, the pinned pristine
//!   `actions-runner-osx-arm64-2.339.0` bundle + manifest live under `/opt/orbit-ci/runner/`,
//!   per-job directories live under `/opt/orbit-ci/jobs/` (`0711 root:wheel` parent), and optional
//!   independent CI tools live under `/opt/orbit-ci/tools/bin`.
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
//! - **Fail-closed production bootstrap verification:** [`SystemHost::verify_production_bootstrap`]
//!   cryptographically verifies the installed bootstrap script bytes, root-owned manifest, pinned
//!   `2.339.0` `osx-arm64` key files, canonical tree SHA-256, and pristine state before any job
//!   slot is claimed. Unbootstrapped hosts fail closed immediately.
//!
//! This module owns no shared wire types, no Incus identity, and no secondary scheduler or GitHub
//! registration.

// Some public inspection/recovery helpers are exercised by integration tests and macOS runtime wiring.
#![allow(dead_code, unused_imports)]

mod host;
mod policy;
mod runtime;
mod state;
mod system;
#[cfg(test)]
pub(super) mod tests;
mod types;

pub use host::{
    Host, HostLock, ProcessGroupState, ProcessSignal, RunnerProcessesState, SignalOutcome,
    SpawnSpec, SpawnedProcess,
};
pub use policy::{
    ENV_MACOS_NATIVE_SCALESET, HostArch, HostOs, HostProfile, HostTrust, NativeExecution,
    NativeRunnerConfig, RunnerAccount, RunnerSessionState, SessionMode,
};
pub use runtime::NativeRunner;
pub use system::{
    BootstrapPins, CANONICAL_HOST_LOCK_PATH, CONTROLLER_ROOT, DEFAULT_JOBS_ROOT,
    DEFAULT_RUNNER_ENTRYPOINT, DEFAULT_RUNNER_SOURCE_DIR, DEFAULT_TOOLS_BIN_DIR,
    PINNED_RUNNER_KEY_FILES, PINNED_RUNNER_PLATFORM, PINNED_RUNNER_SHA256, PINNED_RUNNER_TARBALL,
    PINNED_RUNNER_TREE_SHA256, PINNED_RUNNER_URL, PINNED_RUNNER_VERSION, RUNNER_PATH,
    RunnerInstallManifest, SystemHost, manifest_path_for, sha256_hex,
};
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
