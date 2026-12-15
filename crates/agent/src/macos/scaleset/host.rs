//! Injected host boundary separating pure slot/policy/lifecycle logic from OS syscalls.
//!
//! Production macOS uses [`super::system::SystemHost`]. Offline tests on Linux inject a test host
//! that still spawns **real local Unix subprocesses** with real process groups, private stdin
//! pipes, and private filesystem directories while simulating host metadata or cleanup faults.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;

use super::policy::{HostProfile, RunnerAccount};
use super::types::{JobDirs, SlotId};

/// POSIX signal sent to a runner process group during teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSignal {
    Terminate,
    Kill,
}

/// Outcome of sending a signal to a process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalOutcome {
    /// Signal was delivered to at least one process in the group.
    Delivered,
    /// No process exists in the target process group (`ESRCH`).
    AlreadyGone,
}

/// Ownership-verified state of a process group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessGroupState {
    /// Verified absent (`ESRCH` / zero processes in the group).
    Absent,
    /// At least one process in the group is alive and verified owned by the expected runner UID.
    OwnedAlive,
    /// Process group presence or ownership could not be safely verified (e.g. `EPERM`, different
    /// UID / PID reuse, or OS probe error). Never signal or assume absence.
    Uncertain(String),
}

/// Secret-free specification for spawning the runner process in its own process group.
///
/// The one-use JIT configuration is never placed in `argv` or `env`; it is handed solely over the
/// child's private anonymous stdin pipe after `spawn_runner` returns.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// Verified runner entrypoint path (becomes `argv[0]`, with zero extra secret arguments).
    pub program: PathBuf,
    /// Non-secret command arguments (empty by default).
    pub args: Vec<String>,
    /// Private per-job working directory (`job_dirs.work`).
    pub current_dir: PathBuf,
    /// Strictly allowlisted non-secret environment variables (`HOME`, `TMPDIR`, `XDG_CACHE_HOME`,
    /// etc.).
    pub env: BTreeMap<String, String>,
    /// Target runner account (`ci-runner` UID 503).
    pub account: RunnerAccount,
}

/// Live spawned child handle paired with its dedicated process group ID (`pgid == pid`).
pub struct SpawnedProcess {
    pub child: Child,
    pub pid: u32,
    pub pgid: i32,
}

/// Platform operations required by [`super::runtime::NativeRunner`].
pub trait Host: Send + Sync + 'static {
    /// Probes OS, architecture, console session state, effective UID, and boot ID.
    fn probe_host(&self) -> Result<HostProfile, String>;

    /// Looks up the local runner account (`ci-runner`) and its privilege status.
    fn probe_runner_account(&self, username: &str) -> Result<Option<RunnerAccount>, String>;

    /// Verifies that `path` is a trusted, non-symlink, executable, non-world-writable runner
    /// entrypoint and returns its canonical path.
    fn verify_runner_entrypoint(&self, path: &Path) -> Result<PathBuf, String>;

    /// Creates fresh, non-existing private `0700` `work`/`home`/`tmp`/`cache` directories for one
    /// job under `jobs_root/<slot>/<run_id>`.
    fn prepare_job_dirs(
        &self,
        jobs_root: &Path,
        slot: SlotId,
        run_id: &str,
        account: &RunnerAccount,
    ) -> Result<JobDirs, String>;

    /// Spawns the runner in its own process group (`process_group(0)`) with piped stdin/stdout/
    /// stderr and a cleared environment containing only `spec.env`.
    fn spawn_runner(&self, spec: &SpawnSpec) -> io::Result<SpawnedProcess>;

    /// Sends `signal` to process group `-pgid`.
    fn signal_process_group(
        &self,
        pgid: i32,
        signal: ProcessSignal,
    ) -> Result<SignalOutcome, String>;

    /// Inspects whether any process remains in `pgid`, verifying ownership against `expected_uid`
    /// when a process is found.
    fn inspect_process_group(&self, pgid: i32, expected_uid: u32) -> ProcessGroupState;

    /// Recursively removes `path` (making read-only entries inside writable without following
    /// symlinks).
    fn remove_job_dir(&self, path: &Path) -> Result<(), String>;

    /// Checks whether `path` still exists on disk (without following symlinks).
    fn path_exists(&self, path: &Path) -> Result<bool, String>;
}
