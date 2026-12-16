//! Injected host boundary separating pure slot/policy/lifecycle logic from OS syscalls.
//!
//! Production macOS uses [`super::system::SystemHost`]. Offline tests on Linux inject a test host
//! that still spawns **real local Unix subprocesses** with real process groups, private stdin
//! pipes, real `flock` host locks, and descriptor-relative `O_NOFOLLOW` filesystem operations
//! while simulating host metadata or cleanup faults.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Child;

use super::policy::{HostProfile, RunnerAccount};
use super::types::{JobDirs, SlotId};

/// Held exclusive host-wide advisory lock (`flock(LOCK_EX | LOCK_NB)`).
///
/// The underlying open file descriptor stays held until dropped, preventing any second controller
/// instance (in this process or another process, regardless of `state_dir`) from running startup
/// recovery or admitting jobs concurrently.
pub struct HostLock {
    file: File,
    path: PathBuf,
}

impl HostLock {
    /// Wraps an already-locked open file descriptor.
    #[must_use]
    pub(crate) fn new(file: File, path: PathBuf) -> Self {
        Self { file, path }
    }

    /// Canonical path of the held lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Duplicates the underlying open file description to model a concurrent `fork()` child
    /// transiently retaining an `O_CLOEXEC` descriptor before `execve()`.
    #[cfg(test)]
    pub(crate) fn duplicate_fd_for_test(&self) -> io::Result<File> {
        self.file.try_clone()
    }
}

impl Drop for HostLock {
    fn drop(&mut self) {
        // Explicitly release the advisory lock on the underlying open file description before
        // closing our descriptor. Under Unix `flock(2)`, `close(2)` only releases a lock once the
        // last duplicated descriptor to that open file description closes (including a transient
        // `O_CLOEXEC` descriptor inherited by a concurrent `fork()` child before `execve()`).
        // Calling `LOCK_UN` on final owner drop ensures immediate release without weakening
        // host-wide exclusion while `HostLock` is held.
        //
        // SAFETY: `self.file` is uniquely owned by this `HostLock` and remains a valid open
        // descriptor until `File::drop` closes it immediately after this method returns.
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl fmt::Debug for HostLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostLock")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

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
    /// Verified absent (`ESRCH` / zero live processes in the group).
    Absent,
    /// At least one non-zombie process in the group is alive and verified owned by the expected
    /// runner UID (and, when a leader start time was supplied, the leader PID was not recycled).
    OwnedAlive,
    /// Zero live signallable processes remain in the group, but at least one verified-owned
    /// exiting (`P_LEXIT` / `P_LIST_EXITED`) or zombie (`SZOMB` / `'Z'`) member still pins the
    /// PGID awaiting exit completion or collection by its parent/`init`. Not absent yet, and must
    /// not be signalled (on macOS XNU `killpg1`, signalling a group with only exiting/zombie
    /// members returns `EPERM`).
    OwnedZombieOnly,
    /// Process group presence or ownership could not be safely verified (e.g. `EPERM`, different
    /// UID, recycled PID start time, or OS probe error). Never signal or assume absence.
    Uncertain(String),
}

/// Host-wide presence check for processes owned by the dedicated `ci-runner` account (UID 503).
///
/// Used as a positive absence proof before clearing a same-boot quarantine whose exact PGID is
/// unknown (e.g., crash during `Starting`, corrupt slot state, or escaped descendant holding pipes
/// open outside the job's PGID).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerProcessesState {
    /// Positively verified that zero processes owned by `expected_uid` exist on the host.
    None,
    /// At least one process owned by `expected_uid` is alive on the host.
    SomeAlive,
    /// Host-wide process scan could not positively verify absence.
    Uncertain(String),
}

/// Secret-free specification for spawning the runner process in its own process group.
///
/// The one-use JIT configuration is never placed in `argv` or initial bootstrap `envp`; it is
/// handed solely over the child's private anonymous stdin pipe after `spawn_runner` returns.
/// Once the bootstrap script exports `ACTIONS_RUNNER_INPUT_JITCONFIG` and executes `run.sh`, the
/// variable remains in the environment of non-`exec` wrapper shell processes (such as `run.sh` /
/// `run-helper.sh`) for their entire lifetime (and may remain in the process's initial exec
/// environment block even if `Runner.Listener` unsets its own in-process copy), and is exposed to
/// other same-UID 503 (`ci-runner`) processes on the host.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// Verified root-owned bootstrap entrypoint path (`argv[0]`, with zero secret arguments).
    pub program: PathBuf,
    /// Non-secret command arguments (empty by default).
    pub args: Vec<String>,
    /// Per-job working directory (`job_dirs.work`).
    pub current_dir: PathBuf,
    /// Strictly allowlisted non-secret environment variables (`HOME`, `TMPDIR`, `XDG_CACHE_HOME`,
    /// `ORBIT_CI_RUNNER_DIR`, `ORBIT_CI_RUNNER_EXEC`, etc.).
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
    /// Acquires the canonical root-owned host-wide exclusive lock across processes regardless of
    /// `state_dir`. Must fail immediately (`EWOULDBLOCK`) if another controller holds it.
    fn acquire_host_lock(&self) -> Result<HostLock, String>;

    /// Verifies that the installed root-owned bootstrap script and pinned pristine macOS arm64
    /// GitHub Actions runner bundle (2.339.0) + integrity manifest match their pinned digests.
    fn verify_production_bootstrap(
        &self,
        entrypoint: &Path,
        source_dir: &Path,
    ) -> Result<(), String>;

    /// Probes OS, architecture, console session state, `ci-runner` headless state, effective UID,
    /// and boot ID.
    fn probe_host(&self) -> Result<HostProfile, String>;

    /// Looks up the local runner account (`ci-runner`) and its privilege status.
    fn probe_runner_account(&self, username: &str) -> Result<Option<RunnerAccount>, String>;

    /// Looks up the configured interactive `primary_user` account (when set) to verify active
    /// personal desktop console logins stay distinct from `ci-runner` (UID 503).
    fn probe_primary_user(&self, username: &str) -> Result<Option<RunnerAccount>, String>;

    /// Verifies effective personal home directory isolation under `runner`'s actual reduced
    /// execution identity (`setgroups([gid])`, `setgid(gid)`, `setuid(uid)`). Must fail closed
    /// whenever `ci-runner` can list, traverse, enter, or write any personal home directory (such
    /// as `primary_user.home` or other non-root/non-runner homes under `/Users`) or when
    /// verification is ambiguous.
    fn verify_personal_home_isolation(
        &self,
        runner: &RunnerAccount,
        primary_user: Option<&RunnerAccount>,
    ) -> Result<(), String>;

    /// Verifies via descriptor-relative `O_NOFOLLOW` traversal that `path` and all of its
    /// ancestors are trusted, non-symlink, non-group/world-writable, and executable.
    fn verify_runner_entrypoint(&self, path: &Path) -> Result<PathBuf, String>;

    /// Verifies via descriptor-relative `O_NOFOLLOW` traversal that `source_dir` is a pinned,
    /// root-owned (in production), non-symlink, non-group/world-writable runner bundle containing
    /// an executable `run.sh`.
    fn verify_runner_source(&self, source_dir: &Path) -> Result<PathBuf, String>;

    /// Verifies via descriptor-relative `O_NOFOLLOW` traversal that `jobs_root` and every existing
    /// ancestor from `/` are non-symlink directories with safe ownership and permissions.
    fn verify_jobs_root(&self, jobs_root: &Path) -> Result<(), String>;

    /// Creates fresh, non-existing `0700` `work`/`home`/`tmp`/`cache`/`runner` directories for
    /// one job under `jobs_root/<slot>/<run_id>` using descriptor-relative `O_NOFOLLOW`
    /// operations, stages a private per-job copy of `runner_source_dir` into `runner`, and
    /// transfers ownership via `fchown` only after staging succeeds.
    fn prepare_job_dirs(
        &self,
        jobs_root: &Path,
        slot: SlotId,
        run_id: &str,
        runner_source_dir: &Path,
        account: &RunnerAccount,
    ) -> Result<JobDirs, String>;

    /// Spawns the runner in its own process group (`process_group(0)`) with piped stdin/stdout/
    /// stderr and a cleared environment containing only `spec.env`.
    fn spawn_runner(&self, spec: &SpawnSpec) -> io::Result<SpawnedProcess>;

    /// Captures a monotonic/epoch start token for `pid` to detect PID reuse during recovery or
    /// post-reap verification.
    fn process_start_time(&self, pid: u32) -> Option<u64>;

    /// Sends `signal` to process group `-pgid`.
    fn signal_process_group(
        &self,
        pgid: i32,
        signal: ProcessSignal,
    ) -> Result<SignalOutcome, String>;

    /// Inspects non-zombie members of `pgid` while `leader_pid` is still unreaped (pinning `pgid`
    /// against kernel PID reuse). Returns [`ProcessGroupState::Absent`] once only the zombie
    /// leader remains (or the group is gone).
    fn inspect_process_group_live(
        &self,
        pgid: i32,
        leader_pid: u32,
        expected_uid: u32,
    ) -> ProcessGroupState;

    /// Inspects whether any process remains in `pgid`, verifying ownership against `expected_uid`
    /// and rejecting recycled leader PIDs when `expected_leader` `(pid, start_time)` is supplied.
    fn inspect_process_group(
        &self,
        pgid: i32,
        expected_uid: u32,
        expected_leader: Option<(u32, u64)>,
    ) -> ProcessGroupState;

    /// Performs a host-wide scan to positively prove whether any process owned by `expected_uid`
    /// exists outside `allowed_pgids`.
    ///
    /// Pass `&[]` to require zero `expected_uid` processes anywhere on the host. Pass only
    /// currently pinned active sibling slot PGIDs when conservatively accounting for an
    /// overlapping trusted job whose leader has not yet been reaped.
    fn inspect_runner_processes(
        &self,
        expected_uid: u32,
        allowed_pgids: &[i32],
    ) -> RunnerProcessesState;

    /// Recursively removes `path` using descriptor-relative `O_NOFOLLOW` operations (`openat`,
    /// `fchmod`, `fdopendir`, `fstatat(AT_SYMLINK_NOFOLLOW)`, `unlinkat`), never following
    /// symlinks in ancestors or inside the job tree.
    fn remove_job_dir(&self, path: &Path) -> Result<(), String>;

    /// Checks whether `path` still exists on disk without following symlinks in ancestors or leaf.
    fn path_exists(&self, path: &Path) -> Result<bool, String>;

    /// Checks whether `jobs_root/<slot>` is absent or completely empty (without following
    /// symlinks). Used when clearing a corrupt slot quarantine whose exact `job_dir` is unknown.
    fn slot_dir_is_empty(&self, jobs_root: &Path, slot: SlotId) -> Result<bool, String>;
}
