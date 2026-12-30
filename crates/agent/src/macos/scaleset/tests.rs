//! Dedicated offline tests for native macOS Scale Set execution using an injected test [`Host`]
//! backed by real local Unix subprocesses, real `flock` host locks, and descriptor-relative
//! `O_NOFOLLOW` filesystem operations.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use tempfile::TempDir;

use super::host::{
    Host, HostLock, ProcessGroupState, ProcessSignal, RunnerProcessesState, SignalOutcome,
    SpawnSpec, SpawnedProcess,
};
use super::policy::{
    HostArch, HostOs, HostProfile, HostTrust, NativeExecution, NativeRunnerConfig, RunnerAccount,
    RunnerSessionState, SessionMode,
};

const TEST_NATIVE_NODE: &str = "workstation-mac";
use super::runtime::{BoundedTail, NativeRunner, WaitEvent, spawn_bounded_pipe_drainer};
use super::state::{DurableStore, LedgerRecord, SlotRecord};
use super::system::{
    BootstrapPins, CANONICAL_HOST_LOCK_PATH, CONTROLLER_ROOT, DEFAULT_JOBS_ROOT,
    DEFAULT_RUNNER_ENTRYPOINT, DEFAULT_RUNNER_SOURCE_DIR, LIBPROC_MAX_PIDS, LibprocLimits,
    LocalPidIdentity, MACOS_PROC_FLAG_INEXIT, MACOS_SZOMB, MacosBsdInfo, MacosBsdInfoLookup,
    MacosPidInfoError, MacosProcOps, PINNED_RUNNER_PLATFORM, PINNED_RUNNER_SHA256,
    PINNED_RUNNER_TARBALL, PINNED_RUNNER_TREE_SHA256, PINNED_RUNNER_VERSION, RUNNER_PATH,
    RunnerInstallManifest, SystemHost, acquire_local_host_lock, classify_launchctl_gui_print,
    compute_runner_tree_sha256, effective_uid, inspect_local_pgid, inspect_local_pgid_live,
    inspect_local_pid_identity, inspect_macos_pgid_owners_with,
    inspect_macos_runner_processes_with, local_path_exists, local_process_start_time,
    local_slot_dir_is_empty, lookup_macos_bsdinfo, manifest_path_for, prepare_local_job_dirs,
    probe_dir_isolated_local, remove_local_job_dir, restore_writable_tree_nofollow, sha256_hex,
    signal_local_pgid, spawn_local_unix_runner, verify_local_entrypoint, verify_local_jobs_root,
    verify_local_personal_home_isolation, verify_local_production_bootstrap,
    verify_local_runner_source,
};
use super::types::{
    CancelOrderReply, CleanupAttestation, CleanupDisposition, JobAssignment, JobDirs, JobTimeouts,
    MACOS_BOOTSTRAP_CONTRACT, MacosCleanupEvidence, MacosRunRequest, ProtectedJitConfig,
    RUNNER_UID, RUNNER_USER, RunAssignment, RunOutcome, RunTarget, ScalesetError, SlotId,
    SlotRecoveryOutcome, SlotStatus, TARGET_MISMATCH_CODE, TimeoutBounds,
};

#[derive(Clone, Copy)]
struct TrackedSpawnedPgid {
    pid: u32,
    pgid: i32,
    start_time: Option<u64>,
}

#[derive(Clone)]
struct FakeHostState {
    profile: HostProfile,
    account: Option<RunnerAccount>,
    primary_account: Option<RunnerAccount>,
    real_process_uid: u32,
    lock_path: PathBuf,
    bootstrap_pins: Option<BootstrapPins>,
    preflight_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    fail_spawn: Option<String>,
    fail_remove_dir: Option<String>,
    fail_signal_sequence: Vec<Option<String>>,
    force_inspect_sequence: Vec<ProcessGroupState>,
    force_inspect_state: Option<ProcessGroupState>,
    force_post_reap_inspect_state: Option<ProcessGroupState>,
    force_runner_processes_state: Option<RunnerProcessesState>,
    force_personal_home_isolation: Result<(), String>,
    tracked_spawned_pgids: Vec<TrackedSpawnedPgid>,
    tracked_detached_helpers: Vec<Arc<DetachedHelperTracker>>,
    signaled_pgids: Vec<(i32, ProcessSignal)>,
}

/// Injected offline host that simulates macOS ARM64 root controller + `ci-runner` (UID 503)
/// metadata while running **real local Unix subprocesses**, real process groups, real stdin pipes,
/// real `flock` canonical locks, and descriptor-relative `O_NOFOLLOW` filesystem operations.
#[derive(Clone)]
struct OfflineUnixHost {
    inner: Arc<Mutex<FakeHostState>>,
}

impl OfflineUnixHost {
    fn trusted_macos_arm64(lock_path: PathBuf) -> Self {
        let uid = effective_uid();
        Self {
            inner: Arc::new(Mutex::new(FakeHostState {
                profile: HostProfile {
                    os: HostOs::MacOs,
                    arch: HostArch::Arm64,
                    session: SessionMode::Headless,
                    runner_session: RunnerSessionState::Headless,
                    effective_uid: 0,
                    boot_id: "boot-test-1".into(),
                },
                account: Some(RunnerAccount {
                    username: RUNNER_USER.into(),
                    uid: RUNNER_UID,
                    gid: 20,
                    home: PathBuf::from("/Users/ci-runner"),
                    is_privileged_group_member: false,
                }),
                primary_account: Some(RunnerAccount {
                    username: "nick".into(),
                    uid: 501,
                    gid: 20,
                    home: PathBuf::from("/Users/nick"),
                    is_privileged_group_member: true,
                }),
                real_process_uid: uid,
                lock_path,
                bootstrap_pins: None,
                preflight_hook: None,
                fail_spawn: None,
                fail_remove_dir: None,
                fail_signal_sequence: Vec::new(),
                force_inspect_sequence: Vec::new(),
                force_inspect_state: None,
                force_post_reap_inspect_state: None,
                force_runner_processes_state: None,
                force_personal_home_isolation: Ok(()),
                tracked_spawned_pgids: Vec::new(),
                tracked_detached_helpers: Vec::new(),
                signaled_pgids: Vec::new(),
            })),
        }
    }

    fn create_detached_helper(&self, root: &Path, label: &str) -> DetachedHelperGuard {
        let uid = self.inner.lock().expect("fake host lock").real_process_uid;
        let guard = DetachedHelperGuard::new(root, label, uid);
        self.inner
            .lock()
            .expect("fake host lock")
            .tracked_detached_helpers
            .push(guard.tracker());
        guard
    }

    fn mutate(&self, f: impl FnOnce(&mut FakeHostState)) {
        let mut guard = self.inner.lock().expect("fake host lock");
        f(&mut guard);
    }

    fn signaled_pgids(&self) -> Vec<(i32, ProcessSignal)> {
        self.inner
            .lock()
            .expect("fake host lock")
            .signaled_pgids
            .clone()
    }

    fn clear_signaled_pgids(&self) {
        self.inner
            .lock()
            .expect("fake host lock")
            .signaled_pgids
            .clear();
    }
}

impl Host for OfflineUnixHost {
    fn acquire_host_lock(&self) -> Result<HostLock, String> {
        let lock_path = self.inner.lock().expect("fake host lock").lock_path.clone();
        acquire_local_host_lock(&lock_path, false)
    }

    fn verify_production_bootstrap(
        &self,
        entrypoint: &Path,
        source_dir: &Path,
    ) -> Result<(), String> {
        let (hook, pins) = {
            let guard = self.inner.lock().expect("fake host lock");
            (guard.preflight_hook.clone(), guard.bootstrap_pins.clone())
        };
        if let Some(hook) = hook {
            hook();
        }
        if let Some(pins) = pins {
            verify_local_production_bootstrap(entrypoint, source_dir, &pins, false)?;
        }
        Ok(())
    }

    fn probe_host(&self) -> Result<HostProfile, String> {
        Ok(self.inner.lock().expect("fake host lock").profile.clone())
    }

    fn probe_runner_account(&self, username: &str) -> Result<Option<RunnerAccount>, String> {
        let guard = self.inner.lock().expect("fake host lock");
        Ok(guard
            .account
            .clone()
            .filter(|a| a.username == username || a.username != RUNNER_USER))
    }

    fn probe_primary_user(&self, username: &str) -> Result<Option<RunnerAccount>, String> {
        let guard = self.inner.lock().expect("fake host lock");
        Ok(guard
            .primary_account
            .clone()
            .filter(|a| a.username == username))
    }

    fn verify_personal_home_isolation(
        &self,
        _runner: &RunnerAccount,
        _primary_user: Option<&RunnerAccount>,
    ) -> Result<(), String> {
        self.inner
            .lock()
            .expect("fake host lock")
            .force_personal_home_isolation
            .clone()
    }

    fn verify_runner_entrypoint(&self, path: &Path) -> Result<PathBuf, String> {
        verify_local_entrypoint(path, false)
    }

    fn verify_runner_source(&self, source_dir: &Path) -> Result<PathBuf, String> {
        verify_local_runner_source(source_dir, false)
    }

    fn verify_jobs_root(&self, jobs_root: &Path) -> Result<(), String> {
        verify_local_jobs_root(jobs_root, false)
    }

    fn prepare_job_dirs(
        &self,
        jobs_root: &Path,
        slot: SlotId,
        run_id: &str,
        runner_source_dir: &Path,
        _account: &RunnerAccount,
    ) -> Result<JobDirs, String> {
        prepare_local_job_dirs(jobs_root, slot, run_id, runner_source_dir, None, false)
    }

    fn spawn_runner(&self, spec: &SpawnSpec) -> io::Result<SpawnedProcess> {
        if let Some(err) = self
            .inner
            .lock()
            .expect("fake host lock")
            .fail_spawn
            .clone()
        {
            return Err(io::Error::other(err));
        }
        let spawned = spawn_local_unix_runner(spec, false)?;
        let start_time = local_process_start_time(spawned.pid);
        self.inner
            .lock()
            .expect("fake host lock")
            .tracked_spawned_pgids
            .push(TrackedSpawnedPgid {
                pid: spawned.pid,
                pgid: spawned.pgid,
                start_time,
            });
        Ok(spawned)
    }

    fn process_start_time(&self, pid: u32) -> Option<u64> {
        local_process_start_time(pid)
    }

    fn signal_process_group(
        &self,
        pgid: i32,
        signal: ProcessSignal,
    ) -> Result<SignalOutcome, String> {
        let injected_err = {
            let mut guard = self.inner.lock().expect("fake host lock");
            guard.signaled_pgids.push((pgid, signal));
            if !guard.fail_signal_sequence.is_empty() {
                guard.fail_signal_sequence.remove(0)
            } else {
                None
            }
        };
        if let Some(err) = injected_err {
            return Err(err);
        }
        signal_local_pgid(pgid, signal)
    }

    fn inspect_process_group_live(
        &self,
        pgid: i32,
        leader_pid: u32,
        _expected_uid: u32,
    ) -> ProcessGroupState {
        let (forced, real_uid) = {
            let mut guard = self.inner.lock().expect("fake host lock");
            let next = if !guard.force_inspect_sequence.is_empty() {
                Some(guard.force_inspect_sequence.remove(0))
            } else {
                guard.force_inspect_state.clone()
            };
            (next, guard.real_process_uid)
        };
        if let Some(state) = forced {
            return state;
        }
        inspect_local_pgid_live(pgid, leader_pid, real_uid)
    }

    fn inspect_process_group(
        &self,
        pgid: i32,
        _expected_uid: u32,
        expected_leader: Option<(u32, u64)>,
    ) -> ProcessGroupState {
        let (forced, forced_post, real_uid) = {
            let mut guard = self.inner.lock().expect("fake host lock");
            let next = if !guard.force_inspect_sequence.is_empty() {
                Some(guard.force_inspect_sequence.remove(0))
            } else {
                guard.force_inspect_state.clone()
            };
            (
                next,
                guard.force_post_reap_inspect_state.clone(),
                guard.real_process_uid,
            )
        };
        if let Some(state) = forced {
            return state;
        }
        if let Some(state) = forced_post {
            return state;
        }
        let state = inspect_local_pgid(pgid, real_uid, expected_leader);
        if state == ProcessGroupState::Absent {
            self.inner
                .lock()
                .expect("fake host lock")
                .tracked_spawned_pgids
                .retain(|tracked| tracked.pgid != pgid);
        }
        state
    }

    fn inspect_runner_processes(
        &self,
        _expected_uid: u32,
        allowed_pgids: &[i32],
    ) -> RunnerProcessesState {
        let (forced, real_uid, detached_helpers, spawned_pgids) = {
            let guard = self.inner.lock().expect("fake host lock");
            (
                guard.force_runner_processes_state.clone(),
                guard.real_process_uid,
                guard.tracked_detached_helpers.clone(),
                guard.tracked_spawned_pgids.clone(),
            )
        };
        if let Some(forced) = forced {
            return forced;
        }
        // 1. Check fixture-registered detached helpers via kernel `flock` + verified single-PID
        //    identity (survives `job_dir` cleanup and never inspects unrelated processes or envs).
        for helper in &detached_helpers {
            if helper.is_unaccounted_alive(allowed_pgids) {
                return RunnerProcessesState::SomeAlive;
            }
        }
        // 2. Check fixture-spawned runner PGIDs outside `allowed_pgids` (pruning absent PGIDs so
        //    reused PGIDs from completed runs are never misattributed).
        let mut absent_pgids = Vec::new();
        for tracked in &spawned_pgids {
            if allowed_pgids.contains(&tracked.pgid) {
                continue;
            }
            let expected_leader = tracked.start_time.map(|st| (tracked.pid, st));
            match inspect_local_pgid(tracked.pgid, real_uid, expected_leader) {
                ProcessGroupState::Absent => absent_pgids.push(tracked.pgid),
                ProcessGroupState::OwnedAlive | ProcessGroupState::OwnedZombieOnly => {
                    return RunnerProcessesState::SomeAlive;
                }
                ProcessGroupState::Uncertain(detail) => {
                    return RunnerProcessesState::Uncertain(detail);
                }
            }
        }
        if !absent_pgids.is_empty() {
            self.inner
                .lock()
                .expect("fake host lock")
                .tracked_spawned_pgids
                .retain(|tracked| !absent_pgids.contains(&tracked.pgid));
        }
        RunnerProcessesState::None
    }

    fn remove_job_dir(&self, path: &Path) -> Result<(), String> {
        if let Some(err) = self
            .inner
            .lock()
            .expect("fake host lock")
            .fail_remove_dir
            .clone()
        {
            return Err(err);
        }
        remove_local_job_dir(path, false)
    }

    fn path_exists(&self, path: &Path) -> Result<bool, String> {
        local_path_exists(path, false)
    }

    fn slot_dir_is_empty(&self, jobs_root: &Path, slot: SlotId) -> Result<bool, String> {
        local_slot_dir_is_empty(jobs_root, slot, false)
    }
}

/// Panic-safe canonicalized temp directory whose `Drop` restores `0700` permissions on real
/// directories strictly via `O_NOFOLLOW` traversal before `TempDir` removes the tree.
///
/// Prevents read-only test fixtures (`0500` `external-sentinel/`, `work/ro-sub/`, `slots/`) from
/// failing `TempDir::drop` or leaking permission-denied files into CI teardown on test panic,
/// while never following or modifying symlink targets.
struct TestTempDir {
    root: PathBuf,
    _tmp: TempDir,
}

impl TestTempDir {
    fn new() -> Self {
        // The host lock and job folders refuse group-writable paths, as under launchd's `022` umask.
        crate::standard_test_umask();
        let tmp = TempDir::new().expect("create tempdir");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize tempdir");
        Self { root, _tmp: tmp }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        restore_writable_tree_nofollow(&self.root);
    }
}

/// Positive lifetime identity for a fixture-owned process. Required before any signal is ever sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerifiedProcessIdentity {
    pid: u32,
    pgid: i32,
    uid: u32,
    start_time: u64,
}

impl VerifiedProcessIdentity {
    fn matches_local(&self, actual: LocalPidIdentity) -> bool {
        actual.pid == self.pid
            && actual.pgid == self.pgid
            && actual.is_owned_by(self.uid)
            && actual.start_time == self.start_time
    }
}

/// Outcome of attempting to signal a process only after positive lifetime identity verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifiedSignalOutcome {
    Signaled,
    AlreadyAbsent,
    RefusedIdentityMismatch,
}

/// Sends `SIGKILL` to `expected.pid` ONLY when a single-PID OS inspection positively confirms
/// that the live process still matches `(pid, pgid, uid, start_time)`. Never signals zombies,
/// recycled PIDs, or unrelated processes.
fn signal_if_identity_matches(expected: VerifiedProcessIdentity) -> VerifiedSignalOutcome {
    if expected.pid <= 1 || expected.pgid <= 1 {
        return VerifiedSignalOutcome::RefusedIdentityMismatch;
    }
    let Some(actual) = inspect_local_pid_identity(expected.pid) else {
        return VerifiedSignalOutcome::AlreadyAbsent;
    };
    if !expected.matches_local(actual) {
        return VerifiedSignalOutcome::RefusedIdentityMismatch;
    }
    if actual.is_zombie {
        return VerifiedSignalOutcome::AlreadyAbsent;
    }
    let Ok(pid_i32) = libc::pid_t::try_from(expected.pid) else {
        return VerifiedSignalOutcome::RefusedIdentityMismatch;
    };
    // SAFETY: `pid_i32 > 1` was positively verified to match `(pid, pgid, uid, start_time)`.
    let rc = unsafe { libc::kill(pid_i32, libc::SIGKILL) };
    if rc == 0 {
        VerifiedSignalOutcome::Signaled
    } else if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        VerifiedSignalOutcome::AlreadyAbsent
    } else {
        VerifiedSignalOutcome::RefusedIdentityMismatch
    }
}

/// Waits bounded until the exact `(pid, pgid, uid, start_time)` process is no longer live.
/// Returns `true` immediately if the PID disappears or is recycled to a different process identity.
fn wait_until_identity_absent(expected: VerifiedProcessIdentity, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match inspect_local_pid_identity(expected.pid) {
            None => return true,
            Some(actual) if !expected.matches_local(actual) => return true,
            Some(_) => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

static DETACHED_HELPER_SEQ: AtomicU64 = AtomicU64::new(1);

fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn create_fifo_0600(path: &Path) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in fifo path"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path for `mkfifo`.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Shared fixture-scoped positive ownership tracker for one detached (`setsid`) test helper.
///
/// Liveness is proven by an exclusive kernel `flock(LOCK_EX)` held by the helper on a private
/// `alive.lock` file outside `jobs_root` (surviving `job_dir` deletion). Identity is bound to a
/// unique per-fixture token plus pinned single-PID OS `(pid, pgid, uid, start_time)` metadata so a
/// stale or mutated identity file can never target an unrelated or recycled PID.
struct DetachedHelperTracker {
    alive_lock_path: PathBuf,
    stop_flag_path: PathBuf,
    identity_path: PathBuf,
    spawn_script_path: PathBuf,
    expected_token: String,
    expected_uid: u32,
    pinned_identity: Mutex<Option<VerifiedProcessIdentity>>,
    teardown_runs: AtomicUsize,
    fallback_signals_sent: AtomicUsize,
}

impl DetachedHelperTracker {
    /// Probes whether the detached helper currently holds its exclusive kernel `flock(LOCK_EX)` on
    /// `alive.lock` using a non-blocking shared lock (`LOCK_SH | LOCK_NB`), so concurrent test
    /// threads never collide with each other's probes.
    fn is_alive_lock_held(&self) -> bool {
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .open(&self.alive_lock_path)
        else {
            return false;
        };
        // SAFETY: `file` is a valid open descriptor for `flock`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if rc == 0 {
            return false;
        }
        io::Error::last_os_error()
            .raw_os_error()
            .is_some_and(|err| err == libc::EWOULDBLOCK || err == libc::EAGAIN)
    }

    fn parse_identity_file(&self) -> Option<(u32, i32)> {
        let raw = fs::read_to_string(&self.identity_path).ok()?;
        let mut token = None;
        let mut pid = None;
        let mut pgid = None;
        for line in raw.lines() {
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            match key {
                "token" => token = Some(val.trim()),
                "pid" => pid = val.trim().parse::<u32>().ok(),
                "pgid" => pgid = val.trim().parse::<i32>().ok(),
                _ => {}
            }
        }
        if token != Some(self.expected_token.as_str()) {
            return None;
        }
        let pid = pid?;
        let pgid = pgid?;
        if pid <= 1 || pgid <= 1 || i32::try_from(pid).ok() != Some(pgid) {
            return None;
        }
        Some((pid, pgid))
    }

    /// Returns the helper's positively verified lifetime identity ONLY when `alive.lock` is held,
    /// the fixture token matches, and single-PID OS inspection confirms `(pid, pgid, uid, start_time)`.
    /// Once pinned, the identity is immutable so mutating `identity.txt` cannot retarget the guard.
    fn verify_live_identity(&self) -> Option<VerifiedProcessIdentity> {
        if !self.is_alive_lock_held() {
            return None;
        }
        let mut pinned_guard = self
            .pinned_identity
            .lock()
            .expect("detached helper identity lock");
        if let Some(pinned) = *pinned_guard {
            let actual = inspect_local_pid_identity(pinned.pid)?;
            if !actual.is_zombie && pinned.matches_local(actual) && self.is_alive_lock_held() {
                return Some(pinned);
            }
            return None;
        }
        let (pid, pgid) = self.parse_identity_file()?;
        let actual = inspect_local_pid_identity(pid)?;
        if actual.is_zombie || !actual.is_owned_by(self.expected_uid) || actual.pgid != pgid {
            return None;
        }
        // Re-check kernel lock after inspecting PID to close any exit+recycle window.
        if !self.is_alive_lock_held() {
            return None;
        }
        let verified = VerifiedProcessIdentity {
            pid,
            pgid,
            uid: self.expected_uid,
            start_time: actual.start_time,
        };
        *pinned_guard = Some(verified);
        Some(verified)
    }

    /// Returns `true` when this fixture's detached helper is alive and not accounted for by
    /// `allowed_pgids`. Never inspects unrelated processes or any process environment.
    fn is_unaccounted_alive(&self, allowed_pgids: &[i32]) -> bool {
        if !self.is_alive_lock_held() {
            return false;
        }
        match self.verify_live_identity() {
            Some(id) => !allowed_pgids.contains(&id.pgid),
            // Kernel lock is actively held (e.g. startup window before atomic `identity.txt`
            // rename): fail closed as unaccounted alive.
            None => true,
        }
    }

    fn teardown_runs(&self) -> usize {
        self.teardown_runs.load(Ordering::Acquire)
    }

    fn fallback_signals_sent(&self) -> usize {
        self.fallback_signals_sent.load(Ordering::Acquire)
    }
}

/// Panic-safe cooperative teardown guard for a fixture-scoped detached (`setsid`) helper process.
///
/// Replaces bare mutable PID-file killing with:
/// 1. Cooperative bounded shutdown over a fixture-private FIFO (`O_CLOEXEC` held only by the
///    test) + stop flag so both normal teardown and panic unwind terminate the helper cleanly
///    without sending `SIGKILL`.
/// 2. Strict disarm after explicit teardown so `Drop` never issues duplicate teardown/signals.
/// 3. Kernel `flock` + pinned `(pid, pgid, uid, start_time)` verification before any emergency
///    fallback signal, refusing stale/mismatched/recycled PID files.
struct DetachedHelperGuard {
    tracker: Arc<DetachedHelperTracker>,
    stop_fifo: Option<fs::File>,
    disarmed: bool,
}

impl DetachedHelperGuard {
    fn new(root: &Path, label: &str, expected_uid: u32) -> Self {
        let seq = DETACHED_HELPER_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = root.join("detached-helpers").join(format!("{label}-{seq}"));
        fs::create_dir_all(&dir).expect("create detached helper dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .expect("chmod detached helper dir");

        let alive_lock_path = dir.join("alive.lock");
        let lock_file = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&alive_lock_path)
            .expect("create alive.lock");
        drop(lock_file);

        let stop_fifo_path = dir.join("stop.fifo");
        create_fifo_0600(&stop_fifo_path).expect("create stop.fifo");
        // Keep a single `O_CLOEXEC` read-write descriptor in the test process so the helper's
        // `O_RDONLY | O_NONBLOCK` select blocks until `stop_and_wait` or `Drop` writes & closes it.
        let stop_fifo = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&stop_fifo_path)
            .expect("open stop.fifo");

        let stop_flag_path = dir.join("stop.flag");
        let identity_path = dir.join("identity.txt");
        let token = format!("orbit-detached-{}-{seq}", std::process::id());

        let py_path = dir.join("helper.py");
        fs::write(
            &py_path,
            r#"import errno, fcntl, os, select, sys, time

lock_path, stop_fifo, stop_flag, id_path, token, max_secs = sys.argv[1:7]
if os.getpid() != os.getpgrp():
    os.setsid()
os.chdir("/")
lock_fd = os.open(lock_path, os.O_RDWR)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
stop_fd = os.open(stop_fifo, os.O_RDONLY | os.O_NONBLOCK)

if os.path.exists(stop_flag):
    os._exit(0)

pid = os.getpid()
pgid = os.getpgrp()
tmp_path = id_path + ".tmp"
with open(tmp_path, "w") as f:
    f.write(f"token={token}\npid={pid}\npgid={pgid}\n")
    f.flush()
os.replace(tmp_path, id_path)

deadline = time.monotonic() + float(max_secs)
while not os.path.exists(stop_flag):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        break
    try:
        readable, _, _ = select.select([stop_fd], [], [], remaining)
    except OSError as exc:
        if exc.errno == errno.EINTR:
            continue
        break
    if readable:
        try:
            os.read(stop_fd, 64)
            break
        except OSError as exc:
            if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                continue
            break
os._exit(0)
"#,
        )
        .expect("write helper.py");
        fs::set_permissions(&py_path, fs::Permissions::from_mode(0o600)).expect("chmod helper.py");

        let pl_path = dir.join("helper.pl");
        fs::write(
            &pl_path,
            r#"use strict;
use warnings;
use POSIX qw(setsid _exit EAGAIN EWOULDBLOCK EINTR);
use Fcntl qw(:DEFAULT :flock);
use Time::HiRes qw(time);

my ($lock_path, $stop_fifo, $stop_flag, $id_path, $token, $max_secs) = @ARGV;
if ($$ != getpgrp(0)) {
    POSIX::setsid() >= 0 or die "setsid: $!";
}
chdir("/") or die "chdir: $!";
sysopen(my $lock_fh, $lock_path, O_RDWR) or die "open lock: $!";
flock($lock_fh, LOCK_EX) or die "flock: $!";
sysopen(my $stop_fh, $stop_fifo, O_RDONLY | O_NONBLOCK) or die "open fifo: $!";

POSIX::_exit(0) if -e $stop_flag;

my $pid = $$;
my $pgid = getpgrp(0);
my $tmp_path = "$id_path.tmp";
open(my $id_fh, ">", $tmp_path) or die "open tmp: $!";
print {$id_fh} "token=$token\npid=$pid\npgid=$pgid\n";
close($id_fh) or die "close tmp: $!";
rename($tmp_path, $id_path) or die "rename: $!";

my $deadline = time() + $max_secs;
while (!-e $stop_flag) {
    my $rem = $deadline - time();
    last if $rem <= 0;
    my $rin = '';
    vec($rin, fileno($stop_fh), 1) = 1;
    my $n = select($rin, undef, undef, $rem);
    if ($n < 0) {
        next if $! == EINTR;
        last;
    }
    if ($n > 0) {
        my $buf = '';
        my $r = sysread($stop_fh, $buf, 64);
        if (!defined($r) && ($! == EAGAIN || $! == EWOULDBLOCK || $! == EINTR)) {
            next;
        }
        last;
    }
}
POSIX::_exit(0);
"#,
        )
        .expect("write helper.pl");
        fs::set_permissions(&pl_path, fs::Permissions::from_mode(0o600)).expect("chmod helper.pl");

        let spawn_script_path = dir.join("spawn-detached.sh");
        let args = [
            sh_single_quote(&alive_lock_path.to_string_lossy()),
            sh_single_quote(&stop_fifo_path.to_string_lossy()),
            sh_single_quote(&stop_flag_path.to_string_lossy()),
            sh_single_quote(&identity_path.to_string_lossy()),
            sh_single_quote(&token),
            "'30'".to_owned(),
        ]
        .join(" ");
        let spawn_script = format!(
            "#!/bin/sh\nset -eu\nif command -v python3 >/dev/null 2>&1; then\n    exec python3 {} {args}\nelse\n    exec perl {} {args}\nfi\n",
            sh_single_quote(&py_path.to_string_lossy()),
            sh_single_quote(&pl_path.to_string_lossy()),
        );
        fs::write(&spawn_script_path, spawn_script).expect("write spawn-detached.sh");
        fs::set_permissions(&spawn_script_path, fs::Permissions::from_mode(0o700))
            .expect("chmod spawn-detached.sh");

        let tracker = Arc::new(DetachedHelperTracker {
            alive_lock_path,
            stop_flag_path,
            identity_path,
            spawn_script_path,
            expected_token: token,
            expected_uid,
            pinned_identity: Mutex::new(None),
            teardown_runs: AtomicUsize::new(0),
            fallback_signals_sent: AtomicUsize::new(0),
        });

        Self {
            tracker,
            stop_fifo: Some(stop_fifo),
            disarmed: false,
        }
    }

    fn tracker(&self) -> Arc<DetachedHelperTracker> {
        Arc::clone(&self.tracker)
    }

    fn identity_path(&self) -> &Path {
        &self.tracker.identity_path
    }

    fn alive_lock_path(&self) -> &Path {
        &self.tracker.alive_lock_path
    }

    fn expected_token(&self) -> &str {
        &self.tracker.expected_token
    }

    fn is_alive(&self) -> bool {
        self.tracker.is_alive_lock_held()
    }

    fn is_disarmed(&self) -> bool {
        self.disarmed
    }

    fn verify_identity(&self) -> Option<VerifiedProcessIdentity> {
        self.tracker.verify_live_identity()
    }

    fn teardown_runs(&self) -> usize {
        self.tracker.teardown_runs()
    }

    fn fallback_signals_sent(&self) -> usize {
        self.tracker.fallback_signals_sent()
    }

    /// Shell snippet that launches the detached `setsid` helper in the background and waits
    /// bounded until it has acquired `alive.lock`, opened `stop.fifo`, and published its identity.
    fn spawn_and_wait_ready_shell_cmd(&self, close_stdio: bool) -> String {
        let redir = if close_stdio {
            "</dev/null >/dev/null 2>&1 &"
        } else {
            "</dev/null &"
        };
        let script = sh_single_quote(&self.tracker.spawn_script_path.to_string_lossy());
        let id_path = sh_single_quote(&self.tracker.identity_path.to_string_lossy());
        format!(
            "{script} {redir}\n_i=0\nwhile [ ! -s {id_path} ] && [ \"$_i\" -lt 500 ]; do sleep 0.01; _i=$((_i + 1)); done\n[ -s {id_path} ]"
        )
    }

    /// Cooperatively stops the detached helper within `timeout`, falling back to a single
    /// identity-verified `SIGKILL` only if the kernel lock remains held and `(pid, pgid, uid,
    /// start_time)` positively matches. Always disarms this guard on completion so `Drop` is a
    /// strict no-op.
    fn stop_and_wait(&mut self, timeout: Duration) -> Result<(), String> {
        if self.disarmed {
            return Ok(());
        }
        self.tracker.teardown_runs.fetch_add(1, Ordering::AcqRel);
        let verified = self.tracker.verify_live_identity();

        let _ = fs::write(&self.tracker.stop_flag_path, b"stop\n");
        if let Some(mut fifo) = self.stop_fifo.take() {
            let _ = fifo.write_all(b"stop\n");
            drop(fifo);
        }

        let deadline = Instant::now() + timeout;
        while self.tracker.is_alive_lock_held() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        if !self.tracker.is_alive_lock_held() {
            if let Some(id) = verified {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let _ = wait_until_identity_absent(id, remaining.max(Duration::from_millis(200)));
            }
            self.disarmed = true;
            return Ok(());
        }

        // Cooperative teardown timed out while the kernel lock is STILL held. Never signal unless
        // positive lifetime identity `(pid, pgid, uid, start_time)` still matches.
        if let Some(id) = verified
            && self.tracker.is_alive_lock_held()
            && signal_if_identity_matches(id) == VerifiedSignalOutcome::Signaled
        {
            self.tracker
                .fallback_signals_sent
                .fetch_add(1, Ordering::AcqRel);
            let kill_deadline = Instant::now() + Duration::from_secs(10);
            while self.tracker.is_alive_lock_held() && Instant::now() < kill_deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let _ = wait_until_identity_absent(id, Duration::from_secs(15));
        }

        self.disarmed = true;
        if self.tracker.is_alive_lock_held() {
            Err("detached helper alive.lock still held after bounded teardown".into())
        } else {
            Ok(())
        }
    }
}

impl Drop for DetachedHelperGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let _ = self.stop_and_wait(Duration::from_secs(10));
    }
}

/// Kills and reaps a directly spawned test helper [`std::process::Child`] on drop.
struct ChildKillGuard(std::process::Child);

impl ChildKillGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }

    fn stop_and_reap(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        self.stop_and_reap();
    }
}

fn host_lock_path(root: &Path) -> PathBuf {
    root.join("host-scaleset.lock")
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write test script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn create_pinned_runner_source(root: &Path, run_sh_body: &str) -> PathBuf {
    let src = root.join("pinned-runner-source");
    fs::create_dir_all(src.join("bin")).expect("create runner source dir");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).expect("chmod source dir");
    fs::set_permissions(src.join("bin"), fs::Permissions::from_mode(0o755))
        .expect("chmod source bin");
    write_script(&src, "run.sh", run_sh_body);
    let marker = src.join("bin/runner.version");
    fs::write(&marker, b"2.339.0\n").expect("write runner version");
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).expect("chmod version");
    src
}

fn fast_timeout_bounds() -> TimeoutBounds {
    TimeoutBounds {
        min_run: Duration::from_millis(50),
        max_run: Duration::from_secs(60),
        min_cleanup: Duration::from_millis(50),
        max_cleanup: Duration::from_secs(30),
    }
}

fn test_config(root: &Path, script: PathBuf, source_dir: PathBuf) -> NativeRunnerConfig {
    NativeRunnerConfig {
        execution: NativeExecution::Enabled,
        trust: HostTrust::Trusted,
        node: Some(TEST_NATIVE_NODE.into()),
        primary_user: Some("nick".into()),
        runner_entrypoint: script,
        runner_source_dir: source_dir,
        jobs_root: root.join("jobs"),
        timeout_bounds: fast_timeout_bounds(),
    }
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for marker file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn pid_exists(pid: i32) -> bool {
    // SAFETY: `kill(pid, 0)` only probes process existence.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn wait_until_pid_absent(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while pid_exists(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

fn sample_assignment<'a>(
    order_id: &'a str,
    run_id: &'a str,
    jit: ProtectedJitConfig<'a>,
) -> JobAssignment<'a> {
    JobAssignment {
        order_id,
        run_id,
        runner_name: "orbit-macos-runner-1",
        jit_config: jit,
        timeouts: JobTimeouts {
            run: Duration::from_secs(10),
            cleanup: Duration::from_secs(5),
        },
    }
}

#[test]
fn disabled_by_default_untrusted_and_production_bootstrap_fail_closed() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "runner.sh", "#!/bin/sh\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let jit = ProtectedJitConfig::try_new("eyJ0b2tlbiI6ImFiYyJ9").unwrap();

    // Default config is disabled and untrusted.
    let default_cfg = NativeRunnerConfig::default();
    assert_eq!(default_cfg.execution, NativeExecution::Disabled);
    assert_eq!(default_cfg.trust, HostTrust::Untrusted);

    let runner = NativeRunner::with_host(&root, default_cfg, host.clone());
    let err = runner
        .execute(JobAssignment {
            order_id: "ord-disabled-1",
            run_id: "run-disabled-1",
            runner_name: "runner-1",
            jit_config: jit,
            timeouts: JobTimeouts::default(),
        })
        .unwrap_err();
    assert_eq!(err, ScalesetError::Disabled);
    assert_eq!(err.code(), "ci.macos_native_disabled");

    // Enabled but untrusted is denied.
    let mut untrusted_cfg = test_config(&root, script.clone(), source.clone());
    untrusted_cfg.trust = HostTrust::Untrusted;
    let runner = NativeRunner::with_host(&root, untrusted_cfg, host);
    let err = runner
        .execute(sample_assignment("ord-untrusted-1", "run-untrusted-1", jit))
        .unwrap_err();
    assert_eq!(err, ScalesetError::UntrustedHost);
    assert_eq!(err.code(), "ci.macos_untrusted_host");
    assert_eq!(runner.status().free_count(), 2);

    // Production `SystemHost` fails closed on non-root / unbootstrapped hosts.
    let prod_runner = NativeRunner::new(&root, test_config(&root, script.clone(), source.clone()));
    let prod_err = prod_runner
        .execute(sample_assignment("ord-prod-1", "run-prod-1", jit))
        .unwrap_err();
    if effective_uid() != 0 {
        assert_eq!(prod_err.code(), "ci.scaleset_lock_held");
        let lock_err = SystemHost::new().acquire_host_lock().unwrap_err();
        assert!(lock_err.contains("requires root"), "{lock_err}");
        let boot_err = SystemHost::new()
            .verify_production_bootstrap(&script, &source)
            .unwrap_err();
        assert!(boot_err.contains("root controller"), "{boot_err}");
    } else {
        assert!(
            matches!(
                prod_err.code(),
                "ci.scaleset_lock_held" | "ci.macos_bootstrap_unsupported"
            ),
            "{prod_err:?}"
        );
    }
}

#[test]
fn unsupported_os_arch_session_account_root_controller_install_and_input_are_denied() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "runner.sh", "#!/bin/sh\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let jit = ProtectedJitConfig::try_new("eyJ0b2tlbiI6InZhbGlkIn0=").unwrap();

    // Non-macOS OS refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.profile.os = HostOs::Other("linux".into()));
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-os", "run-os", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_unsupported_host");
    }

    // x86_64 architecture refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.profile.arch = HostArch::Other("x86_64".into()));
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-arch", "run-arch", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_unsupported_arch");
    }

    // Interactive console session by `ci-runner` (UID 503) or an unconfigured user (UID 502) refused.
    for denied_uid in [RUNNER_UID, 502_u32] {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: denied_uid,
            }
        });
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-gui", "run-gui", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_not_headless");
    }

    // Unknown console session refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.profile.session = SessionMode::Unknown("stat failed".into()));
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment(
                "ord-unknown-session",
                "run-unknown-session",
                jit,
            ))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_not_headless");
    }

    // Wrong runner UID (not 503) refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.account.as_mut().unwrap().uid = 502);
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-uid", "run-uid", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_account_invalid");
    }

    // Privileged admin group membership refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.account.as_mut().unwrap().is_privileged_group_member = true);
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-admin", "run-admin", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_account_invalid");
    }

    // Missing runner account refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.account = None);
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment(
                "ord-missing-acct",
                "run-missing-acct",
                jit,
            ))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_account_invalid");
    }

    // `primary_user` aliasing `ci-runner` refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let mut cfg = test_config(&root, script.clone(), source.clone());
        cfg.primary_user = Some(RUNNER_USER.into());
        let runner = NativeRunner::with_host(&root, cfg, host);
        let err = runner
            .execute(sample_assignment("ord-primary", "run-primary", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_account_invalid");
    }

    // Controller running as UID 503 (same UID as jobs) or UID 501 MUST be refused; root (0) only.
    for non_root_uid in [501_u32, RUNNER_UID] {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.profile.effective_uid = non_root_uid);
        let runner = NativeRunner::with_host(
            &root,
            test_config(&root, script.clone(), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-euid", "run-euid", jit))
            .unwrap_err();
        assert_eq!(
            err.code(),
            "ci.macos_runner_account_invalid",
            "controller euid {non_root_uid} must be refused"
        );
    }

    // World-writable runner entrypoint refused.
    {
        let bad_script = write_script(&root, "writable.sh", "#!/bin/sh\nexit 0\n");
        fs::set_permissions(&bad_script, fs::Permissions::from_mode(0o777)).unwrap();
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let runner =
            NativeRunner::with_host(&root, test_config(&root, bad_script, source.clone()), host);
        let err = runner
            .execute(sample_assignment("ord-writable", "run-writable", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_install_untrusted");
    }

    // Symlink runner entrypoint refused.
    {
        let link_path = root.join("link.sh");
        std::os::unix::fs::symlink(&script, &link_path).unwrap();
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let runner =
            NativeRunner::with_host(&root, test_config(&root, link_path, source.clone()), host);
        let err = runner
            .execute(sample_assignment("ord-symlink", "run-symlink", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_install_untrusted");
    }

    // Invalid JIT configs and production timeout bounds refused.
    for bad in ["", "has space", "line\nbreak", "has\0nul", "tab\there"] {
        assert!(ProtectedJitConfig::try_new(bad).is_err(), "{bad:?}");
    }
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let mut prod_bounds_cfg = test_config(&root, script, source);
        prod_bounds_cfg.timeout_bounds = TimeoutBounds::default();
        let runner = NativeRunner::with_host(&root, prod_bounds_cfg, host);
        let err = runner
            .execute(JobAssignment {
                order_id: "ord-bad-timeout",
                run_id: "run-bad-timeout",
                runner_name: "runner-1",
                jit_config: jit,
                timeouts: JobTimeouts::from_seconds(901, 60),
            })
            .unwrap_err();
        assert_eq!(err.code(), "ci.scaleset_input_invalid");
    }
}

#[test]
fn two_host_wide_slots_overlap_third_waits_upstream_and_reuses_released_slot() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let release_a = gate_dir.join("release-a");
    let release_b = gate_dir.join("release-b");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
touch "{gate}/ready-$ORBIT_CI_RUN_ID"
if [ "$ORBIT_CI_RUN_ID" = "proj-a-run-1" ]; then
    while [ ! -f "{release_a}" ]; do sleep 0.02; done
    echo "done-a"
    exit 0
elif [ "$ORBIT_CI_RUN_ID" = "proj-b-run-2" ]; then
    while [ ! -f "{release_b}" ]; do sleep 0.02; done
    echo "done-b-nonzero"
    exit 7
else
    echo "done-c"
    exit 0
fi
"#,
        gate = gate_dir.display(),
        release_a = release_a.display(),
        release_b = release_b.display(),
    );
    let script = write_script(&root, "overlap.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = Arc::new(NativeRunner::with_host(
        &root,
        test_config(&root, script, source),
        host,
    ));

    let r1 = Arc::clone(&runner);
    let t1 = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-token-a").unwrap();
        r1.execute(sample_assignment("ord-overlap-a", "proj-a-run-1", jit))
    });
    let r2 = Arc::clone(&runner);
    let t2 = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-token-b").unwrap();
        r2.execute(sample_assignment("ord-overlap-b", "proj-b-run-2", jit))
    });

    wait_for_file(
        &gate_dir.join("ready-proj-a-run-1"),
        Duration::from_secs(15),
    );
    wait_for_file(
        &gate_dir.join("ready-proj-b-run-2"),
        Duration::from_secs(15),
    );

    // Both host-wide slots are simultaneously active across different projects.
    let snap = runner.status();
    assert_eq!(snap.active_count(), 2);
    assert_eq!(snap.free_count(), 0);
    assert_eq!(snap.quarantined_count(), 0);

    // Third job is refused immediately so it waits upstream (zero local queue, zero job dir).
    let jit_c = ProtectedJitConfig::try_new("jit-token-c").unwrap();
    let third = runner.execute(sample_assignment("ord-overlap-c", "proj-c-run-3", jit_c));
    assert_eq!(
        third,
        Err(ScalesetError::SlotsFull {
            active: 2,
            quarantined: 0,
        })
    );
    assert_eq!(third.unwrap_err().code(), "ci.slots_exhausted");
    assert!(!root.join("jobs/slot-0/proj-c-run-3").exists());
    assert!(!root.join("jobs/slot-1/proj-c-run-3").exists());

    // Release job A; once released, job C can reuse the freed slot while job B is still running.
    fs::write(&release_a, b"go").unwrap();
    let out_a = t1.join().unwrap().expect("job A succeeds");
    assert_eq!(out_a.exit_code, 0);
    assert!(out_a.cleanup_verified);
    assert!(out_a.output_tail.contains("done-a"));

    let out_c = runner
        .execute(sample_assignment("ord-overlap-c", "proj-c-run-3", jit_c))
        .expect("job C runs after slot freed");
    assert_eq!(out_c.slot, out_a.slot);
    assert_eq!(out_c.exit_code, 0);
    assert!(out_c.cleanup_verified);

    // Release job B and verify non-zero exit code preserves cleanup receipt semantics.
    fs::write(&release_b, b"go").unwrap();
    let out_b = t2.join().unwrap().expect("job B completes with exit 7");
    assert_eq!(out_b.exit_code, 7);
    assert!(out_b.cleanup_verified);
    assert_ne!(out_a.slot, out_b.slot);
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn separate_per_job_dirs_prevent_collisions_and_readonly_files_cleaned_nofollow() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let report_dir = root.join("reports");
    fs::create_dir_all(&report_dir).unwrap();
    let release = report_dir.join("release");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
printf "PWD=%s\nHOME=%s\nTMPDIR=%s\nTEMP=%s\nTMP=%s\nCACHE=%s\nRUNNER=%s\nLEAK=%s\n" \
    "$(pwd)" "$HOME" "$TMPDIR" "$TEMP" "$TMP" "$XDG_CACHE_HOME" "$ORBIT_CI_RUNNER_DIR" "${{ORBIT_TEST_LEAK_CANARY:-absent}}" \
    > "{reports}/$ORBIT_CI_RUN_ID.env"
# Write into every per-job dir, including a read-only 0500/0444 tree like Go module caches.
mkdir -p "$ORBIT_CI_WORK_DIR/ro-sub" "$HOME/h" "$TMPDIR/t" "$XDG_CACHE_HOME/c"
echo "secret-work" > "$ORBIT_CI_WORK_DIR/ro-sub/file"
chmod 0444 "$ORBIT_CI_WORK_DIR/ro-sub/file"
chmod 0500 "$ORBIT_CI_WORK_DIR/ro-sub"
echo "h" > "$HOME/h/data"
echo "t" > "$TMPDIR/t/data"
echo "c" > "$XDG_CACHE_HOME/c/data"
touch "{reports}/ready-$ORBIT_CI_RUN_ID"
while [ ! -f "{release}" ]; do sleep 0.02; done
exit 0
"#,
        reports = report_dir.display(),
        release = release.display(),
    );
    let script = write_script(&root, "isolate.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = Arc::new(NativeRunner::with_host(
        &root,
        test_config(&root, script, source),
        host,
    ));

    let r1 = Arc::clone(&runner);
    let t1 = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-iso-1").unwrap();
        r1.execute(sample_assignment("ord-iso-1", "run-iso-1", jit))
    });
    let r2 = Arc::clone(&runner);
    let t2 = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-iso-2").unwrap();
        r2.execute(sample_assignment("ord-iso-2", "run-iso-2", jit))
    });

    wait_for_file(&report_dir.join("ready-run-iso-1"), Duration::from_secs(15));
    wait_for_file(&report_dir.join("ready-run-iso-2"), Duration::from_secs(15));

    // Verify all 5 directories per job exist with 0700 permissions and disjoint paths.
    let mut seen_paths = HashSet::new();
    let mut job_roots = Vec::new();
    for slot in SlotId::ALL {
        let slot_dir = root.join("jobs").join(slot.label());
        let entries: Vec<_> = fs::read_dir(&slot_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "expected 1 job dir in {slot}");
        let job_root = entries[0].clone();
        assert_eq!(
            fs::metadata(&job_root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for sub in ["work", "home", "tmp", "cache", "runner"] {
            let p = job_root.join(sub);
            assert!(p.is_dir(), "missing {}", p.display());
            assert_eq!(
                fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert!(seen_paths.insert(p), "duplicate job subdir");
        }
        job_roots.push(job_root);
    }

    fs::write(&release, b"go").unwrap();
    let out1 = t1.join().unwrap().unwrap();
    let out2 = t2.join().unwrap().unwrap();
    assert!(out1.cleanup_verified);
    assert!(out2.cleanup_verified);

    for job_root in job_roots {
        assert!(
            !job_root.exists(),
            "job root leaked: {}",
            job_root.display()
        );
    }

    let parent_home = std::env::var("HOME").unwrap_or_default();
    let env1 = fs::read_to_string(report_dir.join("run-iso-1.env")).unwrap();
    let env2 = fs::read_to_string(report_dir.join("run-iso-2.env")).unwrap();
    assert!(env1.contains("LEAK=absent"), "{env1}");
    assert!(env2.contains("LEAK=absent"), "{env2}");
    if !parent_home.is_empty() {
        assert!(!env1.contains(&format!("HOME={parent_home}\n")), "{env1}");
        assert!(!env2.contains(&format!("HOME={parent_home}\n")), "{env2}");
    }
    assert_ne!(env1, env2);
}

#[test]
fn private_jit_secret_via_stdin_never_in_argv_initial_env_logs_errors_or_disk() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let canary = "CANARY_JIT_SECRET_987654321_XYZ";
    let jit = ProtectedJitConfig::try_new(canary).unwrap();
    let assignment = sample_assignment("ord-secret-1", "run-secret-1", jit);

    assert!(!format!("{jit:?}").contains(canary));
    assert!(format!("{jit:?}").contains("REDACTED"));
    assert!(!format!("{assignment:?}").contains(canary));

    let marker_dir = root.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let ready = marker_dir.join("ready");
    let release = marker_dir.join("release");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
if printf '%s' "$0 $*" | grep -q "{canary}"; then
    echo "SECRET_IN_ARGV" >&2
    exit 91
fi
if env | grep -q "{canary}"; then
    echo "SECRET_IN_ENV" >&2
    exit 92
fi
IFS= read -r received
if [ "$received" != "{canary}" ]; then
    echo "STDIN_MISMATCH" >&2
    exit 93
fi
echo "stdout-echo:$received"
echo "stderr-echo:$received" >&2
touch "{ready}"
while [ ! -f "{release}" ]; do sleep 0.02; done
exit 0
"#,
        canary = canary,
        ready = ready.display(),
        release = release.display(),
    );
    let script = write_script(&root, "secret_check.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let state_dir = root.join("state");
    let runner = Arc::new(NativeRunner::with_host(
        &state_dir,
        test_config(&root, script, source),
        host,
    ));

    let r = Arc::clone(&runner);
    let handle = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new(canary).unwrap();
        r.execute(sample_assignment("ord-secret-1", "run-secret-1", jit))
    });

    wait_for_file(&ready, Duration::from_secs(15));
    assert_no_file_contains(&state_dir, canary);
    assert_no_file_contains(&root.join("jobs"), canary);

    fs::write(&release, b"go").unwrap();
    let outcome = handle.join().unwrap().expect("secret check succeeds");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.cleanup_verified);
    assert!(
        !outcome.output_tail.contains(canary),
        "{}",
        outcome.output_tail
    );
    assert!(
        outcome.output_tail.contains("[REDACTED]"),
        "{}",
        outcome.output_tail
    );
    assert_no_file_contains(&state_dir, canary);
}

fn assert_no_file_contains(root: &Path, needle: &str) {
    if !root.exists() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let bytes = fs::read(&path).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert!(
                    !text.contains(needle),
                    "secret canary leaked into {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn selective_order_cancellation_kills_only_target_process_group_and_grandchild() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("cancel-gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let release_b = gate_dir.join("release-b");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
if [ "$ORBIT_CI_RUN_ID" = "run-cancel-a" ]; then
    sleep 60 &
    grandchild=$!
    echo "$grandchild" > "{gate}/grandchild-a.pid"
    touch "{gate}/ready-a"
    wait "$grandchild"
else
    touch "{gate}/ready-b"
    while [ ! -f "{release_b}" ]; do sleep 0.02; done
    echo "b-survived"
    exit 0
fi
"#,
        gate = gate_dir.display(),
        release_b = release_b.display(),
    );
    let script = write_script(&root, "cancel.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = Arc::new(NativeRunner::with_host(
        &root,
        test_config(&root, script, source),
        host,
    ));

    // Pre-start fencing: cancel an order before it is delivered.
    assert_eq!(
        runner.cancel_order("ord-fenced-1").unwrap(),
        CancelOrderReply::Fenced
    );
    let jit_fenced = ProtectedJitConfig::try_new("jit-fenced").unwrap();
    let fenced_err = runner
        .execute(sample_assignment(
            "ord-fenced-1",
            "run-fenced-1",
            jit_fenced,
        ))
        .unwrap_err();
    assert_eq!(fenced_err.code(), "operation.cancelled");
    assert!(fenced_err.cleanup_verified());

    // Start overlapping Job A and Job B.
    let r_a = Arc::clone(&runner);
    let t_a = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-a").unwrap();
        r_a.execute(sample_assignment("ord-cancel-a", "run-cancel-a", jit))
    });
    let r_b = Arc::clone(&runner);
    let t_b = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-b").unwrap();
        r_b.execute(sample_assignment("ord-keep-b", "run-keep-b", jit))
    });

    wait_for_file(&gate_dir.join("ready-a"), Duration::from_secs(15));
    wait_for_file(&gate_dir.join("ready-b"), Duration::from_secs(15));
    let grandchild_pid: i32 = fs::read_to_string(gate_dir.join("grandchild-a.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        pid_exists(grandchild_pid),
        "grandchild should be alive before cancel"
    );

    assert_eq!(
        runner.cancel_order("ord-cancel-a").unwrap(),
        CancelOrderReply::Signaled
    );

    let err_a = t_a.join().unwrap().unwrap_err();
    assert_eq!(err_a.code(), "operation.cancelled", "{err_a:?}");
    assert!(err_a.cleanup_verified());
    assert_eq!(err_a.quarantined_slot(), None);
    assert_eq!(err_a.into_action_error().code(), "operation.cancelled");

    assert!(
        wait_until_pid_absent(grandchild_pid, Duration::from_secs(10)),
        "grandchild {grandchild_pid} survived process-group cancel"
    );

    assert_eq!(runner.status().active_count(), 1);
    assert_eq!(runner.status().free_count(), 1);

    fs::write(&release_b, b"go").unwrap();
    let out_b = t_b.join().unwrap().expect("job B survived job A cancel");
    assert_eq!(out_b.exit_code, 0);
    assert!(out_b.cleanup_verified);
    assert!(out_b.output_tail.contains("b-survived"));
    assert_eq!(runner.status().free_count(), 2);

    assert_eq!(
        runner.cancel_order("ord-keep-b").unwrap(),
        CancelOrderReply::Finished
    );
}

#[test]
fn failed_startup_cleans_up_and_releases_slot() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host.mutate(|s| s.fail_spawn = Some("simulated exec failure".into()));
    let runner = NativeRunner::with_host(&root, test_config(&root, script, source), host.clone());

    let jit = ProtectedJitConfig::try_new("jit-fail-start").unwrap();
    let err = runner
        .execute(sample_assignment("ord-start-fail", "run-start-fail", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.runner_start_failed");
    assert!(err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), None);
    assert_eq!(runner.status().free_count(), 2);
    assert!(!root.join("jobs/slot-0/run-start-fail").exists());

    host.mutate(|s| s.fail_spawn = None);
    let jit2 = ProtectedJitConfig::try_new("jit-after-start-fail").unwrap();
    let out = runner
        .execute(sample_assignment("ord-start-ok", "run-start-ok", jit2))
        .unwrap();
    assert_eq!(out.slot, SlotId::Slot0);
    assert_eq!(out.exit_code, 0);
    assert!(out.cleanup_verified);
}

#[test]
fn timeout_kills_sigterm_ignoring_process_group_and_releases_slot() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let pid_file = root.join("timeout-grandchild.pid");
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
trap '' TERM
sleep 60 &
echo "$!" > "{pid_file}"
sleep 60
"#,
        pid_file = pid_file.display()
    );
    let script = write_script(&root, "timeout.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = NativeRunner::with_host(&root, test_config(&root, script, source), host);

    let jit = ProtectedJitConfig::try_new("jit-timeout").unwrap();
    let timeouts = JobTimeouts {
        run: Duration::from_millis(200),
        cleanup: Duration::from_secs(2),
    };
    let started = Instant::now();
    let err = runner
        .execute(JobAssignment {
            order_id: "ord-timeout-1",
            run_id: "run-timeout-1",
            runner_name: "runner-timeout",
            jit_config: jit,
            timeouts,
        })
        .unwrap_err();
    assert_eq!(
        err.code(),
        "ci.runner_timeout",
        "unexpected timeout error: {err}; slots={:?}",
        runner.status()
    );
    assert!(err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), None);
    let max_elapsed = timeouts.run + timeouts.cleanup + Duration::from_secs(13);
    assert!(
        started.elapsed() < max_elapsed,
        "timeout took too long: {:?} (limit {max_elapsed:?})",
        started.elapsed()
    );

    if pid_file.exists() {
        let gpid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_until_pid_absent(gpid, Duration::from_secs(10)),
            "grandchild {gpid} survived timeout SIGKILL"
        );
    }
    assert!(!root.join("jobs/slot-0/run-timeout-1").exists());
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn normal_exit_kills_stray_grandchild_before_release() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let pid_file = root.join("stray-grandchild.pid");
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
sleep 60 >/dev/null 2>&1 &
echo "$!" > "{pid_file}"
echo "leader-exiting-early"
exit 0
"#,
        pid_file = pid_file.display()
    );
    let script = write_script(&root, "stray.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = NativeRunner::with_host(&root, test_config(&root, script, source), host);

    let jit = ProtectedJitConfig::try_new("jit-stray").unwrap();
    let outcome = runner
        .execute(sample_assignment("ord-stray-1", "run-stray-1", jit))
        .unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.cleanup_verified);
    assert!(outcome.output_tail.contains("leader-exiting-early"));

    let gpid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_until_pid_absent(gpid, Duration::from_secs(10)),
        "stray grandchild {gpid} was not killed before slot release"
    );
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn unverified_cleanup_durably_quarantines_slot_across_restart_and_limits_capacity() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("q-gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let release_slot1 = gate_dir.join("release-slot1");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
if [ "$ORBIT_CI_RUN_ID" = "run-hold-slot1" ]; then
    touch "{gate}/ready-slot1"
    while [ ! -f "{release}" ]; do sleep 0.02; done
fi
exit 0
"#,
        gate = gate_dir.display(),
        release = release_slot1.display(),
    );
    let script = write_script(&root, "quarantine.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let state_dir = root.join("state");

    // 1. Force uncertain process-group state during cleanup -> Slot0 must be durably quarantined.
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host.mutate(|s| {
        s.force_inspect_state = Some(ProcessGroupState::Uncertain("simulated EPERM".into()));
    });
    {
        let runner = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let jit1 = ProtectedJitConfig::try_new("jit-q-1").unwrap();
        let err = runner
            .execute(sample_assignment("ord-q-1", "run-q-1", jit1))
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert!(!err.cleanup_verified());
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
        assert!(matches!(
            runner.status().get(SlotId::Slot0),
            SlotStatus::Quarantined { .. }
        ));
    } // drop old controller to release canonical host lock (simulating process exit)

    // 2. Simulate daemon restart while PGID uncertainty still holds: new NativeRunner loads
    //    durable quarantine and startup recovery keeps Slot0 quarantined fail-closed.
    let restarted = Arc::new(NativeRunner::with_host(
        &state_dir,
        test_config(&root, script.clone(), source.clone()),
        host.clone(),
    ));
    let report = restarted.recover_on_startup().unwrap();
    assert!(matches!(
        report.slots[0],
        (
            SlotId::Slot0,
            SlotRecoveryOutcome::RemainedQuarantined { .. }
        )
    ));
    assert_eq!(restarted.status().quarantined_count(), 1);
    assert_eq!(restarted.status().free_count(), 1);

    // 3. While Slot0 cannot yet prove absence (stray runner process still alive at pre-admission),
    //    only Slot1 can run; once Slot1 is active, a 2nd concurrent job cannot clear Slot0 and
    //    waits upstream with SlotsFull { active: 1, quarantined: 1 }.
    host.mutate(|s| {
        s.force_inspect_state = None;
        s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive);
    });
    let r_hold = Arc::clone(&restarted);
    let t_hold = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-hold").unwrap();
        r_hold.execute(sample_assignment("ord-hold-1", "run-hold-slot1", jit))
    });
    wait_for_file(&gate_dir.join("ready-slot1"), Duration::from_secs(15));
    host.mutate(|s| s.force_runner_processes_state = None);

    let jit_blocked = ProtectedJitConfig::try_new("jit-blocked").unwrap();
    let blocked = restarted
        .execute(sample_assignment(
            "ord-blocked-2",
            "run-blocked-2",
            jit_blocked,
        ))
        .unwrap_err();
    assert_eq!(
        blocked,
        ScalesetError::SlotsFull {
            active: 1,
            quarantined: 1,
        }
    );

    fs::write(&release_slot1, b"go").unwrap();
    let hold_out = t_hold.join().unwrap().unwrap();
    assert_eq!(hold_out.slot, SlotId::Slot1);
    assert!(hold_out.cleanup_verified);

    // 4. Explicit quarantine clear succeeds once KnownPgid is absent and dir is removed.
    restarted.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert_eq!(restarted.status().free_count(), 2);

    // 5. Directory removal failure also triggers durable quarantine.
    host.mutate(|s| s.fail_remove_dir = Some("simulated EACCES".into()));
    let jit_dir_fail = ProtectedJitConfig::try_new("jit-dir-fail").unwrap();
    let dir_err = restarted
        .execute(sample_assignment(
            "ord-dir-fail",
            "run-dir-fail",
            jit_dir_fail,
        ))
        .unwrap_err();
    assert_eq!(dir_err.code(), "ci.runner_cleanup_unverified");
    assert!(!dir_err.cleanup_verified());
    assert_eq!(dir_err.quarantined_slot(), Some(SlotId::Slot0));
}

#[test]
fn startup_recovery_handles_active_starting_uncertain_recycled_reboot_corrupt_and_replay() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");

    // Case A: Active leftover real Unix subprocess group on same boot -> safely killed & recovered.
    {
        let state_dir = root.join("case-a-state");
        let jobs_dir = root.join("case-a-jobs");
        let job_dir = jobs_dir.join("slot-0/run-crashed-active");
        fs::create_dir_all(&job_dir).unwrap();
        let store = DurableStore::new(&state_dir);

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
        let mut orphan = cmd.spawn().unwrap();
        let pid = orphan.id();
        let pgid = i32::try_from(pid).unwrap();
        let start_time = local_process_start_time(pid);

        let reaped = Arc::new(AtomicBool::new(false));
        let reaped_flag = Arc::clone(&reaped);
        let reaper = thread::spawn(move || {
            let _ = orphan.wait();
            reaped_flag.store(true, Ordering::Release);
        });

        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-crashed-active".into(),
                    run_id: "run-crashed-active".into(),
                    runner_name: "runner-crash".into(),
                    boot_id: "boot-test-1".into(),
                    pid,
                    pgid,
                    process_start_time: start_time,
                    job_dir: job_dir.clone(),
                    started_at: Utc::now(),
                },
            )
            .unwrap();
        store
            .record_run_started(
                "run-crashed-active",
                "ord-crashed-active",
                "runner-crash",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let mut cfg = test_config(&root, script.clone(), source.clone());
        cfg.jobs_root = jobs_dir;
        let runner = NativeRunner::with_host(&state_dir, cfg, host);

        assert!(matches!(
            runner.status().get(SlotId::Slot0),
            SlotStatus::Quarantined { .. }
        ));

        let report = runner.recover_on_startup().unwrap();
        assert_eq!(
            report.slots[0],
            (
                SlotId::Slot0,
                SlotRecoveryOutcome::RecoveredToFree {
                    run_id: "run-crashed-active".into()
                }
            )
        );
        reaper.join().unwrap();
        assert!(reaped.load(Ordering::Acquire));
        assert!(!job_dir.exists());
        assert_eq!(runner.status().free_count(), 2);

        // Replaying the crashed order is safely refused (at-most-once JIT protection).
        let jit = ProtectedJitConfig::try_new("jit-replay-crashed").unwrap();
        let replay_err = runner
            .execute(sample_assignment("ord-crashed-active", "run-new-id", jit))
            .unwrap_err();
        assert_eq!(replay_err.code(), "ci.scaleset_replay_refused");
        assert_eq!(
            runner.cancel_order("ord-crashed-active").unwrap(),
            CancelOrderReply::Finished
        );
    }

    // Case B: Recycled leader PID (start_time mismatch) -> NEVER signalled, quarantined fail-closed!
    {
        let state_dir = root.join("case-recycled-state");
        let jobs_dir = root.join("case-recycled-jobs");
        let job_dir = jobs_dir.join("slot-0/run-recycled");
        fs::create_dir_all(&job_dir).unwrap();
        let store = DurableStore::new(&state_dir);

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
        let mut unrelated = ChildKillGuard(cmd.spawn().unwrap());
        let pid = unrelated.0.id();
        let pgid = i32::try_from(pid).unwrap();
        let actual_start = local_process_start_time(pid).unwrap_or(100);
        let wrong_recorded_start = actual_start.saturating_add(999_999);

        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-recycled".into(),
                    run_id: "run-recycled".into(),
                    runner_name: "runner-recycled".into(),
                    boot_id: "boot-test-1".into(),
                    pid,
                    pgid,
                    process_start_time: Some(wrong_recorded_start),
                    job_dir,
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let mut cfg = test_config(&root, script.clone(), source.clone());
        cfg.jobs_root = jobs_dir;
        let runner = NativeRunner::with_host(&state_dir, cfg, host.clone());
        let report = runner.recover_on_startup().unwrap();
        assert!(matches!(
            report.slots[0],
            (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
        ));
        assert!(
            host.signaled_pgids().is_empty(),
            "must NEVER signal a recycled leader PID: {:?}",
            host.signaled_pgids()
        );
        // Clean up our test subprocess explicitly (also guarded on panic by `ChildKillGuard`).
        let _ = unrelated.0.kill();
        let _ = unrelated.0.wait();
    }

    // Case C: Active slot with Uncertain PGID ownership -> NEVER signalled, transitions to quarantine.
    {
        let state_dir = root.join("case-c-state");
        let store = DurableStore::new(&state_dir);
        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-uncertain-pgid".into(),
                    run_id: "run-uncertain-pgid".into(),
                    runner_name: "runner-uncertain".into(),
                    boot_id: "boot-test-1".into(),
                    pid: 42424,
                    pgid: 42424,
                    process_start_time: None,
                    job_dir: root.join("case-c-jobs/slot-0/run-uncertain-pgid"),
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| {
            s.force_inspect_state = Some(ProcessGroupState::Uncertain(
                "different uid owns pgid".into(),
            ));
        });
        let runner = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let report = runner.recover_on_startup().unwrap();
        assert!(matches!(
            report.slots[0],
            (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
        ));
        assert!(
            host.signaled_pgids().is_empty(),
            "must never signal uncertain PGID: {:?}",
            host.signaled_pgids()
        );
    }

    // Case D: Active slot from previous boot -> zero signals sent, job_dir removed, slot freed.
    {
        let state_dir = root.join("case-d-state");
        let job_dir = root.join("jobs/slot-0/run-old-boot");
        fs::create_dir_all(&job_dir).unwrap();
        let store = DurableStore::new(&state_dir);
        store
            .record_run_started(
                "run-old-boot",
                "ord-old-boot",
                "runner-old-boot",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();
        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-old-boot".into(),
                    run_id: "run-old-boot".into(),
                    runner_name: "runner-old-boot".into(),
                    boot_id: "boot-previous-0".into(),
                    pid: 99999,
                    pgid: 99999,
                    process_start_time: None,
                    job_dir: job_dir.clone(),
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let runner = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let report = runner.recover_on_startup().unwrap();
        assert_eq!(
            report.slots[0],
            (
                SlotId::Slot0,
                SlotRecoveryOutcome::RecoveredToFree {
                    run_id: "run-old-boot".into()
                }
            )
        );
        assert!(host.signaled_pgids().is_empty());
        assert!(!job_dir.exists());
    }

    // Case E: Replay of already completed order_id or run_id is refused.
    {
        let state_dir = root.join("case-e-state");
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let runner = NativeRunner::with_host(&state_dir, test_config(&root, script, source), host);
        let jit = ProtectedJitConfig::try_new("jit-once-1").unwrap();
        let out = runner
            .execute(sample_assignment("ord-once-1", "run-once-1", jit))
            .unwrap();
        assert_eq!(out.exit_code, 0);

        let err_order = runner
            .execute(sample_assignment("ord-once-1", "run-once-2", jit))
            .unwrap_err();
        assert_eq!(err_order.code(), "ci.scaleset_replay_refused");

        let err_run = runner
            .execute(sample_assignment("ord-once-2", "run-once-1", jit))
            .unwrap_err();
        assert_eq!(err_run.code(), "ci.scaleset_replay_refused");
    }
}

// ---------------------------------------------------------------------------
// New Opus-review safety regression tests
// ---------------------------------------------------------------------------

#[test]
fn two_controller_instances_are_excluded_by_canonical_host_lock_regardless_of_state_dir() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let shared_lock = host_lock_path(&root);
    let script = write_script(&root, "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");

    let state_a = root.join("state-controller-a");
    let state_b = root.join("state-controller-b");

    let host_a = OfflineUnixHost::trusted_macos_arm64(shared_lock.clone());
    let host_b = OfflineUnixHost::trusted_macos_arm64(shared_lock);

    // Controller A acquires canonical host lock on startup recovery.
    let controller_a = NativeRunner::with_host(
        &state_a,
        test_config(&root, script.clone(), source.clone()),
        host_a,
    );
    controller_a.recover_on_startup().unwrap();

    // Controller B uses a COMPLETELY DIFFERENT `state_dir` but shares the canonical host lock:
    // both `recover_on_startup` and `execute` must fail closed immediately.
    let controller_b = NativeRunner::with_host(
        &state_b,
        test_config(&root, script.clone(), source.clone()),
        host_b,
    );
    let rec_err = controller_b.recover_on_startup().unwrap_err();
    assert_eq!(rec_err.code(), "ci.scaleset_lock_held");
    assert!(matches!(rec_err, ScalesetError::HostLockContended(_)));

    let jit = ProtectedJitConfig::try_new("jit-second-ctrl").unwrap();
    let exec_err = controller_b
        .execute(sample_assignment("ord-ctrl-b", "run-ctrl-b", jit))
        .unwrap_err();
    assert_eq!(exec_err.code(), "ci.scaleset_lock_held");

    // Controller A still executes cleanly while holding the lock.
    let out_a = controller_a
        .execute(sample_assignment("ord-ctrl-a", "run-ctrl-a", jit))
        .unwrap();
    assert_eq!(out_a.exit_code, 0);

    // Dropping Controller A releases the canonical lock; Controller B can now recover and run.
    drop(controller_a);
    controller_b.recover_on_startup().unwrap();
    let out_b = controller_b
        .execute(sample_assignment("ord-ctrl-b", "run-ctrl-b", jit))
        .unwrap();
    assert_eq!(out_b.exit_code, 0);
}

#[test]
fn late_startup_recovery_is_refused_and_cannot_kill_active_jobs() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("late-rec-gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let release = gate_dir.join("release");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
touch "{gate}/ready"
while [ ! -f "{release}" ]; do sleep 0.02; done
echo "survived-late-recovery"
exit 0
"#,
        gate = gate_dir.display(),
        release = release.display(),
    );
    let script = write_script(&root, "late.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    ));

    // One-time startup succeeds once, then refuses a second call immediately.
    runner.recover_on_startup().unwrap();
    let second_err = runner.recover_on_startup().unwrap_err();
    assert_eq!(second_err.code(), "ci.scaleset_recovery_refused");

    // Also verify a fresh controller that admitted a job directly refuses late recovery while the
    // job is actively running, without sending ANY signal to the active job.
    drop(runner);
    let fresh_host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let fresh_script = write_script(&root, "late2.sh", &script_body);
    let fresh_source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let fresh = Arc::new(NativeRunner::with_host(
        &root.join("state2"),
        test_config(&root, fresh_script, fresh_source),
        fresh_host.clone(),
    ));

    let r_job = Arc::clone(&fresh);
    let handle = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-live-job").unwrap();
        r_job.execute(sample_assignment("ord-live-1", "run-live-1", jit))
    });
    wait_for_file(&gate_dir.join("ready"), Duration::from_secs(15));

    let late_err = fresh.recover_on_startup().unwrap_err();
    assert_eq!(late_err.code(), "ci.scaleset_recovery_refused");
    assert!(
        fresh_host.signaled_pgids().is_empty(),
        "late recovery must never signal an active job: {:?}",
        fresh_host.signaled_pgids()
    );

    fs::write(&release, b"go").unwrap();
    let out = handle.join().unwrap().expect("active job survived");
    assert_eq!(out.exit_code, 0);
    assert!(out.output_tail.contains("survived-late-recovery"));
}

#[test]
fn starting_and_corrupt_quarantine_cannot_clear_on_same_boot_without_positive_absence_proof() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let state_dir = root.join("starting-q-state");
    let store = DurableStore::new(&state_dir);

    let job_dir_0 = root.join("jobs/slot-0/run-starting");
    fs::create_dir_all(&job_dir_0).unwrap();
    store
        .record_run_started(
            "run-starting",
            "ord-starting",
            "runner-start",
            SlotId::Slot0,
            Utc::now(),
        )
        .unwrap();
    store
        .save_slot(
            SlotId::Slot0,
            &SlotRecord::Starting {
                order_id: "ord-starting".into(),
                run_id: "run-starting".into(),
                runner_name: "runner-start".into(),
                boot_id: "boot-test-1".into(),
                job_dir: job_dir_0.clone(),
                started_at: Utc::now(),
            },
        )
        .unwrap();

    let corrupt_path = store.slot_path(SlotId::Slot1);
    fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
    fs::write(&corrupt_path, b"{not valid json").unwrap();
    let leftover_slot1 = root.join("jobs/slot-1/leftover");
    fs::create_dir_all(&leftover_slot1).unwrap();

    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    // While runner processes may still be alive on the same boot, startup recovery MUST preserve
    // both `Starting` and `Corrupt` slots in durable quarantine.
    host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive));
    let runner =
        NativeRunner::with_host(&state_dir, test_config(&root, script, source), host.clone());
    let report = runner.recover_on_startup().unwrap();
    assert!(matches!(
        report.slots[0],
        (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
    ));
    assert!(matches!(
        report.slots[1],
        (SlotId::Slot1, SlotRecoveryOutcome::Quarantined { .. })
    ));
    assert_eq!(runner.status().quarantined_count(), 2);

    // Same-boot `Starting` quarantine MUST NOT clear while runner processes may be alive or uncertain.
    let err_alive = runner.try_clear_quarantine(SlotId::Slot0).unwrap_err();
    assert_eq!(err_alive.code(), "ci.runner_cleanup_unverified");

    host.mutate(|s| {
        s.force_runner_processes_state =
            Some(RunnerProcessesState::Uncertain("proc scan failed".into()));
    });
    let err_uncertain = runner.try_clear_quarantine(SlotId::Slot0).unwrap_err();
    assert_eq!(err_uncertain.code(), "ci.runner_cleanup_unverified");

    // Corrupt slot quarantine MUST NOT clear while slot-1 dir is non-empty even with zero runner procs.
    host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::None));
    let err_nonempty = runner.try_clear_quarantine(SlotId::Slot1).unwrap_err();
    assert_eq!(err_nonempty.code(), "ci.runner_cleanup_unverified");
    assert_eq!(runner.status().quarantined_count(), 2);

    // Once slot-1 dir is empty AND host-wide runner absence is positively proven, Slot1 clears.
    fs::remove_dir_all(&leftover_slot1).unwrap();
    runner.try_clear_quarantine(SlotId::Slot1).unwrap();
    assert_eq!(runner.status().free_count(), 1);

    // Verified reboot (`boot-test-2` != `boot-test-1`) positively proves prior-boot `Starting`
    // process absence even without host-wide scan returning `None`.
    host.mutate(|s| {
        s.profile.boot_id = "boot-test-2".into();
        s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive);
    });
    runner.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert!(!job_dir_0.exists());
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn escaped_pipe_holder_is_bounded_and_durably_quarantines_slot() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let mut escaped = host.create_detached_helper(&root, "escaped-pipe");

    // Spawn a descendant in a NEW session (`setsid`) so it escapes the job's process group while
    // intentionally keeping stdout open (`close_stdio: false`).
    let spawn_detached = escaped.spawn_and_wait_ready_shell_cmd(false);
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
{spawn_detached}
echo "leader-exiting-with-escaped-pipe-holder"
exit 0
"#,
    );
    let script = write_script(&root, "escaped_pipe.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let runner = NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    );

    let jit = ProtectedJitConfig::try_new("jit-escaped-pipe").unwrap();
    let timeouts = JobTimeouts {
        run: Duration::from_secs(5),
        cleanup: Duration::from_secs(2),
    };
    let started = Instant::now();
    let err = runner
        .execute(JobAssignment {
            order_id: "ord-escaped-1",
            run_id: "run-escaped-1",
            runner_name: "runner-escaped",
            jit_config: jit,
            timeouts,
        })
        .unwrap_err();
    let elapsed = started.elapsed();

    // Must NOT hang on the escaped pipe holder; allow CPU-contention margin above run + cleanup.
    let max_elapsed = timeouts.run + timeouts.cleanup + Duration::from_secs(8);
    assert!(
        elapsed < max_elapsed,
        "escaped pipe holder blocked teardown too long: {elapsed:?} (limit {max_elapsed:?})"
    );
    assert_eq!(err.code(), "ci.runner_cleanup_unverified");
    assert!(!err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
    assert!(matches!(
        runner.status().get(SlotId::Slot0),
        SlotStatus::Quarantined { .. }
    ));
    let escaped_id = escaped
        .verify_identity()
        .expect("escaped pipe holder must still be alive with verified identity");
    assert!(
        host.signaled_pgids()
            .iter()
            .all(|&(pgid, _)| pgid != escaped_id.pgid),
        "must never signal unknown escaped pgid {}: {:?}",
        escaped_id.pgid,
        host.signaled_pgids()
    );

    // Same-boot quarantine clear MUST be refused while the real escaped helper is alive.
    assert!(runner.try_clear_quarantine(SlotId::Slot0).is_err());

    // Cooperatively stop the escaped helper and disarm the guard before drop.
    escaped
        .stop_and_wait(Duration::from_secs(10))
        .expect("cooperatively stop escaped pipe holder");
    assert!(escaped.is_disarmed());
    assert_eq!(escaped.fallback_signals_sent(), 0);
    runner.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn post_reap_alive_pgid_is_never_signalled_and_quarantines_slot() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "quick.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));

    // Simulate a recycled PGID appearing ONLY after child reap.
    host.mutate(|s| s.force_post_reap_inspect_state = Some(ProcessGroupState::OwnedAlive));
    let runner = NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    );
    let jit = ProtectedJitConfig::try_new("jit-post-reap").unwrap();
    let err = runner
        .execute(sample_assignment("ord-post-reap", "run-post-reap", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.runner_cleanup_unverified");
    assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
    // Only the single pre-reap SIGKILL (while leader zombie pinned PGID) may occur; zero post-reap
    // Terminate/Kill loops after reap.
    let signals = host.signaled_pgids();
    assert!(
        signals.iter().all(|(_, s)| *s == ProcessSignal::Kill),
        "post-reap verification must never enter SIGTERM/SIGKILL loop: {signals:?}"
    );
    assert_eq!(
        signals.len(),
        1,
        "expected only 1 pre-reap SIGKILL: {signals:?}"
    );
    host.clear_signaled_pgids();
}

#[test]
fn descriptor_relative_nofollow_refuses_symlinks_in_ancestors_source_and_never_follows_during_cleanup()
 {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let jit = ProtectedJitConfig::try_new("jit-symlink-test").unwrap();

    // 1. Symlink ancestor of runner_entrypoint is refused.
    let real_bin = root.join("real-bin");
    fs::create_dir_all(&real_bin).unwrap();
    let real_script = write_script(&real_bin, "entry.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let link_bin = root.join("link-bin");
    std::os::unix::fs::symlink(&real_bin, &link_bin).unwrap();
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");

    {
        let host = OfflineUnixHost::trusted_macos_arm64(root.join("host-scaleset-anc.lock"));
        let runner = NativeRunner::with_host(
            &root.join("state-anc"),
            test_config(&root, link_bin.join("entry.sh"), source.clone()),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-sym-anc", "run-sym-anc", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_install_untrusted");
    }

    // 2. Symlink inside runner_source_dir is refused.
    {
        let poisoned_source = root.join("poisoned-source");
        fs::create_dir_all(&poisoned_source).unwrap();
        write_script(&poisoned_source, "run.sh", "#!/bin/sh\nexit 0\n");
        std::os::unix::fs::symlink("/etc/hosts", poisoned_source.join("escape-link")).unwrap();
        let host = OfflineUnixHost::trusted_macos_arm64(root.join("host-scaleset-src.lock"));
        let runner = NativeRunner::with_host(
            &root.join("state-src"),
            test_config(&root, real_script.clone(), poisoned_source),
            host,
        );
        let err = runner
            .execute(sample_assignment("ord-sym-src", "run-sym-src", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_install_untrusted");
    }

    // 3. Symlink as `jobs_root` is refused.
    {
        let real_jobs = root.join("real-jobs");
        fs::create_dir_all(&real_jobs).unwrap();
        let link_jobs = root.join("link-jobs");
        std::os::unix::fs::symlink(&real_jobs, &link_jobs).unwrap();
        let host = OfflineUnixHost::trusted_macos_arm64(root.join("host-scaleset-jobs.lock"));
        let mut cfg = test_config(&root, real_script, source.clone());
        cfg.jobs_root = link_jobs;
        let runner = NativeRunner::with_host(&root.join("state-jobs"), cfg, host);
        let err = runner
            .execute(sample_assignment("ord-sym-jobs", "run-sym-jobs", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_install_untrusted");
    }

    // 4. Symlink planted INSIDE a job's work directory pointing to an external read-only sentinel
    //    directory MUST be unlinked without touching, chmodding, or deleting the external target!
    let sentinel_dir = root.join("external-sentinel");
    fs::create_dir_all(&sentinel_dir).unwrap();
    let sentinel_file = sentinel_dir.join("precious.txt");
    fs::write(&sentinel_file, b"do-not-delete").unwrap();
    fs::set_permissions(&sentinel_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let plant_script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
ln -s "{sentinel}" "$ORBIT_CI_WORK_DIR/symlink-to-host"
ln -s "{sentinel_file}" "$ORBIT_CI_WORK_DIR/symlink-to-file"
exit 0
"#,
        sentinel = sentinel_dir.display(),
        sentinel_file = sentinel_file.display(),
    );
    let plant_script = write_script(&root, "plant_symlink.sh", &plant_script_body);
    let host = OfflineUnixHost::trusted_macos_arm64(root.join("host-scaleset-plant.lock"));
    let runner = NativeRunner::with_host(
        &root.join("state-plant"),
        test_config(&root, plant_script, source),
        host,
    );
    let out = runner
        .execute(sample_assignment("ord-plant", "run-plant", jit))
        .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(out.cleanup_verified);

    // External sentinel dir and file must be completely intact with original 0500 mode untouched!
    assert_eq!(
        fs::symlink_metadata(&sentinel_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o500,
        "cleanup must never chmod through a symlink"
    );
    fs::set_permissions(&sentinel_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(fs::read(&sentinel_file).unwrap(), b"do-not-delete");
}

#[test]
fn real_bootstrap_contract_stages_private_per_job_runner_and_runs_absolute_executable() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let report_dir = root.join("stage-reports");
    fs::create_dir_all(&report_dir).unwrap();
    let release = report_dir.join("release");

    // Use the ACTUAL `MACOS_BOOTSTRAP_CONTRACT` verbatim as the entrypoint!
    let bootstrap = write_script(&root, "orbit-ci-macos-bootstrap", MACOS_BOOTSTRAP_CONTRACT);

    // Pinned read-only runner source bundle whose `run.sh` checks:
    // - `ACTIONS_RUNNER_INPUT_JITCONFIG` was exported by bootstrap
    // - `$0` is an absolute path inside `$ORBIT_CI_RUNNER_DIR` (NOT `./run.sh` in empty work dir)
    // - writing `_diag/log` and mutating a file inside its staged runner dir stays per-job only
    let fake_runner = format!(
        r#"#!/bin/sh
set -eu
case "$0" in
    "$ORBIT_CI_RUNNER_DIR"/run.sh) ;;
    *)
        echo "BAD_EXEC_PATH:$0" >&2
        exit 71
        ;;
esac
if [ "$(pwd)" != "$ORBIT_CI_RUNNER_DIR" ]; then
    echo "BAD_PWD:$(pwd)" >&2
    exit 72
fi
if [ -z "${{ACTIONS_RUNNER_INPUT_JITCONFIG:-}}" ]; then
    echo "MISSING_JIT_ENV" >&2
    exit 73
fi
# Mutate private staged copy (simulating Runner 2.339.0 writing _diag/ and local state).
mkdir -p "$ORBIT_CI_RUNNER_DIR/_diag"
echo "$ORBIT_CI_RUN_ID" > "$ORBIT_CI_RUNNER_DIR/_diag/trace.log"
echo "mutated-by-$ORBIT_CI_RUN_ID" > "$ORBIT_CI_RUNNER_DIR/bin/runner.version"
printf "EXEC=%s\nPWD=%s\nVER=%s\n" "$0" "$(pwd)" "$(cat "$ORBIT_CI_RUNNER_DIR/bin/runner.version")" \
    > "{reports}/$ORBIT_CI_RUN_ID.txt"
touch "{reports}/ready-$ORBIT_CI_RUN_ID"
while [ ! -f "{release}" ]; do sleep 0.02; done
echo "staged-ok:$ORBIT_CI_RUN_ID"
exit 0
"#,
        reports = report_dir.display(),
        release = release.display(),
    );
    let source = create_pinned_runner_source(&root, &fake_runner);
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("stage-state"),
        test_config(&root, bootstrap, source.clone()),
        host,
    ));

    let r1 = Arc::clone(&runner);
    let t1 = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-stage-secret-1").unwrap();
        r1.execute(sample_assignment("ord-stage-1", "run-stage-1", jit))
    });
    let r2 = Arc::clone(&runner);
    let t2 = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-stage-secret-2").unwrap();
        r2.execute(sample_assignment("ord-stage-2", "run-stage-2", jit))
    });

    wait_for_file(
        &report_dir.join("ready-run-stage-1"),
        Duration::from_secs(15),
    );
    wait_for_file(
        &report_dir.join("ready-run-stage-2"),
        Duration::from_secs(15),
    );

    // Pinned runner source must remain completely untouched while both jobs mutate their private
    // staged copies concurrently!
    assert_eq!(
        fs::read_to_string(source.join("bin/runner.version")).unwrap(),
        "2.339.0\n"
    );
    assert!(!source.join("_diag").exists());

    fs::write(&release, b"go").unwrap();
    let out1 = t1.join().unwrap().expect("staged job 1 succeeds");
    let out2 = t2.join().unwrap().expect("staged job 2 succeeds");
    assert_eq!(out1.exit_code, 0);
    assert_eq!(out2.exit_code, 0);
    assert!(out1.cleanup_verified);
    assert!(out2.cleanup_verified);
    assert!(out1.output_tail.contains("staged-ok:run-stage-1"));
    assert!(out2.output_tail.contains("staged-ok:run-stage-2"));

    let rep1 = fs::read_to_string(report_dir.join("run-stage-1.txt")).unwrap();
    let rep2 = fs::read_to_string(report_dir.join("run-stage-2.txt")).unwrap();
    assert!(rep1.contains("VER=mutated-by-run-stage-1"), "{rep1}");
    assert!(rep2.contains("VER=mutated-by-run-stage-2"), "{rep2}");
    assert_ne!(rep1, rep2);

    // Pinned source still pristine after cleanup; staged runner dirs removed.
    assert_eq!(
        fs::read_to_string(source.join("bin/runner.version")).unwrap(),
        "2.339.0\n"
    );
    assert!(!root.join("jobs/slot-0/run-stage-1").exists());
    assert!(!root.join("jobs/slot-1/run-stage-1").exists());
    assert!(!root.join("jobs/slot-0/run-stage-2").exists());
    assert!(!root.join("jobs/slot-1/run-stage-2").exists());
}

// ---------------------------------------------------------------------------
// Darwin libproc return-unit, zombie, bounded-retry, and overflow tests
// ---------------------------------------------------------------------------

struct FakeMacosLibproc {
    probe_pgrp: (i32, i32),
    probe_all: (i32, i32),
    /// Per-attempt responses for `proc_listpgrppids(pgid, Some(buf))`: each call pops front (or
    /// repeats last) and writes up to `buf.len()` PIDs, returning `(written_pid_count, errno)`.
    pgrp_batches: Mutex<Vec<Vec<i32>>>,
    /// Per-attempt responses for `proc_listallpids(Some(buf))`.
    all_batches: Mutex<Vec<Vec<i32>>>,
    /// Optional forced raw `(retval, errno)` for `proc_listpgrppids` / `proc_listallpids` reads.
    force_pgrp_read: Option<(i32, i32)>,
    force_all_read: Option<(i32, i32)>,
    /// Observed buffer capacities (in PIDs) passed on each call.
    observed_caps: Mutex<Vec<usize>>,
    /// Observed `(pid, lookup)` calls made to `proc_bsdinfo`.
    observed_bsdinfo_calls: Mutex<Vec<(i32, MacosBsdInfoLookup)>>,
    /// Per-PID `PROC_PIDTBSDINFO` lookup table. Entries with `from_zombref` or `MACOS_SZOMB`
    /// return `NotFound` for `LiveOnly` (`arg = 0`) and `Ok` for `IncludeZombref` (`arg = 1`),
    /// matching Apple XNU `proc_find` vs `proc_find_zombref`.
    infos: std::collections::HashMap<i32, Result<MacosBsdInfo, MacosPidInfoError>>,
    /// Result of `kill(-pgid, 0)`.
    kill_zero: Result<(), i32>,
}

impl FakeMacosLibproc {
    fn new(pgrp_pids: Vec<i32>, all_pids: Vec<i32>, infos: Vec<MacosBsdInfo>) -> Self {
        let probe_pgrp = (i32::try_from(pgrp_pids.len()).unwrap_or(0) + 20, 0);
        let probe_all = (i32::try_from(all_pids.len()).unwrap_or(0) + 20, 0);
        let map = infos
            .into_iter()
            .map(|info| (i32::try_from(info.pid).unwrap(), Ok(info)))
            .collect();
        Self {
            probe_pgrp,
            probe_all,
            pgrp_batches: Mutex::new(vec![pgrp_pids]),
            all_batches: Mutex::new(vec![all_pids]),
            force_pgrp_read: None,
            force_all_read: None,
            observed_caps: Mutex::new(Vec::new()),
            observed_bsdinfo_calls: Mutex::new(Vec::new()),
            infos: map,
            kill_zero: Ok(()),
        }
    }

    fn caps(&self) -> Vec<usize> {
        self.observed_caps.lock().unwrap().clone()
    }

    fn bsdinfo_calls(&self) -> Vec<(i32, MacosBsdInfoLookup)> {
        self.observed_bsdinfo_calls.lock().unwrap().clone()
    }
}

impl MacosProcOps for FakeMacosLibproc {
    fn proc_listpgrppids(&self, _pgid: i32, buf: Option<&mut [i32]>) -> (i32, i32) {
        let Some(slice) = buf else {
            return self.probe_pgrp;
        };
        self.observed_caps.lock().unwrap().push(slice.len());
        if let Some(forced) = self.force_pgrp_read {
            return forced;
        }
        let mut batches = self.pgrp_batches.lock().unwrap();
        let pids = if batches.len() > 1 {
            batches.remove(0)
        } else {
            batches.first().cloned().unwrap_or_default()
        };
        let n = pids.len().min(slice.len());
        slice[..n].copy_from_slice(&pids[..n]);
        // Match Apple `libproc.c`: returns PID count (`numpids / sizeof(int)`), NOT bytes!
        (i32::try_from(n).unwrap_or(i32::MAX), 0)
    }

    fn proc_listallpids(&self, buf: Option<&mut [i32]>) -> (i32, i32) {
        let Some(slice) = buf else {
            return self.probe_all;
        };
        self.observed_caps.lock().unwrap().push(slice.len());
        if let Some(forced) = self.force_all_read {
            return forced;
        }
        let mut batches = self.all_batches.lock().unwrap();
        let pids = if batches.len() > 1 {
            batches.remove(0)
        } else {
            batches.first().cloned().unwrap_or_default()
        };
        let n = pids.len().min(slice.len());
        slice[..n].copy_from_slice(&pids[..n]);
        // Match Apple `libproc.c`: returns PID count (`numpids / sizeof(int)`), NOT bytes!
        (i32::try_from(n).unwrap_or(i32::MAX), 0)
    }

    fn proc_bsdinfo(
        &self,
        pid: i32,
        lookup: MacosBsdInfoLookup,
    ) -> Result<MacosBsdInfo, MacosPidInfoError> {
        self.observed_bsdinfo_calls
            .lock()
            .unwrap()
            .push((pid, lookup));
        match self.infos.get(&pid).cloned() {
            Some(Ok(info)) => {
                let zombref_only = info.from_zombref || info.status == MACOS_SZOMB;
                if lookup == MacosBsdInfoLookup::LiveOnly && zombref_only {
                    Err(MacosPidInfoError::NotFound)
                } else {
                    Ok(info)
                }
            }
            Some(Err(err)) => Err(err),
            None => Err(MacosPidInfoError::NotFound),
        }
    }

    fn kill_pgrp_zero(&self, _pgid: i32) -> Result<(), i32> {
        self.kill_zero
    }
}

fn bsd_info(pid: u32, pgid: u32, uid: u32, status: u32, start_time_usec: u64) -> MacosBsdInfo {
    let is_zombie = status == MACOS_SZOMB;
    MacosBsdInfo {
        pid,
        pgid,
        uid,
        ruid: uid,
        svuid: uid,
        status,
        flags: if is_zombie { MACOS_PROC_FLAG_INEXIT } else { 0 },
        from_zombref: is_zombie,
        start_time_usec,
    }
}

fn exiting_bsd_info(
    pid: u32,
    pgid: u32,
    uid: u32,
    flags: u32,
    from_zombref: bool,
    start_time_usec: u64,
) -> MacosBsdInfo {
    MacosBsdInfo {
        pid,
        pgid,
        uid,
        ruid: uid,
        svuid: uid,
        // XNU keeps `p_stat == SRUN (2)` during `exit1_internal` until moving to `zombproc`.
        status: 2,
        flags,
        from_zombref,
        start_time_usec,
    }
}

#[test]
fn darwin_libproc_handles_1_to_3_pids_and_zombie_leader_with_pid_count_units() {
    // Regression test for Apple `libproc.c` returning PID counts (NOT bytes) from
    // `proc_listpgrppids`: dividing by `sizeof(pid_t) == 4` turned 1, 2, or 3 PIDs into `found = 0`!
    let pgid = 7000;
    let limits = LibprocLimits::pgrp_default();

    // 1 PID (live owned leader) -> OwnedAlive (would have been Uncertain under `/ 4` bug).
    let ops_1_live = FakeMacosLibproc::new(
        vec![7000],
        vec![7000],
        vec![bsd_info(7000, 7000, RUNNER_UID, 2, 10_000)],
    );
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_1_live, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::OwnedAlive
    );

    // 1 PID (zombie leader only, pre-reap live check) -> Absent.
    let ops_1_zomb = FakeMacosLibproc::new(
        vec![7000],
        vec![7000],
        vec![bsd_info(7000, 7000, RUNNER_UID, MACOS_SZOMB, 10_000)],
    );
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_1_zomb, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::Absent
    );
    // Same zombie leader during post-reap / startup recovery (`ignore_zombie_leader = None`) ->
    // OwnedZombieOnly (zombie still pins the PGID until reaped, so not absent yet, and must not
    // be signalled because Darwin `killpg1` returns `EPERM` on zombie-only groups).
    assert_eq!(
        inspect_macos_pgid_owners_with(
            &ops_1_zomb,
            pgid,
            RUNNER_UID,
            None,
            Some((7000, 10_000)),
            limits
        ),
        ProcessGroupState::OwnedZombieOnly
    );

    // 2 PIDs (zombie leader + 1 live grandchild) -> OwnedAlive!
    let ops_2 = FakeMacosLibproc::new(
        vec![7000, 7001],
        vec![7000, 7001],
        vec![
            bsd_info(7000, 7000, RUNNER_UID, MACOS_SZOMB, 10_000),
            bsd_info(7001, 7000, RUNNER_UID, 3, 10_050),
        ],
    );
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_2, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::OwnedAlive
    );

    // 3 PIDs (zombie leader + 2 live grandchildren) -> OwnedAlive!
    let ops_3 = FakeMacosLibproc::new(
        vec![7000, 7001, 7002],
        vec![7000, 7001, 7002],
        vec![
            bsd_info(7000, 7000, RUNNER_UID, MACOS_SZOMB, 10_000),
            bsd_info(7001, 7000, RUNNER_UID, 2, 10_050),
            bsd_info(7002, 7000, RUNNER_UID, 3, 10_060),
        ],
    );
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_3, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::OwnedAlive
    );

    // 3 PIDs where 3rd PID has foreign UID -> fails closed to Uncertain (proves all 3 inspected).
    let ops_3_foreign = FakeMacosLibproc::new(
        vec![7000, 7001, 7002],
        vec![7000, 7001, 7002],
        vec![
            bsd_info(7000, 7000, RUNNER_UID, MACOS_SZOMB, 10_000),
            bsd_info(7001, 7000, RUNNER_UID, 2, 10_050),
            bsd_info(7002, 7000, 501, 3, 10_060),
        ],
    );
    assert!(matches!(
        inspect_macos_pgid_owners_with(&ops_3_foreign, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::Uncertain(_)
    ));

    // Recycled leader PID start time -> Uncertain.
    assert!(matches!(
        inspect_macos_pgid_owners_with(
            &ops_1_live,
            pgid,
            RUNNER_UID,
            None,
            Some((7000, 99_999)),
            limits
        ),
        ProcessGroupState::Uncertain(_)
    ));

    // `proc_pidinfo` short read fails closed to `Uncertain`, while vanished PID (`NotFound`) skips cleanly.
    let mut ops_short = FakeMacosLibproc::new(
        vec![7000, 7001],
        vec![7000, 7001],
        vec![bsd_info(7000, 7000, RUNNER_UID, MACOS_SZOMB, 10_000)],
    );
    ops_short.infos.insert(
        7001,
        Err(MacosPidInfoError::Failed(
            "proc_pidinfo(7001) short read".into(),
        )),
    );
    assert!(matches!(
        inspect_macos_pgid_owners_with(&ops_short, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::Uncertain(_)
    ));
    assert!(matches!(
        inspect_macos_runner_processes_with(
            &ops_short,
            RUNNER_UID,
            &[7000],
            LibprocLimits::all_default()
        ),
        RunnerProcessesState::Uncertain(_)
    ));
    ops_short
        .infos
        .insert(7001, Err(MacosPidInfoError::NotFound));
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_short, pgid, RUNNER_UID, Some(7000), None, limits),
        ProcessGroupState::Absent
    );

    // `proc_listpgrppids` returning 0 with `kill(-pgid, 0) == ESRCH` -> Absent; without ESRCH -> Uncertain.
    let mut ops_zero_esrch = FakeMacosLibproc::new(vec![], vec![], vec![]);
    ops_zero_esrch.probe_pgrp = (0, 0);
    ops_zero_esrch.kill_zero = Err(libc::ESRCH);
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_zero_esrch, pgid, RUNNER_UID, None, None, limits),
        ProcessGroupState::Absent
    );
    ops_zero_esrch.kill_zero = Ok(());
    assert!(matches!(
        inspect_macos_pgid_owners_with(&ops_zero_esrch, pgid, RUNNER_UID, None, None, limits),
        ProcessGroupState::Uncertain(_)
    ));
}

#[test]
fn darwin_libproc_bounded_retry_on_truncation_overflow_and_zero_return_fails_closed() {
    let pgid = 8000;
    let tight = LibprocLimits {
        min_cap: 2,
        headroom: 0,
        max_pids: 8,
        max_attempts: 3,
    };

    // 1. `proc_listpgrppids` buffer fills on attempt 1 (2/2 PIDs -> truncated), retries with
    //    doubled buffer (cap=4) and fits 3 PIDs -> succeeds and inspects all 3!
    let mut ops_retry_ok = FakeMacosLibproc::new(
        vec![],
        vec![],
        vec![
            bsd_info(8000, 8000, RUNNER_UID, MACOS_SZOMB, 1),
            bsd_info(8001, 8000, RUNNER_UID, 2, 2),
            bsd_info(8002, 8000, RUNNER_UID, 2, 3),
        ],
    );
    ops_retry_ok.probe_pgrp = (2, 0);
    *ops_retry_ok.pgrp_batches.lock().unwrap() = vec![vec![8000, 8001], vec![8000, 8001, 8002]];
    assert_eq!(
        inspect_macos_pgid_owners_with(&ops_retry_ok, pgid, RUNNER_UID, Some(8000), None, tight),
        ProcessGroupState::OwnedAlive
    );
    assert_eq!(ops_retry_ok.caps(), vec![2, 4]);

    // 2. `proc_listpgrppids` stays full/truncated through all retries -> fails closed (`Uncertain`).
    let mut ops_trunc = FakeMacosLibproc::new(
        vec![8000, 8001, 8002, 8003, 8004, 8005, 8006, 8007, 8008],
        vec![],
        vec![bsd_info(8000, 8000, RUNNER_UID, MACOS_SZOMB, 1)],
    );
    ops_trunc.probe_pgrp = (2, 0);
    let state =
        inspect_macos_pgid_owners_with(&ops_trunc, pgid, RUNNER_UID, Some(8000), None, tight);
    assert!(
        matches!(state, ProcessGroupState::Uncertain(ref msg) if msg.contains("full/truncated")),
        "expected fail-closed truncation error, got {state:?}"
    );
    assert_eq!(ops_trunc.caps(), vec![2, 4, 8]);

    // 3. Probe overflow (`i32::MAX` or `>= max_pids`) fails closed immediately with zero allocations.
    let mut ops_overflow = FakeMacosLibproc::new(vec![], vec![], vec![]);
    ops_overflow.probe_pgrp = (i32::MAX, 0);
    assert!(matches!(
        inspect_macos_pgid_owners_with(
            &ops_overflow,
            pgid,
            RUNNER_UID,
            None,
            None,
            LibprocLimits::pgrp_default()
        ),
        ProcessGroupState::Uncertain(_)
    ));
    assert!(ops_overflow.caps().is_empty());

    ops_overflow.probe_all = (i32::try_from(LIBPROC_MAX_PIDS).unwrap(), 0);
    assert!(matches!(
        inspect_macos_runner_processes_with(
            &ops_overflow,
            RUNNER_UID,
            &[],
            LibprocLimits::all_default()
        ),
        RunnerProcessesState::Uncertain(_)
    ));

    // 4. `proc_listallpids` returning `0` (Apple `libproc.c` maps kernel `-1` errors to `0`) MUST
    //    fail closed to `Uncertain`, NEVER `RunnerProcessesState::None`!
    let mut ops_all_zero = FakeMacosLibproc::new(vec![], vec![], vec![]);
    ops_all_zero.probe_all = (10, 0);
    ops_all_zero.force_all_read = Some((0, libc::ENOMEM));
    assert!(matches!(
        inspect_macos_runner_processes_with(
            &ops_all_zero,
            RUNNER_UID,
            &[],
            LibprocLimits::all_default()
        ),
        RunnerProcessesState::Uncertain(_)
    ));

    // 5. `proc_listallpids` full/truncated retry catches a UID-503 process beyond initial cap,
    //    and respects `allowed_pgids` accounting!
    let mut ops_all_retry = FakeMacosLibproc::new(
        vec![],
        vec![],
        vec![
            bsd_info(1, 1, 0, 2, 1),
            bsd_info(100, 100, 0, 2, 2),
            bsd_info(9001, 9001, RUNNER_UID, 2, 3),
        ],
    );
    ops_all_retry.probe_all = (2, 0);
    *ops_all_retry.all_batches.lock().unwrap() = vec![vec![1, 100], vec![1, 100, 9001]];
    assert_eq!(
        inspect_macos_runner_processes_with(&ops_all_retry, RUNNER_UID, &[], tight),
        RunnerProcessesState::SomeAlive
    );
    assert_eq!(ops_all_retry.caps(), vec![2, 4]);

    // When 9001's PGID is in `allowed_pgids`, host-wide scan accounts for it and returns `None`;
    // when a detached UID-503 process exists in another PGID (9002), it returns `SomeAlive`.
    let ops_all_allowed = FakeMacosLibproc::new(
        vec![],
        vec![1, 9001],
        vec![
            bsd_info(1, 1, 0, 2, 1),
            bsd_info(9001, 9001, RUNNER_UID, 2, 3),
        ],
    );
    assert_eq!(
        inspect_macos_runner_processes_with(
            &ops_all_allowed,
            RUNNER_UID,
            &[9001],
            LibprocLimits::all_default()
        ),
        RunnerProcessesState::None
    );
    let ops_all_detached = FakeMacosLibproc::new(
        vec![],
        vec![1, 9001, 9002],
        vec![
            bsd_info(1, 1, 0, 2, 1),
            bsd_info(9001, 9001, RUNNER_UID, 2, 3),
            bsd_info(9002, 9002, RUNNER_UID, 2, 4),
        ],
    );
    assert_eq!(
        inspect_macos_runner_processes_with(
            &ops_all_detached,
            RUNNER_UID,
            &[9001],
            LibprocLimits::all_default()
        ),
        RunnerProcessesState::SomeAlive
    );

    // 6. `proc_listallpids` remaining full/truncated after bounded retries fails closed.
    let mut ops_all_trunc = FakeMacosLibproc::new(
        vec![],
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9],
        vec![bsd_info(1, 1, 0, 2, 1)],
    );
    ops_all_trunc.probe_all = (2, 0);
    assert!(matches!(
        inspect_macos_runner_processes_with(&ops_all_trunc, RUNNER_UID, &[], tight),
        RunnerProcessesState::Uncertain(ref msg) if msg.contains("full/truncated")
    ));
}

#[test]
fn fully_detached_setsid_with_closed_pipes_quarantines_without_signalling_unknown_pid() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let mut detached = host.create_detached_helper(&root, "detached-closed");

    // Spawn a fully detached `setsid` descendant that ALSO closes stdin, stdout, and stderr
    // (`</dev/null >/dev/null 2>&1`), so both PGID teardown and pipe-EOF checks look clean.
    let spawn_detached = detached.spawn_and_wait_ready_shell_cmd(true);
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
{spawn_detached}
echo "leader-exited-cleanly-with-detached-daemon"
exit 0
"#,
    );
    let script = write_script(&root, "detached_closed.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let runner = NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    );

    let jit = ProtectedJitConfig::try_new("jit-detached-closed").unwrap();
    let err = runner
        .execute(sample_assignment("ord-detached-1", "run-detached-1", jit))
        .unwrap_err();

    // Must NOT silently produce verified cleanup; must durably quarantine Slot0.
    assert_eq!(err.code(), "ci.runner_cleanup_unverified");
    assert!(!err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
    assert!(matches!(
        runner.status().get(SlotId::Slot0),
        SlotStatus::Quarantined { .. }
    ));

    let detached_id = detached
        .verify_identity()
        .expect("unknown detached helper must still be alive with verified identity");
    // Must NEVER signal the unknown detached PID; it must still be alive.
    assert!(
        detached.is_alive(),
        "unknown detached pid {} must not be signalled",
        detached_id.pid
    );
    assert!(
        host.signaled_pgids()
            .iter()
            .all(|&(pgid, _)| pgid != detached_id.pgid),
        "must never signal unknown detached pgid {}: {:?}",
        detached_id.pgid,
        host.signaled_pgids()
    );

    // Same-boot quarantine clear MUST be refused while the detached process is alive.
    let clear_err = runner.try_clear_quarantine(SlotId::Slot0).unwrap_err();
    assert_eq!(clear_err.code(), "ci.runner_cleanup_unverified");

    // Once the detached process stops cooperatively, positive absence allows safe recovery.
    detached
        .stop_and_wait(Duration::from_secs(10))
        .expect("cooperatively stop detached helper");
    assert!(detached.is_disarmed());
    assert_eq!(detached.fallback_signals_sent(), 0);
    runner.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert_eq!(runner.status().free_count(), 2);

    // Host-wide scan uncertainty during cleanup also fails closed and quarantines the slot.
    let clean_script = write_script(
        &root,
        "clean_uncertain.sh",
        "#!/bin/sh\nIFS= read -r _\nexit 0\n",
    );
    let clean_source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    drop(runner);
    let unc_host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    unc_host.mutate(|s| {
        s.force_runner_processes_state = Some(RunnerProcessesState::Uncertain(
            "proc_listallpids truncated".into(),
        ));
    });
    let unc_runner = NativeRunner::with_host(
        &root.join("state-uncertain-scan"),
        test_config(&root, clean_script, clean_source),
        unc_host.clone(),
    );
    let jit_unc = ProtectedJitConfig::try_new("jit-uncertain-scan").unwrap();
    let unc_err = unc_runner
        .execute(sample_assignment("ord-unc-scan", "run-unc-scan", jit_unc))
        .unwrap_err();
    assert_eq!(unc_err.code(), "ci.runner_cleanup_unverified");
    assert!(!unc_err.cleanup_verified());
    assert_eq!(unc_err.quarantined_slot(), Some(SlotId::Slot0));
    assert!(unc_runner.try_clear_quarantine(SlotId::Slot0).is_err());
    unc_host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::None));
    unc_runner.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert_eq!(unc_runner.status().free_count(), 2);
}

#[test]
fn overlapping_trusted_jobs_conservatively_quarantine_ambiguous_detached_setsid() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("overlap-detached-gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let release_b = gate_dir.join("release-b");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let mut detached = host.create_detached_helper(&root, "overlap-detached-a");

    let spawn_detached = detached.spawn_and_wait_ready_shell_cmd(true);
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
if [ "$ORBIT_CI_RUN_ID" = "run-det-a" ]; then
{spawn_detached}
    touch "{gate}/ready-a"
    while [ ! -f "{gate}/ready-b" ]; do sleep 0.02; done
    exit 0
else
    touch "{gate}/ready-b"
    while [ ! -f "{release_b}" ]; do sleep 0.02; done
    echo "job-b-finished-cleanly"
    exit 0
fi
"#,
        gate = gate_dir.display(),
        release_b = release_b.display(),
    );
    let script = write_script(&root, "overlap_detached.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    ));

    let r_a = Arc::clone(&runner);
    let t_a = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-det-a").unwrap();
        r_a.execute(sample_assignment("ord-det-a", "run-det-a", jit))
    });
    let r_b = Arc::clone(&runner);
    let t_b = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-det-b").unwrap();
        r_b.execute(sample_assignment("ord-det-b", "run-det-b", jit))
    });

    wait_for_file(&gate_dir.join("ready-a"), Duration::from_secs(15));
    wait_for_file(&gate_dir.join("ready-b"), Duration::from_secs(15));

    // Job A finishes while Job B is still active: conservative accounting sees the detached
    // process outside Job B's pinned PGID and quarantines Job A's slot without signalling the
    // unknown PID or disturbing Job B.
    let err_a = t_a.join().unwrap().unwrap_err();
    assert_eq!(err_a.code(), "ci.runner_cleanup_unverified");
    assert!(!err_a.cleanup_verified());
    let slot_a = err_a.quarantined_slot().expect("Job A slot quarantined");
    assert_eq!(runner.status().active_count(), 1);
    assert_eq!(runner.status().quarantined_count(), 1);

    let detached_id = detached
        .verify_identity()
        .expect("detached helper alive with verified identity");
    assert!(detached.is_alive());

    // Release Job B while the unknown detached process is STILL alive: conservative accounting
    // refuses to free Job B's ambiguous slot either and never signals `detached_id.pgid`.
    fs::write(&release_b, b"go").unwrap();
    let err_b = t_b.join().unwrap().unwrap_err();
    assert_eq!(err_b.code(), "ci.runner_cleanup_unverified");
    assert!(!err_b.cleanup_verified());
    let slot_b = err_b.quarantined_slot().expect("Job B slot quarantined");
    assert_ne!(slot_a, slot_b);
    assert_eq!(runner.status().quarantined_count(), 2);
    assert!(
        host.signaled_pgids()
            .iter()
            .all(|&(pgid, _)| pgid != detached_id.pgid),
        "must never signal unknown detached pgid {}: {:?}",
        detached_id.pgid,
        host.signaled_pgids()
    );

    // Neither slot can clear quarantine while the detached helper is alive.
    assert!(runner.try_clear_quarantine(slot_a).is_err());
    assert!(runner.try_clear_quarantine(slot_b).is_err());

    // Once the detached helper stops cooperatively, both slots recover cleanly.
    detached
        .stop_and_wait(Duration::from_secs(10))
        .expect("cooperatively stop overlap detached helper");
    assert!(detached.is_disarmed());
    assert_eq!(detached.fallback_signals_sent(), 0);
    runner.try_clear_quarantine(slot_a).unwrap();
    runner.try_clear_quarantine(slot_b).unwrap();
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn failed_quarantine_persistence_leaving_active_record_recovers_fail_closed_without_signalling() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("persist-gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let ready = gate_dir.join("ready");
    let release = gate_dir.join("release");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let mut detached = host.create_detached_helper(&root, "persist-fail-detached");

    // Case 1: `slots/` becomes read-only (`0500`) after `Active` is persisted, so
    // `save_slot(Quarantined)` fails leaving `SlotRecord::Active` on disk while `orders/` records
    // `Finished { cleanup_verified: false }`.
    let spawn_detached = detached.spawn_and_wait_ready_shell_cmd(true);
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
{spawn_detached}
touch "{ready}"
while [ ! -f "{release}" ]; do sleep 0.02; done
exit 0
"#,
        ready = ready.display(),
        release = release.display(),
    );
    let script = write_script(&root, "persist_fail.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let state_dir = root.join("state-persist-fail");
    let slots_dir = state_dir.join("scaleset/slots");

    {
        let runner = Arc::new(NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        ));
        let r = Arc::clone(&runner);
        let handle = thread::spawn(move || {
            let jit = ProtectedJitConfig::try_new("jit-persist-fail").unwrap();
            r.execute(sample_assignment("ord-persist-1", "run-persist-1", jit))
        });

        wait_for_file(&ready, Duration::from_secs(15));
        // Confirm `Active` is on disk, then make `slots/` read-only so quarantine persistence fails.
        let store = DurableStore::new(&state_dir);
        assert!(matches!(
            store.load_slot(SlotId::Slot0),
            super::state::SlotLoad::Present(SlotRecord::Active { .. })
        ));
        fs::set_permissions(&slots_dir, fs::Permissions::from_mode(0o500)).unwrap();

        fs::write(&release, b"go").unwrap();
        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert!(!err.cleanup_verified());
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));

        // Slot stays quarantined in memory, while disk STILL holds the stale `Active` record!
        assert!(matches!(
            runner.status().get(SlotId::Slot0),
            SlotStatus::Quarantined { .. }
        ));
        assert!(matches!(
            store.load_slot(SlotId::Slot0),
            super::state::SlotLoad::Present(SlotRecord::Active { .. })
        ));
    } // drop controller (releases canonical host lock; simulates daemon restart)

    // Restore write permissions on `slots/` before restart.
    fs::set_permissions(&slots_dir, fs::Permissions::from_mode(0o700)).unwrap();
    host.clear_signaled_pgids();

    // Restarted controller loads stale `Active` record fail-closed as `UnknownProcessSameBoot`:
    // direct `try_clear_quarantine` MUST refuse while detached process is alive, and
    // `recover_on_startup` MUST quarantine without sending any signal or freeing the slot!
    let restarted = NativeRunner::with_host(
        &state_dir,
        test_config(&root, script.clone(), source.clone()),
        host.clone(),
    );
    assert!(restarted.try_clear_quarantine(SlotId::Slot0).is_err());

    let report = restarted.recover_on_startup().unwrap();
    assert!(matches!(
        report.slots[0],
        (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
    ));
    assert!(
        host.signaled_pgids().is_empty(),
        "stale Active from failed quarantine persistence must never be signalled on recovery: {:?}",
        host.signaled_pgids()
    );
    assert!(restarted.try_clear_quarantine(SlotId::Slot0).is_err());

    // Stop the detached helper cooperatively and disarm the guard; safe recovery now clears cleanly.
    detached
        .stop_and_wait(Duration::from_secs(10))
        .expect("cooperatively stop persist-fail detached helper");
    assert!(detached.is_disarmed());
    assert_eq!(detached.fallback_signals_sent(), 0);
    restarted.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert_eq!(restarted.status().free_count(), 2);

    // Case 2: Even if BOTH `orders/` and `slots/` failed persistence (leaving `Started` + `Active`
    // on disk while an unaccounted runner process is alive), Phase 2 host-wide recovery scan MUST
    // quarantine without freeing the slot or signalling unknown PIDs!
    drop(restarted);
    let state_dir_2 = root.join("state-both-fail");
    let store_2 = DurableStore::new(&state_dir_2);
    let job_dir_2 = root.join("jobs/slot-0/run-both-fail");
    fs::create_dir_all(&job_dir_2).unwrap();
    store_2
        .record_run_started(
            "run-both-fail",
            "ord-both-fail",
            "runner-both-fail",
            SlotId::Slot0,
            Utc::now(),
        )
        .unwrap();
    store_2
        .save_slot(
            SlotId::Slot0,
            &SlotRecord::Active {
                order_id: "ord-both-fail".into(),
                run_id: "run-both-fail".into(),
                runner_name: "runner-both-fail".into(),
                boot_id: "boot-test-1".into(),
                pid: 499_999,
                pgid: 499_999,
                process_start_time: Some(12345),
                job_dir: job_dir_2.clone(),
                started_at: Utc::now(),
            },
        )
        .unwrap();
    let host_2 = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host_2.mutate(|s| {
        s.force_inspect_state = Some(ProcessGroupState::Absent);
        s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive);
    });
    let runner_2 = NativeRunner::with_host(
        &state_dir_2,
        test_config(&root, script, source),
        host_2.clone(),
    );
    let report_2 = runner_2.recover_on_startup().unwrap();
    assert!(matches!(
        report_2.slots[0],
        (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
    ));
    assert!(host_2.signaled_pgids().is_empty());
    assert!(runner_2.try_clear_quarantine(SlotId::Slot0).is_err());

    // Once host-wide absence is positively proved, `try_clear_quarantine` removes `job_dir_2` and frees.
    host_2.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::None));
    runner_2.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert!(!job_dir_2.exists());
    assert_eq!(runner_2.status().free_count(), 2);

    // Case 3: Same-boot `Active` record with `process_start_time: None` whose PGID appears alive
    // MUST NOT be signalled (cannot rule out PID reuse); quarantines fail-closed.
    drop(runner_2);
    let state_dir_3 = root.join("state-no-start-time");
    let store_3 = DurableStore::new(&state_dir_3);
    store_3
        .save_slot(
            SlotId::Slot0,
            &SlotRecord::Active {
                order_id: "ord-no-start".into(),
                run_id: "run-no-start".into(),
                runner_name: "runner-no-start".into(),
                boot_id: "boot-test-1".into(),
                pid: 488_888,
                pgid: 488_888,
                process_start_time: None,
                job_dir: root.join("jobs/slot-0/run-no-start"),
                started_at: Utc::now(),
            },
        )
        .unwrap();
    let host_3 = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host_3.mutate(|s| s.force_inspect_state = Some(ProcessGroupState::OwnedAlive));
    let runner_3 = NativeRunner::with_host(
        &state_dir_3,
        test_config(
            &root,
            write_script(&root, "noop3.sh", "#!/bin/sh\nexit 0\n"),
            create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n"),
        ),
        host_3.clone(),
    );
    let report_3 = runner_3.recover_on_startup().unwrap();
    assert!(matches!(
        report_3.slots[0],
        (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
    ));
    assert!(
        host_3.signaled_pgids().is_empty(),
        "must never signal same-boot PGID without leader start time: {:?}",
        host_3.signaled_pgids()
    );
}

#[test]
fn cancel_order_by_non_lock_holder_is_refused_and_cannot_fence_or_disturb_active_controller() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate_dir = root.join("cancel-lock-gates");
    fs::create_dir_all(&gate_dir).unwrap();
    let release = gate_dir.join("release");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
if [ "$ORBIT_CI_RUN_ID" = "run-held-live" ]; then
    touch "{gate}/ready"
    while [ ! -f "{release}" ]; do sleep 0.02; done
fi
echo "ok:$ORBIT_CI_RUN_ID"
exit 0
"#,
        gate = gate_dir.display(),
        release = release.display(),
    );
    let script = write_script(&root, "cancel_lock.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let shared_lock = host_lock_path(&root);
    let shared_state = root.join("shared-state");

    let host_a = OfflineUnixHost::trusted_macos_arm64(shared_lock.clone());
    let host_b = OfflineUnixHost::trusted_macos_arm64(shared_lock);

    // Controller A acquires canonical host lock on startup recovery.
    let controller_a = Arc::new(NativeRunner::with_host(
        &shared_state,
        test_config(&root, script.clone(), source.clone()),
        host_a,
    ));
    controller_a.recover_on_startup().unwrap();

    // Controller B points at the SAME `state_dir` without holding the host lock: `cancel_order`
    // MUST fail closed with `HostLockContended` and MUST NOT write a `Fenced` ledger record.
    let controller_b =
        NativeRunner::with_host(&shared_state, test_config(&root, script, source), host_b);
    let cancel_err = controller_b
        .cancel_order("ord-not-fenced-by-b")
        .unwrap_err();
    assert_eq!(cancel_err.code(), "ci.scaleset_lock_held");
    assert!(matches!(cancel_err, ScalesetError::HostLockContended(_)));

    // Verify Controller B wrote nothing to the order ledger and Controller A runs the order cleanly.
    let store = DurableStore::new(&shared_state);
    assert!(store.load_order("ord-not-fenced-by-b").unwrap().is_none());

    // Start a live order on Controller A; Controller B attempting `cancel_order` on the live order
    // is also refused with `HostLockContended` and does not disturb the running job.
    let ca = Arc::clone(&controller_a);
    let handle = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-held-live").unwrap();
        ca.execute(sample_assignment("ord-held-live", "run-held-live", jit))
    });
    wait_for_file(&gate_dir.join("ready"), Duration::from_secs(15));

    let live_cancel_err = controller_b.cancel_order("ord-held-live").unwrap_err();
    assert_eq!(live_cancel_err.code(), "ci.scaleset_lock_held");

    fs::write(&release, b"go").unwrap();
    let out_live = handle.join().unwrap().expect("active job undisturbed");
    assert_eq!(out_live.exit_code, 0);
    assert!(out_live.cleanup_verified);

    // And the order Controller B tried to fence still executes cleanly on Controller A.
    let jit2 = ProtectedJitConfig::try_new("jit-not-fenced").unwrap();
    let out_unblocked = controller_a
        .execute(sample_assignment(
            "ord-not-fenced-by-b",
            "run-not-fenced-by-b",
            jit2,
        ))
        .unwrap();
    assert_eq!(out_unblocked.exit_code, 0);
    assert!(out_unblocked.cleanup_verified);
}

/// The slot's verdict depends on the pipe, not on when the drainer thread got to run. The check runs alone in a child
/// process: here a concurrent `fork()` in another test could inherit the write end and keep a closed pipe open.
#[test]
fn a_drainer_stopped_before_it_ran_still_tells_a_closed_pipe_from_a_held_one() {
    const CHILD: &str = "ORBIT_TEST_PIPE_DRAINER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Linux builds this module under another path than macOS. libtest leaves the crate out of a test's name.
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!(
            "{module}::a_drainer_stopped_before_it_ran_still_tells_a_closed_pipe_from_a_held_one"
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env(CHILD, "1")
            .args(["--exact", &name])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "the child exited with {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for held in [false, true] {
        let (read, mut write) = io::pipe().unwrap();
        write.write_all(b"last words").unwrap();
        let holder = held.then_some(write);
        let tail = Arc::new(Mutex::new(BoundedTail::new(64)));
        let (tx, events) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(true));
        spawn_bounded_pipe_drainer(read, Arc::clone(&tail), tx, stop)
            .join()
            .unwrap();
        assert_eq!(
            matches!(events.try_recv(), Ok(WaitEvent::PipeClosed)),
            !held
        );
        assert_eq!(tail.lock().unwrap().take_lossy(), "last words");
        drop(holder);
    }
}

#[test]
fn darwin_zombie_only_and_eperm_signal_race_fail_closed_correctly() {
    let pgid = 7100;
    let limits = LibprocLimits::pgrp_default();

    // 1. Zombie leader + zombie non-leader grandchild -> `OwnedZombieOnly` (not `Absent`, not `OwnedAlive`).
    let ops_zombie_grandchild = FakeMacosLibproc::new(
        vec![7100, 7101],
        vec![7100, 7101],
        vec![
            bsd_info(7100, 7100, RUNNER_UID, MACOS_SZOMB, 10_000),
            bsd_info(7101, 7100, RUNNER_UID, MACOS_SZOMB, 10_050),
        ],
    );
    assert_eq!(
        inspect_macos_pgid_owners_with(
            &ops_zombie_grandchild,
            pgid,
            RUNNER_UID,
            Some(7100),
            None,
            limits,
        ),
        ProcessGroupState::OwnedZombieOnly
    );

    // 2. Zero verified members + `kill(-pgid, 0) == EPERM` MUST fail closed to `Uncertain`, NEVER `Absent`.
    let mut ops_eperm = FakeMacosLibproc::new(vec![], vec![], vec![]);
    ops_eperm.probe_pgrp = (0, 0);
    ops_eperm.kill_zero = Err(libc::EPERM);
    assert!(matches!(
        inspect_macos_pgid_owners_with(&ops_eperm, pgid, RUNNER_UID, None, None, limits),
        ProcessGroupState::Uncertain(_)
    ));

    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "quick.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let jit = ProtectedJitConfig::try_new("jit-zombie-race").unwrap();

    // 3. Pre-reap `OwnedZombieOnly` -> waits passively without sending extra signals until `Absent`.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| {
            s.force_inspect_sequence = vec![
                ProcessGroupState::OwnedZombieOnly,
                ProcessGroupState::OwnedZombieOnly,
                ProcessGroupState::Absent,
            ];
        });
        let runner = NativeRunner::with_host(
            &root.join("state-zombie-wait"),
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let out = runner
            .execute(sample_assignment("ord-zwait", "run-zwait", jit))
            .expect("zombie-only pre-reap clears once reaped");
        assert_eq!(out.exit_code, 0);
        assert!(out.cleanup_verified);
        // Only the single initial pre-reap SIGKILL from `drive_process`; zero signals while `OwnedZombieOnly`.
        assert_eq!(host.signaled_pgids().len(), 1);
    }

    // 4. Pre-reap persistent `OwnedZombieOnly` past deadline -> fails closed and quarantines slot.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.force_inspect_state = Some(ProcessGroupState::OwnedZombieOnly));
        let runner = NativeRunner::with_host(
            &root.join("state-zombie-stuck"),
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let err = runner
            .execute(JobAssignment {
                order_id: "ord-zstuck",
                run_id: "run-zstuck",
                runner_name: "runner-zstuck",
                jit_config: jit,
                timeouts: JobTimeouts {
                    run: Duration::from_secs(5),
                    cleanup: Duration::from_millis(60),
                },
            })
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
        // `try_clear_quarantine` also refuses `OwnedZombieOnly`.
        assert!(runner.try_clear_quarantine(SlotId::Slot0).is_err());
    }

    // 5. `signal_process_group` EPERM race during both `kill_pgid_before_reap` and startup recovery:
    //    - succeeds ONLY if immediate re-inspection proves `Absent`
    //    - fails closed if immediate re-inspection still sees `OwnedAlive` or `Uncertain`
    {
        // Pre-reap Case A: 1st inspect `OwnedAlive` -> loop SIGKILL hits EPERM -> re-inspect `Absent` -> succeeds.
        let host_ok = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host_ok.mutate(|s| {
            s.force_inspect_sequence =
                vec![ProcessGroupState::OwnedAlive, ProcessGroupState::Absent];
            s.fail_signal_sequence = vec![
                None,
                Some("kill(-pgid, 9) failed: Operation not permitted".into()),
            ];
        });
        let runner_ok = NativeRunner::with_host(
            &root.join("state-prereap-eperm-ok"),
            test_config(&root, script.clone(), source.clone()),
            host_ok,
        );
        let out_ok = runner_ok
            .execute(sample_assignment(
                "ord-prereap-eperm-ok",
                "run-prereap-eperm-ok",
                jit,
            ))
            .expect("pre-reap EPERM race recovers when re-inspection proves Absent");
        assert_eq!(out_ok.exit_code, 0);
        assert!(out_ok.cleanup_verified);
        drop(runner_ok);

        // Pre-reap Case B: 1st inspect `OwnedAlive` -> loop SIGKILL hits EPERM -> re-inspect STILL
        // `OwnedAlive` -> MUST fail closed and quarantine!
        let host_fail = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host_fail.mutate(|s| {
            s.force_inspect_sequence =
                vec![ProcessGroupState::OwnedAlive, ProcessGroupState::OwnedAlive];
            s.fail_signal_sequence = vec![
                None,
                Some("kill(-pgid, 9) failed: Operation not permitted".into()),
            ];
        });
        let runner_fail = NativeRunner::with_host(
            &root.join("state-prereap-eperm-fail"),
            test_config(&root, script.clone(), source.clone()),
            host_fail,
        );
        let err_fail = runner_fail
            .execute(sample_assignment(
                "ord-prereap-eperm-fail",
                "run-prereap-eperm-fail",
                jit,
            ))
            .unwrap_err();
        assert_eq!(err_fail.code(), "ci.runner_cleanup_unverified");
        assert_eq!(err_fail.quarantined_slot(), Some(SlotId::Slot0));
        drop(runner_fail);

        // Recovery Case A: `OwnedAlive` -> signal EPERM -> re-inspect `Absent` -> recovers cleanly.
        let rec_state_ok = root.join("state-rec-eperm-ok");
        let rec_dir_ok = root.join("jobs/slot-0/run-rec-eperm-ok");
        fs::create_dir_all(&rec_dir_ok).unwrap();
        let store_ok = DurableStore::new(&rec_state_ok);
        store_ok
            .record_run_started(
                "run-rec-eperm-ok",
                "ord-rec-eperm-ok",
                "runner-rec",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();
        store_ok
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-rec-eperm-ok".into(),
                    run_id: "run-rec-eperm-ok".into(),
                    runner_name: "runner-rec".into(),
                    boot_id: "boot-test-1".into(),
                    pid: 412_345,
                    pgid: 412_345,
                    process_start_time: Some(55_555),
                    job_dir: rec_dir_ok,
                    started_at: Utc::now(),
                },
            )
            .unwrap();
        let rec_host_ok = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        rec_host_ok.mutate(|s| {
            s.force_inspect_sequence =
                vec![ProcessGroupState::OwnedAlive, ProcessGroupState::Absent];
            s.fail_signal_sequence = vec![Some(
                "kill(-412345, 15) failed: Operation not permitted".into(),
            )];
            s.force_runner_processes_state = Some(RunnerProcessesState::None);
        });
        let rec_runner_ok = NativeRunner::with_host(
            &rec_state_ok,
            test_config(&root, script.clone(), source.clone()),
            rec_host_ok,
        );
        let rep_ok = rec_runner_ok.recover_on_startup().unwrap();
        assert_eq!(
            rep_ok.slots[0],
            (
                SlotId::Slot0,
                SlotRecoveryOutcome::RecoveredToFree {
                    run_id: "run-rec-eperm-ok".into(),
                }
            )
        );
        drop(rec_runner_ok);

        // Recovery Case B: `OwnedAlive` -> signal EPERM -> re-inspect STILL `OwnedAlive` -> MUST quarantine!
        let rec_state_fail = root.join("state-rec-eperm-fail");
        let rec_dir_fail = root.join("jobs/slot-0/run-rec-eperm-fail");
        fs::create_dir_all(&rec_dir_fail).unwrap();
        let store_fail = DurableStore::new(&rec_state_fail);
        store_fail
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-rec-eperm-fail".into(),
                    run_id: "run-rec-eperm-fail".into(),
                    runner_name: "runner-rec".into(),
                    boot_id: "boot-test-1".into(),
                    pid: 412_346,
                    pgid: 412_346,
                    process_start_time: Some(55_556),
                    job_dir: rec_dir_fail,
                    started_at: Utc::now(),
                },
            )
            .unwrap();
        let rec_host_fail = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        rec_host_fail.mutate(|s| {
            s.force_inspect_sequence =
                vec![ProcessGroupState::OwnedAlive, ProcessGroupState::OwnedAlive];
            s.fail_signal_sequence = vec![Some(
                "kill(-412346, 15) failed: Operation not permitted".into(),
            )];
        });
        let rec_runner_fail = NativeRunner::with_host(
            &rec_state_fail,
            test_config(&root, script.clone(), source.clone()),
            rec_host_fail,
        );
        let rep_fail = rec_runner_fail.recover_on_startup().unwrap();
        assert!(matches!(
            rep_fail.slots[0],
            (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
        ));
    }

    // 6. Post-reap `OwnedZombieOnly` fails closed and quarantines without signalling.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.force_post_reap_inspect_state = Some(ProcessGroupState::OwnedZombieOnly));
        let runner = NativeRunner::with_host(
            &root.join("state-post-reap-zombie"),
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let err = runner
            .execute(sample_assignment("ord-prz", "run-prz", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
        assert_eq!(host.signaled_pgids().len(), 1);
    }

    // 7. Post-reap transient `Uncertain` (XNU `pgdelete` window where `proc_listpgrppids`
    //    returns 0 while `kill(-pgid, 0)` momentarily returns EPERM) recovers passively once
    //    `Absent` is proven, with zero post-reap signals; persistent `Uncertain` still fails
    //    closed and quarantines the slot.
    {
        let host_ok = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host_ok.mutate(|s| {
            s.force_inspect_sequence = vec![
                ProcessGroupState::Absent,
                ProcessGroupState::Uncertain(
                    "proc_listpgrppids(8537) returned 0 (errno 0) while process group still present"
                        .into(),
                ),
                ProcessGroupState::Absent,
            ];
        });
        let runner_ok = NativeRunner::with_host(
            &root.join("state-post-reap-uncertain-ok"),
            test_config(&root, script.clone(), source.clone()),
            host_ok.clone(),
        );
        let out = runner_ok
            .execute(sample_assignment("ord-pru-ok", "run-pru-ok", jit))
            .expect("transient post-reap Uncertain clears once Absent is proven");
        assert_eq!(out.exit_code, 0);
        assert!(out.cleanup_verified);
        assert_eq!(host_ok.signaled_pgids().len(), 1);
        drop(runner_ok);

        let host_fail = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host_fail.mutate(|s| {
            s.force_post_reap_inspect_state = Some(ProcessGroupState::Uncertain(
                "proc_listpgrppids(8537) returned 0 (errno 0) while process group still present"
                    .into(),
            ));
        });
        let runner_fail = NativeRunner::with_host(
            &root.join("state-post-reap-uncertain-fail"),
            test_config(&root, script, source),
            host_fail.clone(),
        );
        let err = runner_fail
            .execute(sample_assignment("ord-pru-fail", "run-pru-fail", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
        assert_eq!(host_fail.signaled_pgids().len(), 1);
    }
}

#[test]
fn darwin_xnu_exiting_process_classification_and_post_signal_eperm_transitions() {
    let pgid = 7200;
    let limits = LibprocLimits::pgrp_default();

    // 1. `lookup_macos_bsdinfo` probes `LiveOnly` (`arg = 0`) first and falls back to
    //    `IncludeZombref` (`arg = 1`) ONLY on `NotFound` (`ESRCH`).
    {
        let mut ops = FakeMacosLibproc::new(
            vec![7200, 7201, 7202],
            vec![7200, 7201, 7202],
            vec![
                // Live process (`arg = 0` succeeds -> single call, `from_zombref = false`).
                bsd_info(7200, 7200, RUNNER_UID, 2, 20_000),
                // Exiting process (`P_LIST_EXITED` set, `p_stat` still `SRUN = 2`): `arg = 0`
                // returns `ESRCH`, `arg = 1` succeeds via `proc_find_zombref`.
                exiting_bsd_info(7201, 7200, RUNNER_UID, 0, true, 20_010),
                // Process with `P_LEXIT` (`PROC_FLAG_INEXIT`) set before `P_LIST_EXITED`.
                exiting_bsd_info(
                    7202,
                    7200,
                    RUNNER_UID,
                    MACOS_PROC_FLAG_INEXIT,
                    false,
                    20_020,
                ),
            ],
        );
        ops.infos.insert(
            7203,
            Err(MacosPidInfoError::Failed(
                "proc_pidinfo(7203, arg=0) failed: Operation not permitted".into(),
            )),
        );

        let live = lookup_macos_bsdinfo(&ops, 7200).unwrap();
        assert!(!live.from_zombref);
        assert!(!live.is_exiting());

        let zombref_exiting = lookup_macos_bsdinfo(&ops, 7201).unwrap();
        assert!(zombref_exiting.from_zombref);
        assert!(zombref_exiting.is_exiting());
        assert_ne!(zombref_exiting.status, MACOS_SZOMB);

        let inexit_flag = lookup_macos_bsdinfo(&ops, 7202).unwrap();
        assert!(!inexit_flag.from_zombref);
        assert!(inexit_flag.is_exiting());

        // Non-`ESRCH` failure on `LiveOnly` fails closed immediately without `IncludeZombref` fallback.
        assert!(matches!(
            lookup_macos_bsdinfo(&ops, 7203),
            Err(MacosPidInfoError::Failed(_))
        ));

        assert_eq!(
            ops.bsdinfo_calls(),
            vec![
                (7200, MacosBsdInfoLookup::LiveOnly),
                (7201, MacosBsdInfoLookup::LiveOnly),
                (7201, MacosBsdInfoLookup::IncludeZombref),
                (7202, MacosBsdInfoLookup::LiveOnly),
                (7203, MacosBsdInfoLookup::LiveOnly),
            ]
        );
    }

    // 2. Zombie leader (`SZOMB`) + exiting grandchild (`P_LIST_EXITED` via `zombref` with
    //    `p_stat == SRUN`, or `PROC_FLAG_INEXIT` with `p_stat == SRUN`) -> `OwnedZombieOnly`
    //    (prevents spurious `kill(-pgid, SIGKILL) -> EPERM` while never declaring `Absent` early).
    {
        let ops_zombref = FakeMacosLibproc::new(
            vec![7200, 7201],
            vec![7200, 7201],
            vec![
                bsd_info(7200, 7200, RUNNER_UID, MACOS_SZOMB, 20_000),
                exiting_bsd_info(7201, 7200, RUNNER_UID, 0, true, 20_010),
            ],
        );
        assert_eq!(
            inspect_macos_pgid_owners_with(
                &ops_zombref,
                pgid,
                RUNNER_UID,
                Some(7200),
                None,
                limits,
            ),
            ProcessGroupState::OwnedZombieOnly
        );

        let ops_inexit = FakeMacosLibproc::new(
            vec![7200, 7201],
            vec![7200, 7201],
            vec![
                bsd_info(7200, 7200, RUNNER_UID, MACOS_SZOMB, 20_000),
                exiting_bsd_info(
                    7201,
                    7200,
                    RUNNER_UID,
                    MACOS_PROC_FLAG_INEXIT,
                    false,
                    20_010,
                ),
            ],
        );
        assert_eq!(
            inspect_macos_pgid_owners_with(&ops_inexit, pgid, RUNNER_UID, Some(7200), None, limits,),
            ProcessGroupState::OwnedZombieOnly
        );
    }

    // 3. Exiting leader (`P_LIST_EXITED` + `p_stat == SRUN`, not yet `SZOMB`) alone during
    //    pre-reap live check -> `OwnedZombieOnly` (never `Absent` before reaching `SZOMB` and
    //    never `OwnedAlive` so `killpg1` is not spammed into `EPERM`).
    {
        let ops_exiting_leader = FakeMacosLibproc::new(
            vec![7200],
            vec![7200],
            vec![exiting_bsd_info(
                7200,
                7200,
                RUNNER_UID,
                MACOS_PROC_FLAG_INEXIT,
                true,
                20_000,
            )],
        );
        assert_eq!(
            inspect_macos_pgid_owners_with(
                &ops_exiting_leader,
                pgid,
                RUNNER_UID,
                Some(7200),
                None,
                limits,
            ),
            ProcessGroupState::OwnedZombieOnly
        );
        // Post-reap / quarantine-clear (`ignore_zombie_leader = None`) also refuses `Absent`.
        assert_eq!(
            inspect_macos_pgid_owners_with(
                &ops_exiting_leader,
                pgid,
                RUNNER_UID,
                None,
                Some((7200, 20_000)),
                limits,
            ),
            ProcessGroupState::OwnedZombieOnly
        );
    }

    // 4. Ownership and PID-reuse checks STILL fail closed on exiting (`zombref`) members.
    {
        let ops_foreign_exiting = FakeMacosLibproc::new(
            vec![7200, 7201],
            vec![7200, 7201],
            vec![
                bsd_info(7200, 7200, RUNNER_UID, MACOS_SZOMB, 20_000),
                exiting_bsd_info(7201, 7200, 501, MACOS_PROC_FLAG_INEXIT, true, 20_010),
            ],
        );
        assert!(matches!(
            inspect_macos_pgid_owners_with(
                &ops_foreign_exiting,
                pgid,
                RUNNER_UID,
                Some(7200),
                None,
                limits,
            ),
            ProcessGroupState::Uncertain(_)
        ));

        let ops_recycled_exiting = FakeMacosLibproc::new(
            vec![7200],
            vec![7200],
            vec![exiting_bsd_info(
                7200,
                7200,
                RUNNER_UID,
                MACOS_PROC_FLAG_INEXIT,
                true,
                99_999,
            )],
        );
        assert!(matches!(
            inspect_macos_pgid_owners_with(
                &ops_recycled_exiting,
                pgid,
                RUNNER_UID,
                None,
                Some((7200, 20_000)),
                limits,
            ),
            ProcessGroupState::Uncertain(_)
        ));
    }

    // 5. Host-wide runner scan still catches unaccounted exiting (`zombref`-only) processes.
    {
        let ops_host = FakeMacosLibproc::new(
            vec![],
            vec![7299],
            vec![exiting_bsd_info(
                7299,
                7299,
                RUNNER_UID,
                MACOS_PROC_FLAG_INEXIT,
                true,
                20_099,
            )],
        );
        assert_eq!(
            inspect_macos_runner_processes_with(
                &ops_host,
                RUNNER_UID,
                &[],
                LibprocLimits::all_default(),
            ),
            RunnerProcessesState::SomeAlive
        );
    }

    // 6. Runtime transition after signalling: `OwnedAlive` -> `SIGKILL` returns `EPERM` ->
    //    re-inspection observes `OwnedZombieOnly` (exiting) -> waits passively without signalling
    //    again until `Absent` (and still fails closed if `OwnedZombieOnly` persists past deadline).
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "quick.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let jit = ProtectedJitConfig::try_new("jit-exiting-transition").unwrap();

    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| {
            s.force_inspect_sequence = vec![
                ProcessGroupState::OwnedAlive,
                ProcessGroupState::OwnedZombieOnly,
                ProcessGroupState::OwnedZombieOnly,
                ProcessGroupState::Absent,
            ];
            s.fail_signal_sequence = vec![
                None,
                Some("kill(-pgid, 9) failed: Operation not permitted".into()),
            ];
        });
        let runner = NativeRunner::with_host(
            &root.join("state-eperm-to-exiting-ok"),
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let out = runner
            .execute(sample_assignment(
                "ord-eperm-exit-ok",
                "run-eperm-exit-ok",
                jit,
            ))
            .expect("EPERM followed by OwnedZombieOnly -> Absent must recover cleanly");
        assert_eq!(out.exit_code, 0);
        assert!(out.cleanup_verified);
        // 1 initial pre-reap SIGKILL + 1 loop SIGKILL (EPERM); zero signals while `OwnedZombieOnly`.
        assert_eq!(host.signaled_pgids().len(), 2);
    }

    // 6b. Pre-reap `OwnedAlive` -> `EPERM` -> persistent `OwnedZombieOnly` past deadline -> fails closed.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| {
            s.force_inspect_sequence = vec![ProcessGroupState::OwnedAlive];
            s.force_inspect_state = Some(ProcessGroupState::OwnedZombieOnly);
            s.fail_signal_sequence = vec![
                None,
                Some("kill(-pgid, 9) failed: Operation not permitted".into()),
            ];
        });
        let runner = NativeRunner::with_host(
            &root.join("state-eperm-to-exiting-stuck"),
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let err = runner
            .execute(JobAssignment {
                order_id: "ord-eperm-exit-stuck",
                run_id: "run-eperm-exit-stuck",
                runner_name: "runner-eperm-exit-stuck",
                jit_config: jit,
                timeouts: JobTimeouts {
                    run: Duration::from_secs(5),
                    cleanup: Duration::from_millis(60),
                },
            })
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
        assert_eq!(host.signaled_pgids().len(), 2);
    }

    // 6c. Startup recovery `OwnedAlive` -> signal `EPERM` -> `OwnedZombieOnly` -> `Absent` recovers
    //     cleanly without re-signalling while exiting/zombie.
    {
        let rec_state = root.join("state-rec-eperm-exiting");
        let rec_dir = root.join("jobs/slot-0/run-rec-eperm-exiting");
        fs::create_dir_all(&rec_dir).unwrap();
        let store = DurableStore::new(&rec_state);
        store
            .record_run_started(
                "run-rec-eperm-exiting",
                "ord-rec-eperm-exiting",
                "runner-rec",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();
        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Active {
                    order_id: "ord-rec-eperm-exiting".into(),
                    run_id: "run-rec-eperm-exiting".into(),
                    runner_name: "runner-rec".into(),
                    boot_id: "boot-test-1".into(),
                    pid: 412_347,
                    pgid: 412_347,
                    process_start_time: Some(55_557),
                    job_dir: rec_dir,
                    started_at: Utc::now(),
                },
            )
            .unwrap();
        let rec_host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        rec_host.mutate(|s| {
            s.force_inspect_sequence = vec![
                ProcessGroupState::OwnedAlive,
                ProcessGroupState::OwnedZombieOnly,
                ProcessGroupState::OwnedZombieOnly,
                ProcessGroupState::Absent,
            ];
            s.fail_signal_sequence = vec![Some(
                "kill(-412347, 15) failed: Operation not permitted".into(),
            )];
            s.force_runner_processes_state = Some(RunnerProcessesState::None);
        });
        let rec_runner = NativeRunner::with_host(
            &rec_state,
            test_config(&root, script, source.clone()),
            rec_host.clone(),
        );
        let rep = rec_runner.recover_on_startup().unwrap();
        assert_eq!(
            rep.slots[0],
            (
                SlotId::Slot0,
                SlotRecoveryOutcome::RecoveredToFree {
                    run_id: "run-rec-eperm-exiting".into(),
                }
            )
        );
        assert_eq!(rec_host.signaled_pgids().len(), 1);
    }

    // 7. Timed-out job with unverified cleanup preserves secret-free OS cleanup detail on
    //    `ScalesetError::TimedOut` without leaking the JIT config.
    {
        let slow_script = write_script(
            &root,
            "slow_timeout_diag.sh",
            "#!/bin/sh\nIFS= read -r _\nsleep 60\n",
        );
        let secret = "jit-secret-must-not-leak-in-timeout-diag";
        let secret_jit = ProtectedJitConfig::try_new(secret).unwrap();
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| {
            s.force_inspect_sequence =
                vec![ProcessGroupState::OwnedAlive, ProcessGroupState::OwnedAlive];
            s.fail_signal_sequence = vec![
                None,
                None,
                Some("kill(-9999, 9) failed: Operation not permitted (os error 1)".into()),
            ];
        });
        let runner = NativeRunner::with_host(
            &root.join("state-timeout-diag"),
            test_config(&root, slow_script, source),
            host,
        );
        let err = runner
            .execute(JobAssignment {
                order_id: "ord-timeout-diag",
                run_id: "run-timeout-diag",
                runner_name: "runner-timeout-diag",
                jit_config: secret_jit,
                timeouts: JobTimeouts {
                    run: Duration::from_millis(80),
                    cleanup: Duration::from_millis(400),
                },
            })
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert!(!err.cleanup_verified());
        assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
        let rendered = err.to_string();
        assert!(
            rendered.contains("Operation not permitted"),
            "TimedOut display must include safe OS cleanup detail: {rendered}"
        );
        assert!(
            !rendered.contains(secret),
            "TimedOut display must never leak JIT secret"
        );
    }
}

fn spawn_controlled_sentinel(extra_env: Option<(&str, &str)>) -> ChildKillGuard {
    use std::os::unix::process::CommandExt as _;
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "exec sleep 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some((key, val)) = extra_env {
        cmd.env(key, val);
    }
    cmd.process_group(0);
    ChildKillGuard(cmd.spawn().expect("spawn controlled sentinel"))
}

#[test]
fn detached_helper_guard_rejects_stale_and_mismatched_pid_file_against_controlled_sentinel() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));

    let mut sentinel = spawn_controlled_sentinel(None);
    let sentinel_pid = sentinel.id();
    let sentinel_id =
        inspect_local_pid_identity(sentinel_pid).expect("inspect controlled sentinel identity");
    assert!(sentinel.is_alive());

    // Case A: Bare mutable PID file pointing at a live controlled sentinel while `alive.lock` is
    // NOT held -> ignored, never tracked as alive, and never signalled on teardown or drop.
    {
        let mut guard = host.create_detached_helper(&root, "bare-pid-file");
        let tracker = guard.tracker();
        fs::write(guard.identity_path(), format!("{sentinel_pid}\n")).unwrap();
        assert!(guard.verify_identity().is_none());
        assert_eq!(
            host.inspect_runner_processes(RUNNER_UID, &[]),
            RunnerProcessesState::None
        );
        guard.stop_and_wait(Duration::from_millis(200)).unwrap();
        drop(guard);
        assert_eq!(tracker.fallback_signals_sent(), 0);
        assert!(
            sentinel.is_alive(),
            "bare PID file must never kill sentinel"
        );
    }

    // Case B: Stale well-formed identity file (even with matching fixture token) while
    // `alive.lock` is NOT held -> ignored on `Drop` without explicit teardown.
    {
        let guard = host.create_detached_helper(&root, "stale-token-file");
        let tracker = guard.tracker();
        let stale = format!(
            "token={}\npid={sentinel_pid}\npgid={}\n",
            guard.expected_token(),
            sentinel_id.pgid
        );
        fs::write(guard.identity_path(), stale).unwrap();
        assert!(guard.verify_identity().is_none());
        assert_eq!(
            host.inspect_runner_processes(RUNNER_UID, &[]),
            RunnerProcessesState::None
        );
        drop(guard);
        assert_eq!(tracker.fallback_signals_sent(), 0);
        assert!(
            sentinel.is_alive(),
            "stale PID file without kernel lock must never kill sentinel"
        );
    }

    // Case C: Wrong token in identity file even while `alive.lock` IS actively held -> identity
    // verification fails closed and teardown refuses to signal the sentinel.
    {
        let mut guard = host.create_detached_helper(&root, "wrong-token-held-lock");
        let tracker = guard.tracker();
        let held_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(guard.alive_lock_path())
            .unwrap();
        // SAFETY: `held_lock` is a valid open file descriptor.
        assert_eq!(
            unsafe { libc::flock(held_lock.as_raw_fd(), libc::LOCK_EX) },
            0
        );
        fs::write(
            guard.identity_path(),
            format!(
                "token=wrong-token\npid={sentinel_pid}\npgid={}\n",
                sentinel_id.pgid
            ),
        )
        .unwrap();
        assert!(guard.verify_identity().is_none());
        let teardown_res = guard.stop_and_wait(Duration::from_millis(50));
        assert!(teardown_res.is_err());
        drop(guard);
        drop(held_lock);
        assert_eq!(tracker.fallback_signals_sent(), 0);
        assert!(
            sentinel.is_alive(),
            "wrong-token identity file must never kill sentinel"
        );
    }

    // Case D: Direct lifetime-identity check refuses mismatched `start_time` (PID reuse) or
    // mismatched `pgid` without ever calling `libc::kill`.
    let recycled_start = VerifiedProcessIdentity {
        pid: sentinel_pid,
        pgid: sentinel_id.pgid,
        uid: effective_uid(),
        start_time: sentinel_id.start_time.saturating_add(1),
    };
    assert_eq!(
        signal_if_identity_matches(recycled_start),
        VerifiedSignalOutcome::RefusedIdentityMismatch
    );
    let wrong_pgid = VerifiedProcessIdentity {
        pid: sentinel_pid,
        pgid: sentinel_id.pgid.saturating_add(1),
        uid: effective_uid(),
        start_time: sentinel_id.start_time,
    };
    assert_eq!(
        signal_if_identity_matches(wrong_pgid),
        VerifiedSignalOutcome::RefusedIdentityMismatch
    );
    assert!(
        sentinel.is_alive(),
        "mismatched lifetime identity must never kill sentinel"
    );

    // Case E: Once a real detached helper's identity is pinned, mutating `identity.txt` to point
    // at the controlled sentinel (even with the valid token) cannot retarget the guard.
    {
        let mut guard = host.create_detached_helper(&root, "immutable-pin");
        let spawn_detached = guard.spawn_and_wait_ready_shell_cmd(true);
        let script = write_script(
            &root,
            "pin_helper.sh",
            &format!("#!/bin/sh\nset -eu\nIFS= read -r _jit\n{spawn_detached}\nexit 0\n"),
        );
        let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
        let runner = NativeRunner::with_host(
            &root.join("state-immutable-pin"),
            test_config(&root, script, source),
            host.clone(),
        );
        let jit = ProtectedJitConfig::try_new("jit-immutable-pin").unwrap();
        let _ = runner
            .execute(sample_assignment("ord-pin-1", "run-pin-1", jit))
            .unwrap_err();

        let real_id = guard
            .verify_identity()
            .expect("real detached helper identity pinned");
        assert_ne!(real_id.pid, sentinel_pid);

        // Tamper with `identity.txt` after pinning.
        fs::write(
            guard.identity_path(),
            format!(
                "token={}\npid={sentinel_pid}\npgid={}\n",
                guard.expected_token(),
                sentinel_id.pgid
            ),
        )
        .unwrap();
        assert_eq!(
            guard.verify_identity(),
            Some(real_id),
            "pinned identity must remain immutable after identity file mutation"
        );

        guard.stop_and_wait(Duration::from_secs(10)).unwrap();
        assert_eq!(guard.fallback_signals_sent(), 0);
        assert!(
            sentinel.is_alive(),
            "mutated identity file after pinning must never kill sentinel"
        );
    }

    sentinel.stop_and_reap();
}

#[test]
fn detached_helper_guard_explicit_teardown_disarms_drop_and_panic_unwind_cleans_up() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");

    // Case A: Explicit cooperative teardown disarms the guard so `Drop` is a strict no-op even if
    // `identity.txt` is later overwritten with a live sentinel PID.
    {
        let mut sentinel = spawn_controlled_sentinel(None);
        let sentinel_pid = sentinel.id();
        let sentinel_id = inspect_local_pid_identity(sentinel_pid).unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let mut guard = host.create_detached_helper(&root, "explicit-disarm");
        let tracker = guard.tracker();
        let spawn_detached = guard.spawn_and_wait_ready_shell_cmd(true);
        let script = write_script(
            &root,
            "explicit_disarm.sh",
            &format!("#!/bin/sh\nset -eu\nIFS= read -r _jit\n{spawn_detached}\nexit 0\n"),
        );
        let runner = NativeRunner::with_host(
            &root.join("state-explicit-disarm"),
            test_config(&root, script, source.clone()),
            host.clone(),
        );
        let jit = ProtectedJitConfig::try_new("jit-explicit-disarm").unwrap();
        let err = runner
            .execute(sample_assignment("ord-disarm-1", "run-disarm-1", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_unverified");
        assert!(guard.is_alive());
        assert_eq!(
            host.inspect_runner_processes(RUNNER_UID, &[]),
            RunnerProcessesState::SomeAlive
        );

        guard.stop_and_wait(Duration::from_secs(10)).unwrap();
        assert!(guard.is_disarmed());
        assert!(!guard.is_alive());
        assert_eq!(guard.teardown_runs(), 1);
        assert_eq!(guard.fallback_signals_sent(), 0);
        assert_eq!(
            host.inspect_runner_processes(RUNNER_UID, &[]),
            RunnerProcessesState::None
        );

        // Overwrite the identity file with the sentinel PID before dropping the disarmed guard.
        fs::write(
            guard.identity_path(),
            format!(
                "token={}\npid={sentinel_pid}\npgid={}\n",
                guard.expected_token(),
                sentinel_id.pgid
            ),
        )
        .unwrap();
        drop(guard);

        assert_eq!(
            tracker.teardown_runs(),
            1,
            "disarmed guard drop must not re-run teardown"
        );
        assert_eq!(tracker.fallback_signals_sent(), 0);
        assert!(
            sentinel.is_alive(),
            "disarmed guard drop must never disturb sentinel"
        );
        sentinel.stop_and_reap();
    }

    // Case B: Panic unwind before explicit teardown triggers cooperative bounded cleanup in `Drop`.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        let guard = host.create_detached_helper(&root, "panic-unwind");
        let tracker = guard.tracker();
        let spawn_detached = guard.spawn_and_wait_ready_shell_cmd(true);
        let script = write_script(
            &root,
            "panic_unwind.sh",
            &format!("#!/bin/sh\nset -eu\nIFS= read -r _jit\n{spawn_detached}\nexit 0\n"),
        );
        let runner = NativeRunner::with_host(
            &root.join("state-panic-unwind"),
            test_config(&root, script, source),
            host.clone(),
        );

        let unwind_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            let jit = ProtectedJitConfig::try_new("jit-panic-unwind").unwrap();
            let err = runner
                .execute(sample_assignment("ord-panic-1", "run-panic-1", jit))
                .unwrap_err();
            assert_eq!(err.code(), "ci.runner_cleanup_unverified");
            assert!(_guard.is_alive());
            panic!("simulated assertion failure before explicit teardown");
        }));

        assert!(unwind_result.is_err(), "expected simulated test panic");
        assert!(
            !tracker.is_alive_lock_held(),
            "panic unwind Drop must cooperatively stop detached helper"
        );
        assert_eq!(tracker.teardown_runs(), 1);
        assert_eq!(tracker.fallback_signals_sent(), 0);
        assert_eq!(
            host.inspect_runner_processes(RUNNER_UID, &[]),
            RunnerProcessesState::None
        );
    }
}

#[test]
fn fixture_scoped_tracking_ignores_unrelated_processes_and_detects_detached_after_job_dir_cleanup()
{
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let jobs_root = root.join("jobs");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));

    // Spawn an unrelated same-user process whose environment intentionally carries the exact
    // `ORBIT_CI_WORK_DIR=<jobs_root>/...` prefix that broad environment scanning used to match.
    let fake_work_env = format!("{}/slot-0/unrelated-sentinel/work", jobs_root.display());
    let mut unrelated = spawn_controlled_sentinel(Some(("ORBIT_CI_WORK_DIR", &fake_work_env)));
    assert!(unrelated.is_alive());
    assert_eq!(
        host.inspect_runner_processes(RUNNER_UID, &[]),
        RunnerProcessesState::None,
        "fixture-scoped tracking must ignore unrelated same-user processes and never read their env"
    );

    // Run a job that spawns a real detached `setsid` helper (with closed stdio and `chdir("/")`).
    let mut detached = host.create_detached_helper(&root, "post-job-dir-cleanup");
    let spawn_detached = detached.spawn_and_wait_ready_shell_cmd(true);
    let script = write_script(
        &root,
        "detached_post_cleanup.sh",
        &format!("#!/bin/sh\nset -eu\nIFS= read -r _jit\n{spawn_detached}\nexit 0\n"),
    );
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let runner = NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    );

    let jit = ProtectedJitConfig::try_new("jit-post-cleanup").unwrap();
    let err = runner
        .execute(sample_assignment("ord-post-dir-1", "run-post-dir-1", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.runner_cleanup_unverified");
    assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));

    // Remove the job directory while the detached helper is STILL alive, simulating operator or
    // post-run job-directory cleanup. Detached process detection MUST still hold!
    let job_dir = jobs_root.join("slot-0/run-post-dir-1");
    if job_dir.exists() {
        remove_local_job_dir(&job_dir, false).unwrap();
    }
    assert!(
        !job_dir.exists(),
        "job_dir must be removed before post-cleanup check"
    );
    assert!(detached.is_alive());
    assert!(detached.verify_identity().is_some());
    assert_eq!(
        host.inspect_runner_processes(RUNNER_UID, &[]),
        RunnerProcessesState::SomeAlive
    );
    let clear_err = runner.try_clear_quarantine(SlotId::Slot0).unwrap_err();
    assert_eq!(clear_err.code(), "ci.runner_cleanup_unverified");

    // Once the detached helper stops cooperatively, quarantine clears cleanly while the unrelated
    // same-user sentinel remains completely untouched.
    detached.stop_and_wait(Duration::from_secs(10)).unwrap();
    assert!(detached.is_disarmed());
    assert_eq!(detached.fallback_signals_sent(), 0);
    assert_eq!(
        host.inspect_runner_processes(RUNNER_UID, &[]),
        RunnerProcessesState::None
    );
    runner.try_clear_quarantine(SlotId::Slot0).unwrap();
    assert_eq!(runner.status().free_count(), 2);
    assert!(
        unrelated.is_alive(),
        "unrelated same-user sentinel must remain untouched"
    );

    unrelated.stop_and_reap();
}

#[test]
fn test_temp_dir_restores_readonly_fixtures_nofollow_without_touching_external_symlink() {
    let outer = TestTempDir::new();
    let external = outer.path().join("external-sentinel");
    fs::create_dir_all(&external).unwrap();
    let precious = external.join("precious.txt");
    fs::write(&precious, b"intact").unwrap();
    fs::set_permissions(&external, fs::Permissions::from_mode(0o500)).unwrap();

    // Inner `TestTempDir` simulates a panicked test that left read-only `work/ro-sub` (0500) +
    // `file` (0444) AND a symlink pointing at the external `0500` sentinel directory.
    let inner_path = {
        let inner = TestTempDir::new();
        let ro_sub = inner.path().join("work/ro-sub");
        fs::create_dir_all(&ro_sub).unwrap();
        let ro_file = ro_sub.join("file");
        fs::write(&ro_file, b"readonly").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o500)).unwrap();
        std::os::unix::fs::symlink(&external, inner.path().join("work/link-to-external")).unwrap();
        inner.path().to_path_buf()
    };

    // Inner `TestTempDir::drop` restored `work/ro-sub` and removed the entire inner tree cleanly.
    assert!(
        !inner_path.exists(),
        "inner TestTempDir leaked after drop: {}",
        inner_path.display()
    );
    // External sentinel stayed 0500 and its file remained untouched!
    assert_eq!(
        fs::symlink_metadata(&external)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o500
    );
    assert_eq!(fs::read(&precious).unwrap(), b"intact");
}

fn sealed_scaleset_order(
    order_id: &str,
    node: &str,
    params: &serde_json::Value,
    seal: &orbit_proto::seal::SealKey,
) -> orbit_proto::Order {
    orbit_proto::Order::sealed(
        order_id.to_owned(),
        orbit_proto::action::CI_SCALESET_RUN.to_owned(),
        node,
        params,
        Utc::now() + chrono::TimeDelta::minutes(5),
        &seal.public(),
    )
    .unwrap()
}

fn sample_macos_wire_assignment(
    run_id: &str,
    runner_name: &str,
    jit: &str,
    timeout_seconds: u64,
    cleanup_timeout_seconds: u64,
) -> RunAssignment {
    RunAssignment::MacosNative(MacosRunRequest {
        run_id: run_id.to_owned(),
        runner_name: runner_name.to_owned(),
        jit_config: orbit_proto::scaleset::JitConfig::try_new(jit.to_owned()).unwrap(),
        timeout_seconds,
        cleanup_timeout_seconds,
    })
}

fn sample_linux_wire_request(run_id: &str, jit: &str) -> orbit_proto::scaleset::RunRequest {
    orbit_proto::scaleset::RunRequest {
        run_id: run_id.to_owned(),
        container_name: format!("orbit-ci-{run_id}"),
        runner_name: format!("runner-{run_id}"),
        image_alias: "orbit-ci-runner-2.339.0".to_owned(),
        image_fingerprint: "a".repeat(64),
        jit_config: orbit_proto::scaleset::JitConfig::try_new(jit.to_owned()).unwrap(),
        limits: orbit_proto::scaleset::ResourceLimits::default(),
        timeout_seconds: orbit_proto::scaleset::DEFAULT_JOB_TIMEOUT_SECONDS,
        cleanup_timeout_seconds: orbit_proto::scaleset::DEFAULT_CLEANUP_TIMEOUT_SECONDS,
    }
}

#[tokio::test]
async fn shared_assignment_through_disabled_and_untrusted_mac_host_refuses_cleanly() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let journal = crate::journal::Journal::open(&root.join("journal")).unwrap();
    let seal = orbit_proto::seal::SealKey::generate();
    let canary = "DISABLED_MAC_JIT_CANARY_314159";

    // 1. Default production disabled NativeRunner::new refuses sealed shared assignment without
    //    activating/creating privileged lock state or falsely attesting NotCreated.
    let disabled_state = root.join("state-disabled");
    let disabled = NativeRunner::new(&disabled_state, NativeRunnerConfig::default());
    let assignment = sample_macos_wire_assignment(
        "mac-disabled-1",
        "runner-mac-disabled-1",
        canary,
        orbit_proto::scaleset::DEFAULT_JOB_TIMEOUT_SECONDS,
        orbit_proto::scaleset::DEFAULT_CLEANUP_TIMEOUT_SECONDS,
    );
    let params_json = serde_json::to_value(&assignment).unwrap();
    let order = sealed_scaleset_order("ord.mac.disabled.1", "mini", &params_json, &seal);
    let recall = journal.recall(&order.id, &order.kind).unwrap();
    let answered = crate::journal::answer(&journal, "mini", &seal, &order, recall, |mut req| {
        let oid = order.id.clone();
        async move {
            let res = disabled.execute_order_action(&oid, req.id, &mut req.params);
            assert!(req.params.is_null(), "params must be zeroized on execution");
            (res, None::<()>)
        }
    })
    .await
    .unwrap();

    assert!(!answered.result.ok);
    assert_eq!(
        answered.result.error_code.as_deref(),
        Some("ci.macos_native_disabled")
    );
    assert!(
        answered.result.output.is_null(),
        "disabled refusal without canonical ownership must emit no cleanup evidence: {:?}",
        answered.result.output
    );
    assert!(
        !disabled_state.exists(),
        "disabled refusal must not create state directories"
    );

    let journal_text =
        fs::read_to_string(root.join("journal").join("ord.mac.disabled.1.json")).unwrap();
    assert!(!journal_text.contains(canary));
    assert!(!format!("{:?}", answered.result).contains(canary));

    // 2. Enabled but untrusted host refuses with ci.macos_untrusted_host and no evidence without
    //    acquiring canonical host lock or creating state.
    let untrusted_state = root.join("state-untrusted");
    let untrusted = NativeRunner::new(
        &untrusted_state,
        NativeRunnerConfig {
            execution: NativeExecution::Enabled,
            trust: HostTrust::Untrusted,
            ..NativeRunnerConfig::default()
        },
    );
    let order2 = sealed_scaleset_order("ord.mac.untrusted.1", "mini", &params_json, &seal);
    let recall2 = journal.recall(&order2.id, &order2.kind).unwrap();
    let answered2 = crate::journal::answer(&journal, "mini", &seal, &order2, recall2, |mut req| {
        let oid = order2.id.clone();
        async move {
            let res = untrusted.execute_order_action(&oid, req.id, &mut req.params);
            (res, None::<()>)
        }
    })
    .await
    .unwrap();
    assert!(!answered2.result.ok);
    assert_eq!(
        answered2.result.error_code.as_deref(),
        Some("ci.macos_untrusted_host")
    );
    assert!(
        answered2.result.output.is_null(),
        "untrusted refusal without canonical ownership must emit no cleanup evidence: {:?}",
        answered2.result.output
    );
    assert!(
        !untrusted_state.exists(),
        "untrusted refusal must not create state directories"
    );

    // 3. Injected-host disabled/untrusted refusal must NOT create the host lock file either.
    let untouched_lock = root.join("untouched-disabled.lock");
    let disabled_injected = NativeRunner::with_host(
        &root.join("state-disabled-injected"),
        NativeRunnerConfig::default(),
        OfflineUnixHost::trusted_macos_arm64(untouched_lock.clone()),
    );
    let mut injected_params = serde_json::to_value(&assignment).unwrap();
    let injected_res = disabled_injected.execute_order_action(
        "ord.mac.disabled.injected.1",
        uuid::Uuid::new_v4(),
        &mut injected_params,
    );
    assert!(!injected_res.ok);
    assert_eq!(
        injected_res.error_code.as_deref(),
        Some("ci.macos_native_disabled")
    );
    assert!(injected_res.output.is_null());
    assert!(
        !untouched_lock.exists(),
        "disabled refusal must not activate or create host lock file"
    );

    // 4. Order sealed to a different key is refused by Journal::answer before runner executes.
    let wrong_seal = orbit_proto::seal::SealKey::generate();
    let bad_order = sealed_scaleset_order("ord.mac.badkey.1", "mini", &params_json, &wrong_seal);
    let recall3 = journal.recall(&bad_order.id, &bad_order.kind).unwrap();
    let answered3: crate::journal::Answered<()> =
        crate::journal::answer(&journal, "mini", &seal, &bad_order, recall3, |_| async {
            panic!("runner must not execute when sealed order does not open")
        })
        .await
        .unwrap();
    assert!(!answered3.result.ok);
    assert!(answered3.result.output.is_null());
}

#[tokio::test]
async fn shared_assignment_through_injected_mac_host_succeeds_redacts_and_enforces_at_most_once() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let journal = crate::journal::Journal::open(&root.join("journal")).unwrap();
    let seal = orbit_proto::seal::SealKey::generate();

    let canary = "INJECTED_MAC_JIT_CANARY_271828";
    let gh_token = "ghp_0123456789abcdefghijABCDEFGHIJ";
    let bearer_secret = "supersecretbearer987654321";

    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(
        &root,
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             echo \"runner-ok jit=$ACTIONS_RUNNER_INPUT_JITCONFIG\"\n\
             echo \"token={gh_token} Bearer {bearer_secret}\" >&2\n\
             exit 0\n"
        ),
    );
    let host = OfflineUnixHost::trusted_macos_arm64(root.join("host.lock"));
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host,
    ));

    let assignment = sample_macos_wire_assignment("mac-ok-1", "runner-mac-ok-1", canary, 5, 5);
    let params_json = serde_json::to_value(&assignment).unwrap();
    let order = sealed_scaleset_order("ord.mac.ok.1", "mini", &params_json, &seal);

    let runs = Arc::new(AtomicUsize::new(0));
    let recall = journal.recall(&order.id, &order.kind).unwrap();
    assert_eq!(recall, crate::journal::Recall::New);
    let answered = crate::journal::answer(&journal, "mini", &seal, &order, recall, |mut req| {
        let runner = Arc::clone(&runner);
        let runs = Arc::clone(&runs);
        let oid = order.id.clone();
        async move {
            runs.fetch_add(1, Ordering::SeqCst);
            let res = tokio::task::spawn_blocking(move || {
                let out = runner.execute_order_action(&oid, req.id, &mut req.params);
                assert!(req.params.is_null(), "owned params must be zeroized");
                out
            })
            .await
            .unwrap();
            (res, None::<()>)
        }
    })
    .await
    .unwrap();

    assert!(answered.fresh);
    assert!(answered.result.ok, "{:?}", answered.result);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // Receipt parses as RunOutcome::MacosNative with zero invented Incus fields.
    assert_eq!(answered.result.output["target"], "macos_native");
    for forbidden in [
        "container_name",
        "image_alias",
        "image_fingerprint",
        "limits",
    ] {
        assert!(
            answered.result.output.get(forbidden).is_none(),
            "macOS receipt must not invent {forbidden}"
        );
    }
    let outcome: RunOutcome = serde_json::from_value(answered.result.output.clone()).unwrap();
    let common = outcome.common();
    assert!(common.matches_identity(RunTarget::MacosNative, "mac-ok-1", "runner-mac-ok-1"));
    assert_eq!(common.exit_code, 0);
    assert!(common.cleanup_verified);
    assert!(common.output_tail.contains("runner-ok"));

    // Exact JIT canary and credential tokens are absent from output_tail, receipt, and journal.
    let receipt_text = serde_json::to_string(&answered.result).unwrap();
    let journal_text = fs::read_to_string(root.join("journal").join("ord.mac.ok.1.json")).unwrap();
    for secret in [canary, gh_token, bearer_secret] {
        assert!(!common.output_tail.contains(secret), "tail leaked {secret}");
        assert!(!receipt_text.contains(secret), "receipt leaked {secret}");
        assert!(!journal_text.contains(secret), "journal leaked {secret}");
    }
    assert!(common.output_tail.contains(orbit_redact::REDACTED));

    // Redelivery answers from the shared journal without re-running (at-most-once).
    let replay_recall = journal.recall(&order.id, &order.kind).unwrap();
    assert!(matches!(replay_recall, crate::journal::Recall::Answer(_)));
    let replayed: crate::journal::Answered<()> =
        crate::journal::answer(&journal, "mini", &seal, &order, replay_recall, |_| async {
            panic!("redelivered ci.scaleset_run must never re-execute")
        })
        .await
        .unwrap();
    assert!(!replayed.fresh);
    assert_eq!(replayed.result, answered.result);

    // Post-finish cancellation uses existing CancelOrder -> CancelOrderReply::Finished.
    assert_eq!(
        runner
            .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                id: order.id.clone(),
                kind: orbit_proto::action::CI_SCALESET_RUN.into(),
            })
            .unwrap(),
        CancelOrderReply::Finished
    );
}

#[test]
fn shared_assignment_reports_verified_vs_uncertain_cleanup_and_rejects_wrong_target() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(
        &root,
        "#!/bin/sh\n\
         set -eu\n\
         if [ \"$ORBIT_CI_RUN_ID\" = \"mac-timeout-clean\" ]; then\n\
             sleep 30\n\
         fi\n\
         echo \"done\"\n\
         exit 0\n",
    );
    let host = OfflineUnixHost::trusted_macos_arm64(root.join("host.lock"));
    let mut cfg = test_config(&root, script, source);
    cfg.timeout_bounds = TimeoutBounds {
        min_run: Duration::from_secs(1),
        max_run: Duration::from_secs(60),
        min_cleanup: Duration::from_secs(1),
        max_cleanup: Duration::from_secs(60),
    };
    let runner = NativeRunner::with_host(&root.join("state"), cfg, host.clone());

    // 1. Wrong target: flat Linux RunRequest and explicit linux_incus are both rejected without
    //    touching host lock/slots or attaching cleanup evidence.
    let linux_canary = "LINUX_TARGET_SENT_TO_MAC_CANARY_999";
    let linux_req = sample_linux_wire_request("wrong-linux-1", linux_canary);
    let mut flat_linux = serde_json::to_value(&linux_req).unwrap();
    let res_flat =
        runner.execute_order_action("ord.wrong.flat.1", uuid::Uuid::new_v4(), &mut flat_linux);
    assert!(!res_flat.ok);
    assert_eq!(res_flat.error_code.as_deref(), Some(TARGET_MISMATCH_CODE));
    assert!(res_flat.output.is_null());
    assert!(flat_linux.is_null());
    assert!(!format!("{res_flat:?}").contains(linux_canary));

    let mut tagged_linux = serde_json::to_value(&linux_req).unwrap();
    tagged_linux["target"] = serde_json::json!("linux_incus");
    let res_tagged = runner.execute_order_action(
        "ord.wrong.tagged.1",
        uuid::Uuid::new_v4(),
        &mut tagged_linux,
    );
    assert!(!res_tagged.ok);
    assert_eq!(res_tagged.error_code.as_deref(), Some(TARGET_MISMATCH_CODE));
    assert!(res_tagged.output.is_null());
    assert!(tagged_linux.is_null());

    // 2. macos_native payload with invented Incus metadata is rejected as invalid input.
    let mut polluted = serde_json::json!({
        "target": "macos_native",
        "run_id": "mac-polluted-1",
        "runner_name": "runner-mac-polluted-1",
        "container_name": "orbit-ci-forbidden",
        "jit_config": linux_canary,
        "timeout_seconds": 5,
        "cleanup_timeout_seconds": 5,
    });
    let res_polluted =
        runner.execute_order_action("ord.polluted.1", uuid::Uuid::new_v4(), &mut polluted);
    assert!(!res_polluted.ok);
    assert_eq!(
        res_polluted.error_code.as_deref(),
        Some("ci.scaleset_input_invalid")
    );
    assert!(res_polluted.output.is_null());
    assert!(polluted.is_null());
    assert!(!format!("{res_polluted:?}").contains(linux_canary));
    assert_eq!(runner.status().free_count(), 2);

    // 3. Verified-cleanup failure (timeout): emits MacosCleanupEvidence { RemovedAndAbsent }.
    let timeout_assignment =
        sample_macos_wire_assignment("mac-timeout-clean", "runner-mac-timeout", "jit-to-1", 1, 5);
    let mut timeout_params = serde_json::to_value(&timeout_assignment).unwrap();
    let res_timeout = runner.execute_order_action(
        "ord.mac.timeout.1",
        uuid::Uuid::new_v4(),
        &mut timeout_params,
    );
    assert!(!res_timeout.ok);
    assert_eq!(res_timeout.error_code.as_deref(), Some("ci.runner_timeout"));
    let att: CleanupAttestation = serde_json::from_value(res_timeout.output.clone()).unwrap();
    assert_eq!(
        att,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-timeout-clean".into(),
            runner_name: "runner-mac-timeout".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        })
    );
    assert_eq!(runner.status().free_count(), 2);

    // 4. Failed / uncertain cleanup (directory removal failure -> quarantined slot):
    //    emits ci.runner_cleanup_unverified with NO CleanupEvidence (`output.is_null()`).
    host.mutate(|s| s.fail_remove_dir = Some("simulated EBUSY on job_dir removal".into()));
    let dirty_assignment =
        sample_macos_wire_assignment("mac-dirty-1", "runner-mac-dirty", "jit-dirty-1", 5, 5);
    let mut dirty_params = serde_json::to_value(&dirty_assignment).unwrap();
    let res_dirty =
        runner.execute_order_action("ord.mac.dirty.1", uuid::Uuid::new_v4(), &mut dirty_params);
    assert!(!res_dirty.ok);
    assert_eq!(
        res_dirty.error_code.as_deref(),
        Some("ci.runner_cleanup_unverified")
    );
    assert!(
        res_dirty.output.is_null(),
        "failed/uncertain cleanup must emit zero CleanupEvidence: {:?}",
        res_dirty.output
    );
    assert_eq!(runner.status().quarantined_count(), 1);
}

#[test]
fn shared_cancellation_rpc_covers_fenced_signaled_unverified_recovering_and_invalid_id() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let gate = root.join("gate");
    fs::create_dir_all(&gate).unwrap();
    let ready_clean = gate.join("ready-clean");
    let ready_dirty = gate.join("ready-dirty");

    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(
        &root,
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             if [ \"$ORBIT_CI_RUN_ID\" = \"mac-cancel-clean\" ]; then\n\
                 touch \"{}\"\n\
                 sleep 30\n\
             fi\n\
             if [ \"$ORBIT_CI_RUN_ID\" = \"mac-cancel-dirty\" ]; then\n\
                 touch \"{}\"\n\
                 sleep 30\n\
             fi\n\
             exit 0\n",
            ready_clean.display(),
            ready_dirty.display()
        ),
    );
    let host = OfflineUnixHost::trusted_macos_arm64(root.join("host.lock"));
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    ));

    // Invalid order id fails with validation.failed matching rpc::Handler::cancel_order.
    let invalid_err = runner
        .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
            id: "../escape".into(),
            kind: orbit_proto::action::CI_SCALESET_RUN.into(),
        })
        .unwrap_err();
    assert!(
        invalid_err.starts_with("validation.failed:"),
        "{invalid_err}"
    );

    // 1. Pre-start cancel -> Fenced -> subsequent delivery returns operation.cancelled + NotCreated.
    assert_eq!(
        runner
            .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                id: "ord.mac.fenced.1".into(),
                kind: orbit_proto::action::CI_SCALESET_RUN.into(),
            })
            .unwrap(),
        CancelOrderReply::Fenced
    );
    let fenced_assignment =
        sample_macos_wire_assignment("mac-fenced-1", "runner-mac-fenced", "jit-fenced-1", 5, 5);
    let mut fenced_params = serde_json::to_value(&fenced_assignment).unwrap();
    let fenced_res =
        runner.execute_order_action("ord.mac.fenced.1", uuid::Uuid::new_v4(), &mut fenced_params);
    assert!(!fenced_res.ok);
    assert_eq!(
        fenced_res.error_code.as_deref(),
        Some(orbit_proto::rpc::CANCELLED)
    );
    let fenced_att: CleanupAttestation = serde_json::from_value(fenced_res.output).unwrap();
    assert_eq!(
        fenced_att,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-fenced-1".into(),
            runner_name: "runner-mac-fenced".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::NotCreated,
        })
    );

    // 2. In-flight cancel with verified cleanup -> Signaled -> operation.cancelled + RemovedAndAbsent.
    let r_clean = Arc::clone(&runner);
    let t_clean = thread::spawn(move || {
        let a = sample_macos_wire_assignment(
            "mac-cancel-clean",
            "runner-mac-cancel-clean",
            "jit-cancel-clean",
            30,
            5,
        );
        let mut p = serde_json::to_value(&a).unwrap();
        r_clean.execute_order_action("ord.mac.cancel.clean", uuid::Uuid::new_v4(), &mut p)
    });
    wait_for_file(&ready_clean, Duration::from_secs(15));
    assert_eq!(
        runner
            .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                id: "ord.mac.cancel.clean".into(),
                kind: orbit_proto::action::CI_SCALESET_RUN.into(),
            })
            .unwrap(),
        CancelOrderReply::Signaled
    );
    let clean_res = t_clean.join().unwrap();
    assert!(!clean_res.ok);
    assert_eq!(
        clean_res.error_code.as_deref(),
        Some(orbit_proto::rpc::CANCELLED)
    );
    let clean_att: CleanupAttestation = serde_json::from_value(clean_res.output).unwrap();
    assert_eq!(
        clean_att,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-cancel-clean".into(),
            runner_name: "runner-mac-cancel-clean".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        })
    );

    // 3. In-flight cancel when teardown fails -> ci.runner_cleanup_unverified + output.is_null().
    host.mutate(|s| s.fail_remove_dir = Some("simulated cancel cleanup error".into()));
    let r_dirty = Arc::clone(&runner);
    let t_dirty = thread::spawn(move || {
        let a = sample_macos_wire_assignment(
            "mac-cancel-dirty",
            "runner-mac-cancel-dirty",
            "jit-cancel-dirty",
            30,
            5,
        );
        let mut p = serde_json::to_value(&a).unwrap();
        r_dirty.execute_order_action("ord.mac.cancel.dirty", uuid::Uuid::new_v4(), &mut p)
    });
    wait_for_file(&ready_dirty, Duration::from_secs(15));
    assert_eq!(
        runner
            .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                id: "ord.mac.cancel.dirty".into(),
                kind: orbit_proto::action::CI_SCALESET_RUN.into(),
            })
            .unwrap(),
        CancelOrderReply::Signaled
    );
    let dirty_res = t_dirty.join().unwrap();
    assert!(!dirty_res.ok);
    assert_eq!(
        dirty_res.error_code.as_deref(),
        Some("ci.runner_cleanup_unverified")
    );
    assert!(
        dirty_res.output.is_null(),
        "failed cleanup during cancel must emit zero CleanupEvidence"
    );
    assert_eq!(runner.status().quarantined_count(), 1);

    // 4. Interrupted order started in an earlier process lifetime -> CancelOrderReply::Recovering.
    let store = DurableStore::new(&root.join("state"));
    store
        .save_order(
            "ord.mac.recovering.1",
            &LedgerRecord::Started {
                order_id: "ord.mac.recovering.1".into(),
                run_id: "mac-recovering-1".into(),
                runner_name: "runner-recovering-1".into(),
                slot: 0,
                started_at: Utc::now(),
            },
        )
        .unwrap();
    assert_eq!(
        runner
            .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                id: "ord.mac.recovering.1".into(),
                kind: orbit_proto::action::CI_SCALESET_RUN.into(),
            })
            .unwrap(),
        CancelOrderReply::Recovering
    );
}

#[test]
fn evidence_based_attestation_refuses_false_not_created_on_restart_quarantine_duplicates_and_uncertain_state()
 {
    // 0. Bare preflight/SlotsFull ScalesetError variants must never self-attest NotCreated.
    for bare in [
        ScalesetError::Disabled,
        ScalesetError::UntrustedHost,
        ScalesetError::UnsupportedProductionBootstrap("unverified".into()),
        ScalesetError::UnsupportedOs("linux".into()),
        ScalesetError::UnsupportedArch("x86_64".into()),
        ScalesetError::NotHeadless("interactive".into()),
        ScalesetError::InvalidRunnerAccount("missing".into()),
        ScalesetError::UntrustedRunnerInstall("symlink".into()),
        ScalesetError::SlotsFull {
            active: 2,
            quarantined: 0,
        },
        ScalesetError::HostLockContended("held".into()),
        ScalesetError::StateError("io".into()),
        ScalesetError::ReplayRefused {
            code: "ci.scaleset_replay_refused",
            detail: "dup".into(),
        },
    ] {
        assert_eq!(bare.cleanup_disposition(), None, "{bare:?}");
        assert!(!bare.cleanup_verified(), "{bare:?}");
    }

    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");

    // 1. Fresh post-lock preflight refusal on a clean host under canonical ownership proves NotCreated.
    {
        let lock = root.join("ev-fresh.lock");
        let state_dir = root.join("state-fresh");
        let host = OfflineUnixHost::trusted_macos_arm64(lock);
        host.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: RUNNER_UID,
            };
        });
        let runner = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let a = sample_macos_wire_assignment("mac-fresh-1", "runner-fresh-1", "jit-f1", 5, 5);
        let mut p = serde_json::to_value(&a).unwrap();
        let res = runner.execute_order_action("ord.ev.fresh.1", uuid::Uuid::new_v4(), &mut p);
        assert!(!res.ok);
        assert_eq!(res.error_code.as_deref(), Some("ci.macos_not_headless"));
        let att: CleanupAttestation = serde_json::from_value(res.output).unwrap();
        assert_eq!(
            att,
            CleanupAttestation::MacosNative(MacosCleanupEvidence {
                run_id: "mac-fresh-1".into(),
                runner_name: "runner-fresh-1".into(),
                cleanup_verified: true,
                disposition: CleanupDisposition::NotCreated,
            })
        );

        // Symlinked jobs_root cannot verify job dir absence -> original error preserved, no evidence.
        host.mutate(|s| s.profile.session = SessionMode::Headless);
        let real_jobs = root.join("ev-real-jobs");
        fs::create_dir_all(&real_jobs).unwrap();
        let link_jobs = root.join("ev-link-jobs");
        std::os::unix::fs::symlink(&real_jobs, &link_jobs).unwrap();
        let mut bad_cfg = test_config(&root, script.clone(), source.clone());
        bad_cfg.jobs_root = link_jobs;
        let bad_runner = NativeRunner::with_host(
            &root.join("state-bad-jobs"),
            bad_cfg,
            OfflineUnixHost::trusted_macos_arm64(root.join("ev-bad-jobs.lock")),
        );
        let mut p2 = serde_json::to_value(&a).unwrap();
        let res2 =
            bad_runner.execute_order_action("ord.ev.badjobs.1", uuid::Uuid::new_v4(), &mut p2);
        assert!(!res2.ok);
        assert_eq!(
            res2.error_code.as_deref(),
            Some("ci.macos_runner_install_untrusted")
        );
        assert!(res2.output.is_null());
    }

    // 2. Restarted / interrupted assignment redispatched under changed preflight MUST NOT attest NotCreated.
    {
        let state_dir = root.join("state-interrupted");
        let store = DurableStore::new(&state_dir);
        let job_dir = root.join("jobs").join("slot-0").join("mac-int-1");
        store
            .record_run_started(
                "mac-int-1",
                "ord.ev.int.1",
                "runner-int-1",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();
        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Starting {
                    order_id: "ord.ev.int.1".into(),
                    run_id: "mac-int-1".into(),
                    runner_name: "runner-int-1".into(),
                    boot_id: "boot-test-1".into(),
                    job_dir,
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let assignment =
            sample_macos_wire_assignment("mac-int-1", "runner-int-1", "jit-int-1", 5, 5);

        // 2a. Host switched to Disabled after restart: no lock created, original error, zero evidence.
        let lock_dis = root.join("ev-int-dis.lock");
        let mut cfg_dis = test_config(&root, script.clone(), source.clone());
        cfg_dis.execution = NativeExecution::Disabled;
        let runner_dis = NativeRunner::with_host(
            &state_dir,
            cfg_dis,
            OfflineUnixHost::trusted_macos_arm64(lock_dis.clone()),
        );
        let mut p_dis = serde_json::to_value(&assignment).unwrap();
        let res_dis =
            runner_dis.execute_order_action("ord.ev.int.1", uuid::Uuid::new_v4(), &mut p_dis);
        assert!(!res_dis.ok);
        assert_eq!(
            res_dis.error_code.as_deref(),
            Some("ci.macos_native_disabled")
        );
        assert!(res_dis.output.is_null());
        assert!(!lock_dis.exists());

        // 2b. Host switched to NotHeadless after restart (unrecovered Starting slot + Started ledger):
        //     durable duplicate exclusion refuses BEFORE preflight with zero cleanup evidence.
        let host_nh = OfflineUnixHost::trusted_macos_arm64(root.join("ev-int-nh.lock"));
        host_nh.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: RUNNER_UID,
            };
        });
        let runner_nh = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host_nh,
        );
        let mut p_nh = serde_json::to_value(&assignment).unwrap();
        let res_nh =
            runner_nh.execute_order_action("ord.ev.int.1", uuid::Uuid::new_v4(), &mut p_nh);
        assert!(!res_nh.ok);
        assert_eq!(
            res_nh.error_code.as_deref(),
            Some("ci.scaleset_duplicate_order")
        );
        assert!(
            res_nh.output.is_null(),
            "interrupted assignment redispatched under NotHeadless must not attest NotCreated: {:?}",
            res_nh.output
        );

        // 2c. Even if startup recovery cleared the slot (e.g. rebooted Active slot), orders/ + runs/
        //     still record the prior start; redispatch under changed preflight is refused BEFORE
        //     preflight by durable duplicate exclusion and emits zero evidence!
        let state_rec = root.join("state-int-recovered");
        let store_rec = DurableStore::new(&state_rec);
        store_rec
            .record_run_started(
                "mac-rec-1",
                "ord.ev.rec.1",
                "runner-rec-1",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();
        let host_rec = OfflineUnixHost::trusted_macos_arm64(root.join("ev-int-rec.lock"));
        host_rec.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: RUNNER_UID,
            };
        });
        let runner_rec = NativeRunner::with_host(
            &state_rec,
            test_config(&root, script.clone(), source.clone()),
            host_rec,
        );
        runner_rec.recover_on_startup().unwrap();
        assert_eq!(runner_rec.status().free_count(), 2);

        // Same order_id + same run_id, same order_id + new run_id, and new order_id + same run_id:
        for (oid, rid, expected_code) in [
            ("ord.ev.rec.1", "mac-rec-1", "ci.scaleset_interrupted"),
            ("ord.ev.rec.1", "mac-rec-new-run", "ci.scaleset_interrupted"),
            ("ord.ev.rec.new", "mac-rec-1", "ci.scaleset_replay_refused"),
        ] {
            let dup = sample_macos_wire_assignment(rid, "runner-dup", "jit-dup", 5, 5);
            let mut p = serde_json::to_value(&dup).unwrap();
            let res = runner_rec.execute_order_action(oid, uuid::Uuid::new_v4(), &mut p);
            assert!(!res.ok);
            assert_eq!(res.error_code.as_deref(), Some(expected_code));
            assert!(
                res.output.is_null(),
                "historical duplicate ({oid}, {rid}) under changed preflight must emit no evidence"
            );
        }
    }

    // 3. Quarantined assignment redispatch with changed preflight & SlotsFull with quarantine.
    {
        let state_dir = root.join("state-quar");
        let lock = root.join("ev-quar.lock");
        let host = OfflineUnixHost::trusted_macos_arm64(lock);
        host.mutate(|s| s.fail_remove_dir = Some("simulated EBUSY".into()));
        let runner = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let q1 = sample_macos_wire_assignment("mac-q-1", "runner-q-1", "jit-q1", 5, 5);
        let mut pq1 = serde_json::to_value(&q1).unwrap();
        let res_q1 = runner.execute_order_action("ord.ev.q.1", uuid::Uuid::new_v4(), &mut pq1);
        assert_eq!(
            res_q1.error_code.as_deref(),
            Some("ci.runner_cleanup_unverified")
        );
        assert!(res_q1.output.is_null());
        assert_eq!(runner.status().quarantined_count(), 1);

        // Redispatch quarantined assignment under changed preflight -> durable duplicate exclusion
        // refuses BEFORE preflight with zero cleanup evidence.
        host.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: RUNNER_UID,
            };
        });
        let mut pq1_retry = serde_json::to_value(&q1).unwrap();
        let res_q1_retry =
            runner.execute_order_action("ord.ev.q.1", uuid::Uuid::new_v4(), &mut pq1_retry);
        assert_eq!(
            res_q1_retry.error_code.as_deref(),
            Some("ci.scaleset_duplicate_order")
        );
        assert!(res_q1_retry.output.is_null());

        // Quarantine second slot as well so SlotsFull { active: 0, quarantined: 2 } triggers.
        host.mutate(|s| s.profile.session = SessionMode::Headless);
        let q2 = sample_macos_wire_assignment("mac-q-2", "runner-q-2", "jit-q2", 5, 5);
        let mut pq2 = serde_json::to_value(&q2).unwrap();
        let res_q2 = runner.execute_order_action("ord.ev.q.2", uuid::Uuid::new_v4(), &mut pq2);
        assert_eq!(
            res_q2.error_code.as_deref(),
            Some("ci.runner_cleanup_unverified")
        );
        assert_eq!(runner.status().quarantined_count(), 2);

        // Fresh assignment when both slots remain quarantined -> distinct ci.scaleset_quarantined, NO evidence.
        let fresh = sample_macos_wire_assignment("mac-q-fresh", "runner-q-fresh", "jit-qf", 5, 5);
        let mut pf = serde_json::to_value(&fresh).unwrap();
        let res_full_q =
            runner.execute_order_action("ord.ev.q.fresh", uuid::Uuid::new_v4(), &mut pf);
        assert!(!res_full_q.ok);
        assert_eq!(
            res_full_q.error_code.as_deref(),
            Some("ci.scaleset_quarantined")
        );
        assert!(
            res_full_q.output.is_null(),
            "SlotsQuarantined must not attest NotCreated: {:?}",
            res_full_q.output
        );
    }

    // 4. Clean SlotsFull (2 active, 0 quarantined) attests NotCreated for fresh 3rd, while
    //    concurrent duplicate order_id or run_id (with or without changed preflight) emits no evidence.
    {
        let gate_dir = root.join("ev-conc-gates");
        fs::create_dir_all(&gate_dir).unwrap();
        let release = gate_dir.join("release");
        let hold_source = create_pinned_runner_source(
            &root.join("ev-hold-src"),
            &format!(
                "#!/bin/sh\nset -eu\ntouch \"{}/ready-$ORBIT_CI_RUN_ID\"\nwhile [ ! -f \"{}\" ]; do sleep 0.02; done\nexit 0\n",
                gate_dir.display(),
                release.display(),
            ),
        );
        let host = OfflineUnixHost::trusted_macos_arm64(root.join("ev-conc.lock"));
        let runner = Arc::new(NativeRunner::with_host(
            &root.join("state-conc"),
            test_config(&root, script.clone(), hold_source),
            host.clone(),
        ));

        let r1 = Arc::clone(&runner);
        let t1 = thread::spawn(move || {
            let a = sample_macos_wire_assignment("mac-live-1", "runner-live-1", "jit-l1", 30, 5);
            let mut p = serde_json::to_value(&a).unwrap();
            r1.execute_order_action("ord.ev.live.1", uuid::Uuid::new_v4(), &mut p)
        });
        let r2 = Arc::clone(&runner);
        let t2 = thread::spawn(move || {
            let a = sample_macos_wire_assignment("mac-live-2", "runner-live-2", "jit-l2", 30, 5);
            let mut p = serde_json::to_value(&a).unwrap();
            r2.execute_order_action("ord.ev.live.2", uuid::Uuid::new_v4(), &mut p)
        });
        wait_for_file(&gate_dir.join("ready-mac-live-1"), Duration::from_secs(15));
        wait_for_file(&gate_dir.join("ready-mac-live-2"), Duration::from_secs(15));

        // 4a. Clean SlotsFull { active: 2, quarantined: 0 } for fresh 3rd -> NotCreated.
        let third = sample_macos_wire_assignment("mac-live-3", "runner-live-3", "jit-l3", 5, 5);
        let mut p3 = serde_json::to_value(&third).unwrap();
        let res3 = runner.execute_order_action("ord.ev.live.3", uuid::Uuid::new_v4(), &mut p3);
        assert!(!res3.ok);
        assert_eq!(res3.error_code.as_deref(), Some("ci.slots_exhausted"));
        let att3: CleanupAttestation = serde_json::from_value(res3.output).unwrap();
        assert_eq!(att3.common().disposition, CleanupDisposition::NotCreated);
        assert!(att3.matches_common(RunTarget::MacosNative, "mac-live-3", "runner-live-3"));

        // 4b. Concurrent duplicate order_id and duplicate run_id -> ReplayRefused, no evidence.
        let dup_oid =
            sample_macos_wire_assignment("mac-other-run", "runner-dup-oid", "jit-do", 5, 5);
        let mut pdo = serde_json::to_value(&dup_oid).unwrap();
        let res_do = runner.execute_order_action("ord.ev.live.1", uuid::Uuid::new_v4(), &mut pdo);
        assert_eq!(
            res_do.error_code.as_deref(),
            Some("ci.scaleset_duplicate_order")
        );
        assert!(res_do.output.is_null());

        let dup_rid = sample_macos_wire_assignment("mac-live-1", "runner-dup-rid", "jit-dr", 5, 5);
        let mut pdr = serde_json::to_value(&dup_rid).unwrap();
        let res_dr =
            runner.execute_order_action("ord.ev.other.ord", uuid::Uuid::new_v4(), &mut pdr);
        assert_eq!(
            res_dr.error_code.as_deref(),
            Some("ci.scaleset_replay_refused")
        );
        assert!(res_dr.output.is_null());

        // 4c. Concurrent duplicate order_id and run_id while host preflight is NotHeadless:
        //     durable duplicate exclusion refuses BEFORE preflight, NO cleanup evidence!
        host.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: RUNNER_UID,
            };
        });
        let mut pdo_nh = serde_json::to_value(&dup_oid).unwrap();
        let res_do_nh =
            runner.execute_order_action("ord.ev.live.1", uuid::Uuid::new_v4(), &mut pdo_nh);
        assert_eq!(
            res_do_nh.error_code.as_deref(),
            Some("ci.scaleset_duplicate_order")
        );
        assert!(res_do_nh.output.is_null());

        let mut pdr_nh = serde_json::to_value(&dup_rid).unwrap();
        let res_dr_nh =
            runner.execute_order_action("ord.ev.other.ord", uuid::Uuid::new_v4(), &mut pdr_nh);
        assert_eq!(
            res_dr_nh.error_code.as_deref(),
            Some("ci.scaleset_replay_refused")
        );
        assert!(res_dr_nh.output.is_null());

        fs::write(&release, b"go").unwrap();
        assert!(t1.join().unwrap().ok);
        assert!(t2.join().unwrap().ok);
    }

    // 5. Uncertain / corrupt durable state and cancellation fencing edge cases.
    {
        let state_dir = root.join("state-uncertain");
        let host = OfflineUnixHost::trusted_macos_arm64(root.join("ev-uncertain.lock"));
        let runner = NativeRunner::with_host(
            &state_dir,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        runner.recover_on_startup().unwrap();

        // 5a. Clean fenced cancellation proves NotCreated.
        assert_eq!(
            runner
                .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                    id: "ord.ev.fence.clean".into(),
                    kind: orbit_proto::action::CI_SCALESET_RUN.into(),
                })
                .unwrap(),
            CancelOrderReply::Fenced
        );
        let f_clean = sample_macos_wire_assignment("mac-fence-clean", "runner-fc", "jit-fc", 5, 5);
        let mut pfc = serde_json::to_value(&f_clean).unwrap();
        let res_fc =
            runner.execute_order_action("ord.ev.fence.clean", uuid::Uuid::new_v4(), &mut pfc);
        assert_eq!(
            res_fc.error_code.as_deref(),
            Some(orbit_proto::rpc::CANCELLED)
        );
        let att_fc: CleanupAttestation = serde_json::from_value(res_fc.output).unwrap();
        assert_eq!(att_fc.common().disposition, CleanupDisposition::NotCreated);

        // 5b. Fenced order paired with a previously recorded run_id -> preserves operation.cancelled,
        //     emits NO cleanup evidence!
        let store = DurableStore::new(&state_dir);
        store
            .record_run_started(
                "mac-already-ran",
                "ord.ev.prior",
                "runner-prior",
                SlotId::Slot0,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(
            runner
                .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                    id: "ord.ev.fence.duprun".into(),
                    kind: orbit_proto::action::CI_SCALESET_RUN.into(),
                })
                .unwrap(),
            CancelOrderReply::Fenced
        );
        let f_dup = sample_macos_wire_assignment("mac-already-ran", "runner-fdup", "jit-fd", 5, 5);
        let mut pfd = serde_json::to_value(&f_dup).unwrap();
        let res_fd =
            runner.execute_order_action("ord.ev.fence.duprun", uuid::Uuid::new_v4(), &mut pfd);
        assert_eq!(
            res_fd.error_code.as_deref(),
            Some(orbit_proto::rpc::CANCELLED)
        );
        assert!(
            res_fd.output.is_null(),
            "fenced order with duplicate run_id must not attest NotCreated: {:?}",
            res_fd.output
        );

        // 5c. Corrupt slot file on disk -> both NotHeadless preflight and fenced cancel emit NO evidence.
        fs::create_dir_all(state_dir.join("scaleset").join("slots")).unwrap();
        fs::write(
            state_dir.join("scaleset").join("slots").join("slot-0.json"),
            b"{corrupt json",
        )
        .unwrap();
        assert_eq!(
            runner
                .cancel_order_rpc(orbit_proto::rpc::CancelOrder {
                    id: "ord.ev.fence.corrupt".into(),
                    kind: orbit_proto::action::CI_SCALESET_RUN.into(),
                })
                .unwrap(),
            CancelOrderReply::Fenced
        );
        let f_cor =
            sample_macos_wire_assignment("mac-fence-corrupt", "runner-fcor", "jit-fcor", 5, 5);
        let mut pfcor = serde_json::to_value(&f_cor).unwrap();
        let res_fcor =
            runner.execute_order_action("ord.ev.fence.corrupt", uuid::Uuid::new_v4(), &mut pfcor);
        assert_eq!(
            res_fcor.error_code.as_deref(),
            Some(orbit_proto::rpc::CANCELLED)
        );
        assert!(
            res_fcor.output.is_null(),
            "fenced order with corrupt slot file must not attest NotCreated: {:?}",
            res_fcor.output
        );

        // Corrupt slot file fails closed BEFORE preflight with ci.scaleset_state_failed and NO evidence.
        host.mutate(|s| {
            s.profile.session = SessionMode::Interactive {
                console_uid: RUNNER_UID,
            };
        });
        let nh_cor = sample_macos_wire_assignment("mac-nh-corrupt", "runner-nhc", "jit-nhc", 5, 5);
        let mut pnhc = serde_json::to_value(&nh_cor).unwrap();
        let res_nhc =
            runner.execute_order_action("ord.ev.nh.corrupt", uuid::Uuid::new_v4(), &mut pnhc);
        assert_eq!(
            res_nhc.error_code.as_deref(),
            Some("ci.scaleset_state_failed")
        );
        assert!(
            res_nhc.output.is_null(),
            "corrupt slot file must fail closed without attesting NotCreated: {:?}",
            res_nhc.output
        );

        // Remove corrupt slot file, then corrupt order ledger entry -> fails closed BEFORE preflight.
        fs::remove_file(state_dir.join("scaleset").join("slots").join("slot-0.json")).unwrap();
        fs::create_dir_all(state_dir.join("scaleset").join("orders")).unwrap();
        fs::write(
            state_dir
                .join("scaleset")
                .join("orders")
                .join("ord.ev.corrupt.ord.json"),
            b"{bad order json",
        )
        .unwrap();
        let mut pordc = serde_json::to_value(&nh_cor).unwrap();
        let res_ordc =
            runner.execute_order_action("ord.ev.corrupt.ord", uuid::Uuid::new_v4(), &mut pordc);
        assert_eq!(
            res_ordc.error_code.as_deref(),
            Some("ci.scaleset_state_failed")
        );
        assert!(
            res_ordc.output.is_null(),
            "corrupt order ledger must fail closed without attesting NotCreated: {:?}",
            res_ordc.output
        );

        // Failed state read (runs path is a regular file -> ENOTDIR) -> fails closed BEFORE preflight.
        let bad_runs_state = root.join("state-bad-runs");
        fs::create_dir_all(bad_runs_state.join("scaleset")).unwrap();
        fs::write(bad_runs_state.join("scaleset").join("runs"), b"not-a-dir").unwrap();
        let bad_runs_runner = NativeRunner::with_host(
            &bad_runs_state,
            test_config(&root, script.clone(), source.clone()),
            {
                let h = OfflineUnixHost::trusted_macos_arm64(root.join("ev-bad-runs.lock"));
                h.mutate(|s| {
                    s.profile.session = SessionMode::Interactive {
                        console_uid: RUNNER_UID,
                    };
                });
                h
            },
        );
        let mut prun_err = serde_json::to_value(&nh_cor).unwrap();
        let res_run_err = bad_runs_runner.execute_order_action(
            "ord.ev.unreadable.runs",
            uuid::Uuid::new_v4(),
            &mut prun_err,
        );
        assert_eq!(
            res_run_err.error_code.as_deref(),
            Some("ci.scaleset_state_failed")
        );
        assert!(
            res_run_err.output.is_null(),
            "unreadable runs state must fail closed without attesting NotCreated: {:?}",
            res_run_err.output
        );

        // Empty boot_id (uncertain host state) -> ci.scaleset_state_failed, NO evidence.
        host.mutate(|s| {
            s.profile.session = SessionMode::Headless;
            s.profile.boot_id.clear();
        });
        let mut pboot = serde_json::to_value(&nh_cor).unwrap();
        let res_boot =
            runner.execute_order_action("ord.ev.emptyboot", uuid::Uuid::new_v4(), &mut pboot);
        assert_eq!(
            res_boot.error_code.as_deref(),
            Some("ci.scaleset_state_failed")
        );
        assert!(res_boot.output.is_null());

        // HostLockContended (another controller owns canonical lock) -> ci.scaleset_lock_held, NO evidence.
        let rival = NativeRunner::with_host(
            &root.join("state-rival"),
            test_config(&root, script, source),
            OfflineUnixHost::trusted_macos_arm64(root.join("ev-uncertain.lock")),
        );
        let mut prival = serde_json::to_value(&nh_cor).unwrap();
        let res_rival =
            rival.execute_order_action("ord.ev.rival.1", uuid::Uuid::new_v4(), &mut prival);
        assert_eq!(
            res_rival.error_code.as_deref(),
            Some("ci.scaleset_lock_held")
        );
        assert!(res_rival.output.is_null());
    }
}

#[test]
fn host_lock_drop_unlocks_immediately_even_when_duplicated_descriptor_survives_drop() {
    let tmp = TestTempDir::new();
    let lock_path = host_lock_path(tmp.path());

    // Acquire lock A and retain a duplicated fd pointing to the same open file description,
    // deterministically modeling a concurrent `fork()` child holding an `O_CLOEXEC` fd before
    // `execve()` completes.
    let lock_a = acquire_local_host_lock(&lock_path, false).unwrap();
    let inherited_dup = lock_a.duplicate_fd_for_test().unwrap();

    // While lock A is alive, a second acquisition must fail closed (`EWOULDBLOCK`).
    let contended = acquire_local_host_lock(&lock_path, false).unwrap_err();
    assert!(
        contended.contains("already held"),
        "expected contention while lock A is held, got: {contended}"
    );

    // Dropping lock A must explicitly release the advisory lock on its open file description
    // immediately even though `inherited_dup` is still open.
    drop(lock_a);
    let lock_b = acquire_local_host_lock(&lock_path, false)
        .expect("lock B must acquire immediately after lock A drops despite surviving dup fd");

    // Lock B now owns its own distinct open file description: a third acquisition is excluded,
    // and closing the stale duplicate from lock A cannot release lock B.
    assert!(acquire_local_host_lock(&lock_path, false).is_err());
    drop(inherited_dup);
    assert!(acquire_local_host_lock(&lock_path, false).is_err());

    // Repeated immediate handoff under a retained duplicate also succeeds every time.
    drop(lock_b);
    for _ in 0..32 {
        let held = acquire_local_host_lock(&lock_path, false).unwrap();
        let dup = held.duplicate_fd_for_test().unwrap();
        assert!(acquire_local_host_lock(&lock_path, false).is_err());
        drop(held);
        let next = acquire_local_host_lock(&lock_path, false).unwrap();
        drop(dup);
        assert!(acquire_local_host_lock(&lock_path, false).is_err());
        drop(next);
    }
}

#[test]
fn active_personal_desktop_policy_allows_nick_console_and_refuses_runner_gui_or_non_nick_opt_in() {
    // Canonical controller tree stays under /opt/orbit-ci (never /private/var/run or /Users).
    assert_eq!(CONTROLLER_ROOT, "/opt/orbit-ci");
    for path in [
        CANONICAL_HOST_LOCK_PATH,
        DEFAULT_RUNNER_ENTRYPOINT,
        DEFAULT_RUNNER_SOURCE_DIR,
        DEFAULT_JOBS_ROOT,
    ] {
        assert!(
            path.starts_with("/opt/orbit-ci/"),
            "controller path {path} must live under /opt/orbit-ci/"
        );
        assert!(!path.starts_with("/private/var/run"));
        assert!(!path.starts_with("/Users"));
    }
    assert!(RUNNER_PATH.starts_with("/opt/orbit-ci/tools/bin:"));
    assert!(!RUNNER_PATH.contains("/Users"));

    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nset -eu\necho desktop-ok\n");

    // 1. Active personal desktop (Nick UID 501 at /dev/console) with headless ci-runner (UID 503) succeeds.
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host.mutate(|s| {
        s.profile.session = SessionMode::Interactive { console_uid: 501 };
        s.profile.runner_session = RunnerSessionState::Headless;
    });
    let runner = NativeRunner::with_host(
        &root.join("state-desktop"),
        test_config(&root, script.clone(), source.clone()),
        host.clone(),
    );
    let jit = ProtectedJitConfig::try_new("jit-desktop-ok").unwrap();
    let outcome = runner
        .execute(sample_assignment("op.desk.ok", "mac-desk-ok", jit))
        .expect("Nick's active personal console login must be allowed while ci-runner is headless");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.cleanup_verified);
    assert!(outcome.output_tail.contains("desktop-ok"));

    // 2. ci-runner GUI / Fast User Switching session active (gui/503) refused even while Nick owns /dev/console.
    host.mutate(|s| {
        s.profile.session = SessionMode::Interactive { console_uid: 501 };
        s.profile.runner_session =
            RunnerSessionState::GuiActive("launchd domain gui/503 is active".into());
    });
    let err = runner
        .execute(sample_assignment("op.desk.fws", "mac-desk-fws", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_not_headless");

    // 3. Unknown ci-runner session state fails closed.
    host.mutate(|s| {
        s.profile.runner_session = RunnerSessionState::Unknown("launchctl unavailable".into());
    });
    let err = runner
        .execute(sample_assignment("op.desk.unk", "mac-desk-unk", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_not_headless");

    // 4. Interactive console without a configured primary_user is refused.
    let host_no_primary = OfflineUnixHost::trusted_macos_arm64(root.join("desk-noprim.lock"));
    host_no_primary.mutate(|s| {
        s.profile.session = SessionMode::Interactive { console_uid: 501 };
        s.profile.runner_session = RunnerSessionState::Headless;
    });
    let mut cfg_no_primary = test_config(&root, script.clone(), source.clone());
    cfg_no_primary.primary_user = None;
    let runner_no_primary =
        NativeRunner::with_host(&root.join("state-noprim"), cfg_no_primary, host_no_primary);
    let err = runner_no_primary
        .execute(sample_assignment("op.desk.noprim", "mac-desk-noprim", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_not_headless");

    // 5. primary_user aliasing ci-runner, UID 503, or root UID 0 is refused.
    for (name, uid) in [(RUNNER_USER, 501), ("nick", RUNNER_UID), ("nick", 0)] {
        let h = OfflineUnixHost::trusted_macos_arm64(root.join(format!("desk-alias-{uid}.lock")));
        h.mutate(|s| {
            s.primary_account = Some(RunnerAccount {
                username: name.into(),
                uid,
                gid: 20,
                home: PathBuf::from("/Users/nick"),
                is_privileged_group_member: true,
            });
        });
        let mut cfg = test_config(&root, script.clone(), source.clone());
        cfg.primary_user = Some(name.into());
        let r = NativeRunner::with_host(&root.join(format!("state-alias-{uid}")), cfg, h);
        let err = r
            .execute(sample_assignment("op.desk.alias", "mac-desk-alias", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_account_invalid");
    }

    // 6. Missing or invalid enrolled node name is refused.
    for denied_node in [None, Some(String::new()), Some("bad node!".to_owned())] {
        let mut cfg = test_config(&root, script.clone(), source.clone());
        cfg.node = denied_node;
        let r = NativeRunner::with_host(
            &root.join("state-bad-node"),
            cfg,
            OfflineUnixHost::trusted_macos_arm64(root.join("desk-badnode.lock")),
        );
        let err = r
            .execute(sample_assignment("op.desk.node", "mac-desk-node", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_untrusted_host");
    }

    // 7. Personal /Users path overrides for controller/runner/jobs are refused.
    for mutate_cfg in [
        Box::new(|c: &mut NativeRunnerConfig| {
            c.jobs_root = PathBuf::from("/Users/nick/jobs");
        }) as Box<dyn FnOnce(&mut NativeRunnerConfig)>,
        Box::new(|c: &mut NativeRunnerConfig| {
            c.runner_entrypoint = PathBuf::from("/Users/nick/bootstrap");
        }),
        Box::new(|c: &mut NativeRunnerConfig| {
            c.runner_source_dir = PathBuf::from("/Users/nick/runner");
        }),
    ] {
        let mut cfg = test_config(&root, script.clone(), source.clone());
        mutate_cfg(&mut cfg);
        let r = NativeRunner::with_host(
            &root.join("state-users-path"),
            cfg,
            OfflineUnixHost::trusted_macos_arm64(root.join("desk-users.lock")),
        );
        let err = r
            .execute(sample_assignment("op.desk.users", "mac-desk-users", jit))
            .unwrap_err();
        assert_eq!(err.code(), "ci.macos_runner_install_untrusted");
    }
}

#[test]
fn production_bootstrap_integrity_verification_passes_pristine_bundle_and_fails_closed_on_tamper() {
    let tmp = TestTempDir::new();
    let root = tmp.path().join("orbit-ci");
    let libexec = root.join("libexec");
    let runner_dir = root.join("runner").join(PINNED_RUNNER_VERSION);
    let bin_dir = runner_dir.join("bin");
    let ext_bin = runner_dir.join("externals/node24/bin");
    let ext_target_dir = runner_dir.join("externals/node24/lib/node_modules/npm/bin");
    fs::create_dir_all(&libexec).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&ext_bin).unwrap();
    fs::create_dir_all(&ext_target_dir).unwrap();

    let entrypoint = write_script(
        &libexec,
        "orbit-ci-macos-bootstrap",
        MACOS_BOOTSTRAP_CONTRACT,
    );
    write_script(
        &runner_dir,
        "run.sh",
        "#!/bin/sh\nset -eu\n[ -L ./externals/node24/bin/npm ]\necho verified-bootstrap\n",
    );
    write_script(&runner_dir, "run-helper.sh.template", "#!/bin/sh\nexit 0\n");
    write_script(&bin_dir, "Runner.Listener", "listener-bin");
    fs::write(bin_dir.join("Runner.Listener.dll"), b"listener-dll").unwrap();
    fs::set_permissions(
        bin_dir.join("Runner.Listener.dll"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    write_script(&bin_dir, "Runner.Worker", "worker-bin");
    fs::write(bin_dir.join("Runner.Worker.dll"), b"worker-dll").unwrap();
    fs::set_permissions(
        bin_dir.join("Runner.Worker.dll"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    write_script(&ext_target_dir, "npm-cli.js", "#!/usr/bin/env node\n");
    std::os::unix::fs::symlink(
        "../lib/node_modules/npm/bin/npm-cli.js",
        ext_bin.join("npm"),
    )
    .unwrap();

    let (tree_sha, all_hashes) = compute_runner_tree_sha256(&runner_dir, false).unwrap();
    let key_names = [
        "run.sh",
        "run-helper.sh.template",
        "bin/Runner.Listener",
        "bin/Runner.Listener.dll",
        "bin/Runner.Worker",
        "bin/Runner.Worker.dll",
    ];
    let key_files: std::collections::BTreeMap<String, String> = key_names
        .iter()
        .map(|k| ((*k).to_owned(), all_hashes[*k].clone()))
        .collect();
    let pins = BootstrapPins {
        runner_version: PINNED_RUNNER_VERSION.to_owned(),
        platform: PINNED_RUNNER_PLATFORM.to_owned(),
        tarball_name: PINNED_RUNNER_TARBALL.to_owned(),
        tarball_sha256: PINNED_RUNNER_SHA256.to_owned(),
        tree_sha256: tree_sha.clone(),
        bootstrap_contract: MACOS_BOOTSTRAP_CONTRACT.to_owned(),
        key_files: key_files.clone(),
    };
    let manifest = RunnerInstallManifest {
        schema_version: 1,
        runner_version: PINNED_RUNNER_VERSION.to_owned(),
        platform: PINNED_RUNNER_PLATFORM.to_owned(),
        tarball_name: PINNED_RUNNER_TARBALL.to_owned(),
        tarball_sha256: PINNED_RUNNER_SHA256.to_owned(),
        tree_sha256: tree_sha,
        bootstrap_sha256: sha256_hex(MACOS_BOOTSTRAP_CONTRACT.as_bytes()),
        key_files,
    };
    let manifest_path = manifest_path_for(&runner_dir).unwrap();
    let orig_manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    fs::write(&manifest_path, &orig_manifest_bytes).unwrap();
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644)).unwrap();

    // Direct verification and end-to-end NativeRunner execution succeed on pristine pinned bundle.
    verify_local_production_bootstrap(&entrypoint, &runner_dir, &pins, false)
        .expect("pristine pinned bundle must pass bootstrap verification");

    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host.mutate(|s| s.bootstrap_pins = Some(pins.clone()));
    let runner = NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, entrypoint.clone(), runner_dir.clone()),
        host,
    );

    let ok_assign = sample_macos_wire_assignment("mac-boot-ok", "runner-boot-ok", "jit-ok", 10, 5);
    let mut params = serde_json::to_value(&ok_assign).unwrap();
    let res = runner.execute_order_action("ord.boot.ok", uuid::Uuid::new_v4(), &mut params);
    assert!(res.ok, "pristine bundle must execute cleanly: {res:?}");
    let RunOutcome::MacosNative(out) = serde_json::from_value::<RunOutcome>(res.output).unwrap()
    else {
        panic!("expected MacosNative outcome");
    };
    assert_eq!(out.exit_code, 0);
    assert!(out.cleanup_verified);
    assert!(out.output_tail.contains("verified-bootstrap"));

    let assert_boot_refused = |idx: usize, label: &str| {
        let req = sample_macos_wire_assignment(
            &format!("mac-boot-fail-{idx}"),
            "runner-boot-fail",
            "jit-fail",
            10,
            5,
        );
        let mut p = serde_json::to_value(&req).unwrap();
        let r = runner.execute_order_action(
            &format!("ord.boot.fail.{idx}"),
            uuid::Uuid::new_v4(),
            &mut p,
        );
        assert!(!r.ok, "{label} must be refused");
        assert_eq!(
            r.error_code.as_deref(),
            Some("ci.macos_bootstrap_unsupported"),
            "{label}: {r:?}"
        );
    };

    // 1. Tampered bootstrap script fails closed.
    fs::write(&entrypoint, format!("{MACOS_BOOTSTRAP_CONTRACT}# tamper\n")).unwrap();
    assert_boot_refused(1, "tampered bootstrap script");
    fs::write(&entrypoint, MACOS_BOOTSTRAP_CONTRACT).unwrap();

    // 2. Missing manifest fails closed.
    fs::remove_file(&manifest_path).unwrap();
    assert_boot_refused(2, "missing manifest");

    // 3. Corrupt manifest fails closed.
    fs::write(&manifest_path, b"{bad json").unwrap();
    assert_boot_refused(3, "corrupt manifest");

    // 4. Version-mismatched manifest fails closed.
    let mut bad_manifest = manifest.clone();
    bad_manifest.runner_version = "2.999.0".into();
    fs::write(&manifest_path, serde_json::to_vec(&bad_manifest).unwrap()).unwrap();
    assert_boot_refused(4, "mismatched manifest version");
    fs::write(&manifest_path, &orig_manifest_bytes).unwrap();

    // 5. Tampered key file fails closed.
    let listener = bin_dir.join("Runner.Listener");
    let orig_listener = fs::read(&listener).unwrap();
    fs::write(&listener, b"tampered-listener").unwrap();
    assert_boot_refused(5, "tampered Runner.Listener");
    fs::write(&listener, orig_listener).unwrap();

    // 6. Extra file altering canonical tree SHA-256 fails closed.
    let extra = runner_dir.join("extra.txt");
    fs::write(&extra, b"unexpected").unwrap();
    assert_boot_refused(6, "extra file changing tree_sha256");
    fs::remove_file(&extra).unwrap();

    // 7. Non-pristine .credentials residue fails closed.
    let cred = runner_dir.join(".credentials");
    fs::write(&cred, b"{}").unwrap();
    assert_boot_refused(7, "non-pristine .credentials residue");
    fs::remove_file(&cred).unwrap();

    // 8. Escaping symlink inside runner source fails closed.
    let bad_link = runner_dir.join("escape");
    std::os::unix::fs::symlink("../../etc/passwd", &bad_link).unwrap();
    assert_boot_refused(8, "escaping symlink in runner source");
    fs::remove_file(&bad_link).unwrap();

    // Confirm production constants are non-empty valid 64-hex digests.
    assert_eq!(PINNED_RUNNER_SHA256.len(), 64);
    assert_eq!(PINNED_RUNNER_TREE_SHA256.len(), 64);
}

#[test]
fn preflight_durable_duplicate_exclusion_and_preflight_cancellation_are_race_free() {
    use std::sync::mpsc;

    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nset -eu\necho preflight-ok\n");

    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(Mutex::new(release_rx));
    let hook_calls_clone = Arc::clone(&hook_calls);
    host.mutate(|s| {
        s.preflight_hook = Some(Arc::new(move || {
            let n = hook_calls_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(15));
            }
        }));
    });

    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script.clone(), source.clone()),
        host.clone(),
    ));

    // Launch Order A and pause it inside preflight (after enter_preflight, before claim_slot).
    let runner_a = Arc::clone(&runner);
    let handle_a = thread::spawn(move || {
        let req = sample_macos_wire_assignment("mac-pf-1", "runner-pf-1", "jit-pf-1", 10, 5);
        let mut p = serde_json::to_value(&req).unwrap();
        runner_a.execute_order_action("ord.pf.1", uuid::Uuid::new_v4(), &mut p)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("Order A entered preflight");

    // While Order A is still in preflight, duplicate order_id AND duplicate run_id fail closed
    // immediately BEFORE running preflight_hook and emit zero cleanup evidence.
    let dup_order = sample_macos_wire_assignment("mac-pf-other", "runner-dup", "jit-dup", 10, 5);
    let mut p_dup_ord = serde_json::to_value(&dup_order).unwrap();
    let res_dup_ord = runner.execute_order_action("ord.pf.1", uuid::Uuid::new_v4(), &mut p_dup_ord);
    assert_eq!(
        res_dup_ord.error_code.as_deref(),
        Some("ci.scaleset_duplicate_order")
    );
    assert!(res_dup_ord.output.is_null());

    let dup_run = sample_macos_wire_assignment("mac-pf-1", "runner-dup2", "jit-dup2", 10, 5);
    let mut p_dup_run = serde_json::to_value(&dup_run).unwrap();
    let res_dup_run = runner.execute_order_action("ord.pf.2", uuid::Uuid::new_v4(), &mut p_dup_run);
    assert_eq!(
        res_dup_run.error_code.as_deref(),
        Some("ci.scaleset_replay_refused")
    );
    assert!(res_dup_run.output.is_null());
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        1,
        "duplicates must be rejected before preflight runs"
    );

    // Release Order A and confirm it succeeds.
    release_tx.send(()).unwrap();
    let res_a = handle_a.join().unwrap();
    assert!(res_a.ok, "Order A must succeed: {res_a:?}");

    // Post-completion replays by order_id or run_id are rejected BEFORE preflight.
    let mut p_rep_ord = serde_json::to_value(&dup_order).unwrap();
    let res_rep_ord = runner.execute_order_action("ord.pf.1", uuid::Uuid::new_v4(), &mut p_rep_ord);
    assert_eq!(
        res_rep_ord.error_code.as_deref(),
        Some("ci.scaleset_replay_refused")
    );
    assert!(res_rep_ord.output.is_null());

    let mut p_rep_run = serde_json::to_value(&dup_run).unwrap();
    let res_rep_run = runner.execute_order_action("ord.pf.3", uuid::Uuid::new_v4(), &mut p_rep_run);
    assert_eq!(
        res_rep_run.error_code.as_deref(),
        Some("ci.scaleset_replay_refused")
    );
    assert!(res_rep_run.output.is_null());
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        1,
        "durable replay exclusion must refuse before preflight runs"
    );

    // Pre-signaled external cancel flag aborts immediately before preflight with NotCreated.
    let pre_cancel = Arc::new(AtomicBool::new(true));
    let cancel_req =
        sample_macos_wire_assignment("mac-pf-cancel-0", "runner-pf-c0", "jit-c0", 10, 5);
    let mut p_c0 = serde_json::to_value(&cancel_req).unwrap();
    let res_c0 = runner.execute_order_action_with_cancel(
        "ord.pf.cancel.0",
        uuid::Uuid::new_v4(),
        &mut p_c0,
        Some(pre_cancel),
    );
    assert_eq!(res_c0.error_code.as_deref(), Some("operation.cancelled"));
    let ev0: CleanupAttestation = serde_json::from_value(res_c0.output).unwrap();
    assert_eq!(
        ev0,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-pf-cancel-0".into(),
            runner_name: "runner-pf-c0".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::NotCreated,
        })
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

    // Cancellation signaled mid-preflight via `signal_active_order` aborts with NotCreated and never spawns.
    let (pf2_in_tx, pf2_in_rx) = mpsc::channel::<()>();
    let (pf2_go_tx, pf2_go_rx) = mpsc::channel::<()>();
    let pf2_in_tx = Arc::new(Mutex::new(Some(pf2_in_tx)));
    let pf2_go_rx = Arc::new(Mutex::new(pf2_go_rx));
    host.mutate(|s| {
        s.preflight_hook = Some(Arc::new(move || {
            if let Some(tx) = pf2_in_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = pf2_go_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15));
        }));
    });
    let runner_b = Arc::clone(&runner);
    let handle_b = thread::spawn(move || {
        let req = sample_macos_wire_assignment("mac-pf-cancel-1", "runner-pf-c1", "jit-c1", 10, 5);
        let mut p = serde_json::to_value(&req).unwrap();
        runner_b.execute_order_action_with_cancel(
            "ord.pf.cancel.1",
            uuid::Uuid::new_v4(),
            &mut p,
            Some(Arc::new(AtomicBool::new(false))),
        )
    });
    pf2_in_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("Order B entered preflight");
    assert!(
        runner.signal_active_order("ord.pf.cancel.1"),
        "preflight order must be wakeable via signal_active_order"
    );
    pf2_go_tx.send(()).unwrap();
    let res_b = handle_b.join().unwrap();
    assert_eq!(res_b.error_code.as_deref(), Some("operation.cancelled"));
    let ev1: CleanupAttestation = serde_json::from_value(res_b.output).unwrap();
    assert_eq!(
        ev1,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-pf-cancel-1".into(),
            runner_name: "runner-pf-c1".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::NotCreated,
        })
    );
    assert_eq!(runner.status().free_count(), 2);
}

#[tokio::test]
async fn sealed_order_consumer_pipeline_enforces_auth_expiry_journal_overlap_cap_and_isolated_cancel()
 {
    use async_nats::jetstream::AckKind;
    use orbit_proto::jetstream::Acknowledge;
    use orbit_proto::jetstream::testing::{Recorder, Sent};
    use orbit_proto::seal::SealKey;
    use orbit_proto::{ActionError, ActionRequest, ActionResult, Order, Receipt, action};

    use crate::journal::Journal;
    use crate::orders::{ClaimBusy, OrderConsumer, OrderDelivery, OrderHandler, ReceiptSink};

    struct MemDelivery {
        payload: Vec<u8>,
        acks: Recorder,
    }
    impl MemDelivery {
        fn new(order: &Order) -> (Self, Recorder) {
            let acks = Recorder::default();
            (
                Self {
                    payload: serde_json::to_vec(order).unwrap(),
                    acks: acks.clone(),
                },
                acks,
            )
        }
    }
    impl Acknowledge for MemDelivery {
        async fn acknowledge(&self, kind: AckKind) -> Result<(), async_nats::Error> {
            self.acks.acknowledge(kind).await
        }
        async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
            self.acks.acknowledge_confirmed().await
        }
    }
    impl OrderDelivery for MemDelivery {
        fn payload(&self) -> &[u8] {
            &self.payload
        }
    }

    #[derive(Clone, Default)]
    struct MemReceipts(Arc<Mutex<Vec<Receipt>>>);
    impl MemReceipts {
        fn take_for(&self, order_id: &str) -> Receipt {
            self.0
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.order == order_id)
                .cloned()
                .unwrap_or_else(|| panic!("missing receipt for {order_id}"))
        }
    }
    impl ReceiptSink for MemReceipts {
        async fn publish_receipt(&self, receipt: &Receipt) -> bool {
            self.0.lock().unwrap().push(receipt.clone());
            true
        }
    }

    struct InFlightClaim {
        map: Arc<Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>>,
        order: String,
        cancel: Arc<AtomicBool>,
    }
    impl Drop for InFlightClaim {
        fn drop(&mut self) {
            self.map.lock().unwrap().remove(&self.order);
        }
    }

    struct MacDispatchAdapter {
        runner: Arc<NativeRunner<OfflineUnixHost>>,
        in_flight: Arc<Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>>,
    }
    impl MacDispatchAdapter {
        fn signal_cancel(&self, order_id: &str) -> bool {
            if let Some(flag) = self.in_flight.lock().unwrap().get(order_id) {
                flag.store(true, Ordering::Release);
            }
            self.runner.signal_active_order(order_id)
        }
    }
    impl OrderHandler for MacDispatchAdapter {
        type Claim = InFlightClaim;
        type After = ();

        fn claim(&self, order_id: &str) -> Result<Self::Claim, ClaimBusy> {
            let mut map = self.in_flight.lock().unwrap();
            if map.contains_key(order_id) {
                return Err(ClaimBusy::Running);
            }
            let cancel = Arc::new(AtomicBool::new(false));
            map.insert(order_id.to_owned(), Arc::clone(&cancel));
            Ok(InFlightClaim {
                map: Arc::clone(&self.in_flight),
                order: order_id.to_owned(),
                cancel,
            })
        }

        async fn execute<D: OrderDelivery>(
            &self,
            _delivery: &D,
            claim: &Self::Claim,
            resuming: bool,
            _expires_at: chrono::DateTime<Utc>,
            mut request: ActionRequest,
            _ack_wait: Duration,
        ) -> (ActionResult, Option<Self::After>) {
            if resuming && request.kind == action::CI_SCALESET_RUN {
                orbit_proto::seal::zeroize_value(&mut request.params);
                return (
                    ActionResult::failure(
                        request.id,
                        ActionError::coded(
                            "ci.scaleset_interrupted",
                            "the agent stopped while the ci.scaleset_run ran",
                        ),
                    ),
                    None,
                );
            }
            let runner = Arc::clone(&self.runner);
            let order_id = claim.order.clone();
            let cancel_flag = Arc::clone(&claim.cancel);
            let res = tokio::task::spawn_blocking(move || {
                runner.execute_order_action_with_cancel(
                    &order_id,
                    request.id,
                    &mut request.params,
                    Some(cancel_flag),
                )
            })
            .await
            .unwrap();
            (res, None)
        }

        async fn on_settled(
            &self,
            _order: &Order,
            _result: &ActionResult,
            _fresh: bool,
            _acked: bool,
            _after: Option<Self::After>,
        ) {
        }
    }

    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let marker_dir = root.join("markers");
    let release_gate = root.join("release.gate");
    fs::create_dir_all(&marker_dir).unwrap();

    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(
        &root,
        &format!(
            "#!/bin/sh\nset -eu\necho \"started $ORBIT_CI_RUN_ID\" > \"{}/$ORBIT_CI_RUN_ID.started\"\nwhile [ ! -f \"{}\" ]; do sleep 0.02; done\necho \"ran $ORBIT_CI_RUN_ID $ACTIONS_RUNNER_INPUT_JITCONFIG\"\n",
            marker_dir.display(),
            release_gate.display()
        ),
    );

    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host.mutate(|s| {
        // Exercise active personal desktop (Nick UID 501) through the full sealed pipeline.
        s.profile.session = SessionMode::Interactive { console_uid: 501 };
        s.profile.runner_session = RunnerSessionState::Headless;
    });
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host,
    ));
    let journal_dir = root.join("journal");
    let journal = Journal::open(&journal_dir).unwrap();
    let key = Arc::new(SealKey::generate());
    let wrong_key = SealKey::generate();
    let receipts = MemReceipts::default();
    let consumer = Arc::new(OrderConsumer {
        node: TEST_NATIVE_NODE.into(),
        journal: journal.clone(),
        seal: Arc::clone(&key),
        receipts: receipts.clone(),
        handler: MacDispatchAdapter {
            runner: Arc::clone(&runner),
            in_flight: Arc::default(),
        },
    });

    let seal_job = |order_id: &str,
                    run_id: &str,
                    runner_name: &str,
                    jit: &str,
                    expires_at: chrono::DateTime<Utc>,
                    pub_key: &str| {
        let assign = sample_macos_wire_assignment(run_id, runner_name, jit, 30, 10);
        let params = serde_json::to_value(&assign).unwrap();
        Order::sealed(
            order_id.into(),
            action::CI_SCALESET_RUN.into(),
            TEST_NATIVE_NODE,
            &params,
            expires_at,
            pub_key,
        )
        .unwrap()
    };

    let future = Utc::now() + chrono::TimeDelta::minutes(5);
    let past = Utc::now() - chrono::TimeDelta::minutes(1);

    // 1. Authentication: order sealed to wrong key is refused without running.
    let bad_key_order = seal_job(
        "op.pipe.badkey",
        "mac-pipe-badkey",
        "runner-badkey",
        "JIT_CANARY_BADKEY_9911",
        future,
        &wrong_key.public(),
    );
    let (d_bad, a_bad) = MemDelivery::new(&bad_key_order);
    consumer.handle(d_bad, Duration::from_secs(30)).await;
    assert_eq!(a_bad.sent(), [Sent::DoubleAck]);
    assert!(!receipts.take_for("op.pipe.badkey").result.ok);

    // 2. Expiry: expired order is refused before opening.
    let expired_order = seal_job(
        "op.pipe.expired",
        "mac-pipe-expired",
        "runner-expired",
        "JIT_CANARY_EXPIRED_9922",
        past,
        &key.public(),
    );
    let (d_exp, a_exp) = MemDelivery::new(&expired_order);
    consumer.handle(d_exp, Duration::from_secs(30)).await;
    assert_eq!(a_exp.sent(), [Sent::DoubleAck]);
    let exp_receipt = receipts.take_for("op.pipe.expired");
    assert!(!exp_receipt.result.ok);
    assert!(
        exp_receipt
            .result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("expired")
    );

    // 3. At-most-once journal: interrupted order fails ci.scaleset_interrupted and never replays.
    journal
        .start("op.pipe.interrupted", action::CI_SCALESET_RUN)
        .unwrap();
    let int_order = seal_job(
        "op.pipe.interrupted",
        "mac-pipe-int",
        "runner-int",
        "JIT_CANARY_INT_9933",
        future,
        &key.public(),
    );
    let (d_int, a_int) = MemDelivery::new(&int_order);
    consumer.handle(d_int, Duration::from_secs(30)).await;
    assert_eq!(a_int.sent(), [Sent::DoubleAck]);
    assert_eq!(
        receipts
            .take_for("op.pipe.interrupted")
            .result
            .error_code
            .as_deref(),
        Some("ci.scaleset_interrupted")
    );

    // 4. Two concurrent sealed jobs overlap; third gets ci.slots_exhausted (waits upstream);
    //    cancelling Job 1 leaves Job 2 unaffected.
    let canary_1 = "JIT_CANARY_PIPE_JOB1_774411";
    let canary_2 = "JIT_CANARY_PIPE_JOB2_885522";
    let canary_3 = "JIT_CANARY_PIPE_JOB3_996633";
    let order_1 = seal_job(
        "op.pipe.1",
        "mac-pipe-1",
        "orbit-ci-nick-1",
        canary_1,
        future,
        &key.public(),
    );
    let order_2 = seal_job(
        "op.pipe.2",
        "mac-pipe-2",
        "orbit-ci-nick-2",
        canary_2,
        future,
        &key.public(),
    );
    let order_3 = seal_job(
        "op.pipe.3",
        "mac-pipe-3",
        "orbit-ci-nick-3",
        canary_3,
        future,
        &key.public(),
    );

    let c1 = Arc::clone(&consumer);
    let (d1, a1) = MemDelivery::new(&order_1);
    let task_1 = tokio::spawn(async move { c1.handle(d1, Duration::from_secs(30)).await });

    let c2 = Arc::clone(&consumer);
    let (d2, a2) = MemDelivery::new(&order_2);
    let task_2 = tokio::spawn(async move { c2.handle(d2, Duration::from_secs(30)).await });

    // Wait for BOTH concurrent jobs to actually be running simultaneously on the two host slots.
    let m1 = marker_dir.join("mac-pipe-1.started");
    let m2 = marker_dir.join("mac-pipe-2.started");
    tokio::task::spawn_blocking(move || {
        wait_for_file(&m1, Duration::from_secs(15));
        wait_for_file(&m2, Duration::from_secs(15));
    })
    .await
    .unwrap();
    assert_eq!(runner.status().active_count(), 2);

    // Third concurrent sealed order fails immediately with ci.slots_exhausted + NotCreated.
    let (d3, a3) = MemDelivery::new(&order_3);
    consumer.handle(d3, Duration::from_secs(30)).await;
    assert_eq!(a3.sent(), [Sent::DoubleAck]);
    let r3 = receipts.take_for("op.pipe.3");
    assert!(!r3.result.ok);
    assert_eq!(r3.result.error_code.as_deref(), Some("ci.slots_exhausted"));
    let ev3: CleanupAttestation = serde_json::from_value(r3.result.output.clone()).unwrap();
    assert_eq!(
        ev3,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-pipe-3".into(),
            runner_name: "orbit-ci-nick-3".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::NotCreated,
        })
    );

    // Selectively cancel Job 1 while Job 2 keeps running.
    assert!(consumer.handler.signal_cancel("op.pipe.1"));
    task_1.await.unwrap();
    assert_eq!(a1.sent(), [Sent::DoubleAck]);
    let r1 = receipts.take_for("op.pipe.1");
    assert!(!r1.result.ok);
    assert_eq!(r1.result.error_code.as_deref(), Some("operation.cancelled"));
    let ev1: CleanupAttestation = serde_json::from_value(r1.result.output.clone()).unwrap();
    assert_eq!(
        ev1,
        CleanupAttestation::MacosNative(MacosCleanupEvidence {
            run_id: "mac-pipe-1".into(),
            runner_name: "orbit-ci-nick-1".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        })
    );
    assert_eq!(
        runner.status().active_count(),
        1,
        "Job 2 must remain active after Job 1 is cancelled"
    );

    // Release Job 2 and verify clean completion, redaction, and zero secret residue in journal.
    fs::write(&release_gate, b"go\n").unwrap();
    task_2.await.unwrap();
    assert_eq!(a2.sent(), [Sent::DoubleAck]);
    let r2 = receipts.take_for("op.pipe.2");
    assert!(r2.result.ok, "Job 2 must complete cleanly: {r2:?}");
    let RunOutcome::MacosNative(res2) =
        serde_json::from_value::<RunOutcome>(r2.result.output.clone()).unwrap()
    else {
        panic!("expected MacosNative outcome");
    };
    assert_eq!(res2.exit_code, 0);
    assert!(res2.cleanup_verified);
    assert!(
        !res2.output_tail.contains(canary_2),
        "JIT canary leaked into receipt output_tail"
    );
    assert_eq!(runner.status().free_count(), 2);

    // Verify zero JIT canary residue anywhere in journal files or receipts.
    let all_receipts = serde_json::to_string(&*receipts.0.lock().unwrap()).unwrap();
    for canary in [canary_1, canary_2, canary_3] {
        assert!(!all_receipts.contains(canary));
    }
    for entry in fs::read_dir(&journal_dir).unwrap() {
        let content = fs::read_to_string(entry.unwrap().path()).unwrap();
        for canary in [canary_1, canary_2, canary_3] {
            assert!(!content.contains(canary));
        }
    }
}

#[test]
fn transient_detached_helper_within_cleanup_grace_finishes_cleanly_without_quarantine_or_signals() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let mut transient = host.create_detached_helper(&root, "transient-short-lived");
    let exiting_marker = root.join("transient-job-exiting");

    // Spawn a real detached `setsid` helper with closed pipes that stays alive briefly (~180ms)
    // after the job leader exits, well inside the bounded read-only cleanup grace window.
    let spawn_detached = transient.spawn_and_wait_ready_shell_cmd(true);
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
{spawn_detached}
touch "{marker}"
echo "transient-helper-job-done"
exit 0
"#,
        marker = exiting_marker.display(),
    );
    let script = write_script(&root, "transient_grace.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let runner = Arc::new(NativeRunner::with_host(
        &root.join("state-transient-grace"),
        test_config(&root, script, source),
        host.clone(),
    ));

    let r_exec = Arc::clone(&runner);
    let exec_thread = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-transient-grace").unwrap();
        r_exec.execute(sample_assignment("ord-transient-1", "run-transient-1", jit))
    });

    wait_for_file(&exiting_marker, Duration::from_secs(15));
    let helper_id = transient
        .verify_identity()
        .expect("transient helper must be alive when job exits");
    thread::sleep(Duration::from_millis(180));
    transient
        .stop_and_wait(Duration::from_secs(10))
        .expect("transient helper stops cleanly within grace");
    assert_eq!(transient.fallback_signals_sent(), 0);

    let outcome = exec_thread
        .join()
        .unwrap()
        .expect("transient helper exiting within grace must not quarantine slot");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.cleanup_verified);
    assert!(outcome.output_tail.contains("transient-helper-job-done"));
    assert_eq!(runner.status().free_count(), 2);
    assert_eq!(runner.status().quarantined_count(), 0);
    assert!(
        host.signaled_pgids()
            .iter()
            .all(|&(pgid, _)| pgid != helper_id.pgid),
        "must never signal unknown transient helper pgid {}",
        helper_id.pgid
    );
}

#[tokio::test]
async fn restarted_native_order_answers_expired_hub_probe_with_only_verified_cleanup() {
    use orbit_proto::action::CI_SCALESET_RUN;

    let tmp = TestTempDir::new();
    let root = tmp.path();
    let state_dir = root.join("state");
    let store = DurableStore::new(&state_dir);
    let journal = crate::journal::Journal::open(&state_dir.join("journal")).unwrap();
    let order = "op.inflight.1";
    let run = "nick-inflight-1";
    let runner = "orbit-ci-nick-inflight-1";
    let slot = SlotId::Slot1;
    let job_dir = root.join("jobs/slot-1").join(run);
    fs::create_dir_all(&job_dir).unwrap();
    journal.start(order, CI_SCALESET_RUN).unwrap();
    store
        .record_run_started(run, order, runner, slot, Utc::now())
        .unwrap();
    store
        .save_slot(
            slot,
            &SlotRecord::Active {
                order_id: order.into(),
                run_id: run.into(),
                runner_name: runner.into(),
                boot_id: "prior-boot".into(),
                pid: 123,
                pgid: 123,
                process_start_time: None,
                job_dir: job_dir.clone(),
                started_at: Utc::now(),
            },
        )
        .unwrap();
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(root));
    let cfg = test_config(
        root,
        write_script(root, "ok.sh", MACOS_BOOTSTRAP_CONTRACT),
        create_pinned_runner_source(root, "#!/bin/sh\nexit 0\n"),
    );
    let restart = || NativeRunner::with_host(&state_dir, cfg.clone(), host.clone());
    let first = restart();
    first.recover_on_startup().unwrap();
    assert_eq!(first.status().free_count(), 2);
    assert!(!job_dir.exists());
    drop(first);

    // Reopen without slot state. Neither a missing journal nor a different run fence proves cleanup.
    let second = restart();
    second.recover_on_startup().unwrap();
    let empty = crate::journal::Journal::open(&root.join("empty")).unwrap();
    assert_eq!(
        second.cancel_idle_order(&empty, order).unwrap(),
        CancelOrderReply::Recovering
    );
    assert!(empty.get(order).unwrap().is_none());
    let fence = state_dir.join("scaleset/runs").join(format!("{run}.json"));
    let original = fs::read(&fence).unwrap();
    fs::remove_file(&fence).unwrap();
    assert_eq!(
        second.cancel_idle_order(&journal, order).unwrap(),
        CancelOrderReply::Recovering
    );
    store
        .record_run_started(run, "other.order", runner, slot, Utc::now())
        .unwrap();
    assert_eq!(
        second.cancel_idle_order(&journal, order).unwrap(),
        CancelOrderReply::Recovering
    );
    assert!(journal.get(order).unwrap().unwrap().result.is_none());
    fs::write(fence, original).unwrap();
    fs::create_dir_all(&job_dir).unwrap();
    assert_eq!(
        second.cancel_idle_order(&journal, order).unwrap(),
        CancelOrderReply::Recovering
    );
    fs::remove_dir(&job_dir).unwrap();

    assert_eq!(
        second.cancel_idle_order(&journal, order).unwrap(),
        CancelOrderReply::Finished
    );
    let seal = orbit_proto::seal::SealKey::generate();
    let probe = orbit_proto::Order::sealed(
        order.into(),
        CI_SCALESET_RUN.into(),
        "nick",
        &serde_json::json!({}),
        Utc::now() - chrono::TimeDelta::minutes(1),
        &seal.public(),
    )
    .unwrap();
    let recall = journal.recall(order, CI_SCALESET_RUN).unwrap();
    let answered =
        crate::journal::answer::<(), _, _>(&journal, "nick", &seal, &probe, recall, |_| async {
            panic!("recovery must never execute the order")
        })
        .await
        .unwrap();
    assert!(!answered.fresh);
    let expected: orbit_proto::ActionResult = serde_json::from_str(include_str!(
        "../../../../../dev/fixtures/ci-scaleset-macos-native/recovered-interruption.json"
    ))
    .unwrap();
    assert_eq!(answered.result, expected);
    assert_eq!(journal.get(order).unwrap().unwrap().result, Some(expected));
}

#[test]
fn quarantined_slots_auto_recover_at_startup_and_before_later_admission_without_stranding_node() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let mut lingering = host.create_detached_helper(&root, "lingering-both-slots");

    let spawn_detached = lingering.spawn_and_wait_ready_shell_cmd(true);
    let marker = root.join("spawned-once");
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
if [ ! -f "{marker}" ]; then
    touch "{marker}"
    {spawn_detached}
fi
echo "ran-$ORBIT_CI_RUN_ID"
exit 0
"#,
        marker = marker.display(),
    );
    let script = write_script(&root, "recover_both.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let state_dir = root.join("state-recover-both");
    let runner = NativeRunner::with_host(
        &state_dir,
        test_config(&root, script.clone(), source.clone()),
        host.clone(),
    );

    // 1. Two jobs finish while a lingering detached helper remains alive past cleanup grace:
    //    both slots quarantine fail-closed without signalling the unknown helper.
    let journal = crate::journal::Journal::open(&state_dir.join("journal")).unwrap();
    let kind = orbit_proto::action::CI_SCALESET_RUN;
    for (oid, rid) in [("ord-str-1", "run-str-1"), ("ord-str-2", "run-str-2")] {
        journal.start(oid, kind).unwrap();
        let assignment = sample_macos_wire_assignment(rid, "runner-strand", "jit-strand", 5, 1);
        let mut params = serde_json::to_value(assignment).unwrap();
        let result = runner.execute_order_action(oid, uuid::Uuid::new_v4(), &mut params);
        assert_eq!(
            result.error_code.as_deref(),
            Some("ci.runner_cleanup_unverified")
        );
        assert!(!result.ok && result.output.is_null());
        journal.put(oid, kind, &result).unwrap();
    }
    let mut original = journal.get("ord-str-1").unwrap().unwrap().result.unwrap();
    assert!(runner.cancel_idle_order(&journal, "ord-str-1").is_err());
    assert_eq!(
        journal.get("ord-str-1").unwrap().unwrap().result.as_ref(),
        Some(&original)
    );
    assert_eq!(runner.status().quarantined_count(), 2);
    assert_eq!(runner.status().free_count(), 0);
    let helper_id = lingering
        .verify_identity()
        .expect("lingering helper still alive");
    assert!(
        host.signaled_pgids()
            .iter()
            .all(|&(pgid, _)| pgid != helper_id.pgid),
        "must never signal unknown detached helper pgid {}",
        helper_id.pgid
    );

    // 2. While the helper is STILL alive, a third job fails closed with distinct
    //    `ci.scaleset_quarantined` diagnostics, safe recovery guidance, and NO NotCreated evidence.
    let stranded_wire =
        sample_macos_wire_assignment("run-str-blocked", "runner-str-blocked", "jit-str-3", 5, 1);
    let mut stranded_params = serde_json::to_value(&stranded_wire).unwrap();
    let blocked = runner.execute_order_action(
        "ord.str.blocked",
        uuid::Uuid::new_v4(),
        &mut stranded_params,
    );
    assert!(!blocked.ok);
    assert_eq!(
        blocked.error_code.as_deref(),
        Some("ci.scaleset_quarantined")
    );
    let msg = blocked.error.as_deref().unwrap_or_default();
    assert!(msg.contains("slot-0"), "missing slot-0 diagnostic: {msg}");
    assert!(msg.contains("slot-1"), "missing slot-1 diagnostic: {msg}");
    assert!(
        msg.contains("safe recovery"),
        "missing operator safe recovery guidance: {msg}"
    );
    assert!(blocked.output.is_null());
    assert_eq!(runner.status().quarantined_count(), 2);

    // 3. No new job can arrive while the Hub has both slots quarantined. An idle cancel
    //    retries only its own slot. A subsequent admission can then clear the other one.
    lingering
        .stop_and_wait(Duration::from_secs(10))
        .expect("cooperatively stop lingering helper");
    assert_eq!(lingering.fallback_signals_sent(), 0);

    assert_eq!(
        runner.cancel_idle_order(&journal, "ord-str-1").unwrap(),
        CancelOrderReply::Finished
    );
    assert_eq!(runner.status().quarantined_count(), 1);
    original.output = serde_json::to_value(MacosCleanupEvidence {
        run_id: "run-str-1".into(),
        runner_name: "runner-strand".into(),
        cleanup_verified: true,
        disposition: CleanupDisposition::RemovedAndAbsent,
    })
    .unwrap();
    assert_eq!(
        journal.get("ord-str-1").unwrap().unwrap().result,
        Some(original)
    );
    assert!(
        journal
            .get("ord-str-2")
            .unwrap()
            .unwrap()
            .result
            .unwrap()
            .output
            .is_null()
    );
    let jit_next = ProtectedJitConfig::try_new("jit-after-clear").unwrap();
    let recovered = runner
        .execute(sample_assignment("ord-str-4", "run-str-4", jit_next))
        .expect("pre-admission quarantine clear must unblock node once helper exited");
    assert_eq!(recovered.exit_code, 0);
    assert!(recovered.cleanup_verified);
    assert!(recovered.output_tail.contains("ran-run-str-4"));
    assert_eq!(runner.status().free_count(), 2);
    assert_eq!(runner.status().quarantined_count(), 0);
    assert!(!root.join("jobs/slot-0/run-str-1").exists());
    assert!(!root.join("jobs/slot-1/run-str-2").exists());
    assert_eq!(
        runner.cancel_idle_order(&journal, "ord-str-2").unwrap(),
        CancelOrderReply::Finished
    );
    let late = journal.get("ord-str-2").unwrap().unwrap().result.unwrap();
    assert!(!late.ok);
    let proof: MacosCleanupEvidence = serde_json::from_value(late.output).unwrap();
    assert!(proof.matches_assignment("run-str-2", "runner-strand"));

    // 4. Startup recovery also clears pre-existing durable Quarantined + Starting slots once
    //    positive absence and cleanup succeed, while preserving them across restarts while blocked.
    drop(runner);
    let startup_state = root.join("state-startup-autoclear");
    let store = DurableStore::new(&startup_state);
    let dir0 = root.join("jobs/slot-0/run-pre-q0");
    let dir1 = root.join("jobs/slot-1/run-pre-s1");
    fs::create_dir_all(&dir0).unwrap();
    fs::create_dir_all(&dir1).unwrap();
    store
        .record_run_started(
            "run-pre-q0",
            "ord-pre-q0",
            "runner-pre-q0",
            SlotId::Slot0,
            Utc::now(),
        )
        .unwrap();
    store
        .save_slot(
            SlotId::Slot0,
            &SlotRecord::Quarantined {
                order_id: Some("ord-pre-q0".into()),
                run_id: Some("run-pre-q0".into()),
                runner_name: Some("runner-pre-q0".into()),
                scope: super::state::QuarantineScope::UnknownProcessSameBoot {
                    boot_id: "boot-test-1".into(),
                },
                job_dir: Some(dir0.clone()),
                reason: "prior transient helper".into(),
                quarantined_at: Utc::now(),
            },
        )
        .unwrap();
    store
        .record_run_started(
            "run-pre-s1",
            "ord-pre-s1",
            "runner-pre-s1",
            SlotId::Slot1,
            Utc::now(),
        )
        .unwrap();
    store
        .save_slot(
            SlotId::Slot1,
            &SlotRecord::Starting {
                order_id: "ord-pre-s1".into(),
                run_id: "run-pre-s1".into(),
                runner_name: "runner-pre-s1".into(),
                boot_id: "boot-test-1".into(),
                job_dir: dir1.clone(),
                started_at: Utc::now(),
            },
        )
        .unwrap();

    // First restart while a runner process is still alive: BOTH remain durably quarantined!
    host.clear_signaled_pgids();
    host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive));
    {
        let r_blocked = NativeRunner::with_host(
            &startup_state,
            test_config(&root, script.clone(), source.clone()),
            host.clone(),
        );
        let rep = r_blocked.recover_on_startup().unwrap();
        assert!(matches!(
            rep.slots[0],
            (
                SlotId::Slot0,
                SlotRecoveryOutcome::RemainedQuarantined { .. }
            )
        ));
        assert!(matches!(
            rep.slots[1],
            (SlotId::Slot1, SlotRecoveryOutcome::Quarantined { .. })
        ));
        assert_eq!(r_blocked.status().quarantined_count(), 2);
        assert!(host.signaled_pgids().is_empty());
        // Durable quarantine records persisted across crash/restart.
        assert!(matches!(
            store.load_slot(SlotId::Slot0),
            super::state::SlotLoad::Present(SlotRecord::Quarantined { .. })
        ));
        assert!(matches!(
            store.load_slot(SlotId::Slot1),
            super::state::SlotLoad::Present(SlotRecord::Quarantined { .. })
        ));
    }

    // Second restart once zero ci-runner processes remain: BOTH clear to free cleanly!
    host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::None));
    let r_clear = NativeRunner::with_host(
        &startup_state,
        test_config(&root, script, source),
        host.clone(),
    );
    let rep_clear = r_clear.recover_on_startup().unwrap();
    assert_eq!(
        rep_clear.slots[0],
        (
            SlotId::Slot0,
            SlotRecoveryOutcome::ClearedQuarantine {
                run_id: Some("run-pre-q0".into()),
            }
        )
    );
    assert_eq!(
        rep_clear.slots[1],
        (
            SlotId::Slot1,
            SlotRecoveryOutcome::ClearedQuarantine {
                run_id: Some("run-pre-s1".into()),
            }
        )
    );
    assert_eq!(r_clear.status().free_count(), 2);
    assert!(!dir0.exists());
    assert!(!dir1.exists());
    assert!(host.signaled_pgids().is_empty());
}

#[test]
fn worker_requires_a_successful_identity_drop_before_exec() {
    let spec = SpawnSpec {
        program: "/usr/bin/id".into(),
        args: vec!["-u".into()],
        current_dir: "/".into(),
        env: Default::default(),
        account: RunnerAccount {
            username: RUNNER_USER.into(),
            uid: RUNNER_UID,
            gid: 20,
            home: "/".into(),
            is_privileged_group_member: false,
        },
    };
    let spawned = spawn_local_unix_runner(&spec, true);
    if effective_uid() == 0 {
        let output = spawned.unwrap().child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            RUNNER_UID.to_string()
        );
    } else {
        assert!(matches!(spawned, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
    }
}

#[test]
fn personal_home_isolation_verifies_effective_access_and_traversal_under_reduced_identity() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();

    // Direct real-FS verification of `probe_dir_isolated_local`.
    // When tests run as non-root (normal dev/CI), `drop_to: None` tests kernel access evaluation
    // against the current unprivileged UID; if run as root, drop to nobody (65534:65534).
    let drop_to = (effective_uid() == 0).then_some((65534_u32, 65534_u32));

    let dir_0750 = root.join("home-0750");
    fs::create_dir(&dir_0750).unwrap();
    fs::set_permissions(&dir_0750, fs::Permissions::from_mode(0o750)).unwrap();
    let err_0750 = probe_dir_isolated_local(&dir_0750, drop_to).unwrap_err();
    assert!(
        err_0750.contains("list"),
        "0750 home must be rejected as listable: {err_0750}"
    );

    // Search/execute-only (`0100`): open fails EACCES, but lstat traversal penetrates -> MUST fail!
    let dir_0100 = root.join("home-0100");
    fs::create_dir(&dir_0100).unwrap();
    fs::set_permissions(&dir_0100, fs::Permissions::from_mode(0o100)).unwrap();
    let err_0100 = probe_dir_isolated_local(&dir_0100, drop_to).unwrap_err();
    assert!(
        err_0100.contains("traverse"),
        "0100 home must be rejected as traversable: {err_0100}"
    );

    // Read-only (`0400`): listable -> MUST fail!
    let dir_0400 = root.join("home-0400");
    fs::create_dir(&dir_0400).unwrap();
    fs::set_permissions(&dir_0400, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(probe_dir_isolated_local(&dir_0400, drop_to).is_err());

    // Write-only (`0200`): access W_OK succeeds -> MUST fail!
    let dir_0200 = root.join("home-0200");
    fs::create_dir(&dir_0200).unwrap();
    fs::set_permissions(&dir_0200, fs::Permissions::from_mode(0o200)).unwrap();
    let err_0200 = probe_dir_isolated_local(&dir_0200, drop_to).unwrap_err();
    assert!(
        err_0200.contains("write"),
        "0200 home must be rejected as writable: {err_0200}"
    );

    // Fully isolated (`0000`): list, traverse, chdir, R_OK, X_OK, W_OK all EACCES -> PASSES!
    let dir_0000 = root.join("home-0000");
    fs::create_dir(&dir_0000).unwrap();
    fs::set_permissions(&dir_0000, fs::Permissions::from_mode(0o000)).unwrap();
    probe_dir_isolated_local(&dir_0000, drop_to)
        .expect("0000 directory must pass effective isolation probe");

    // Missing directory and symlink to 0000 directory fail closed.
    assert!(probe_dir_isolated_local(&root.join("missing-home"), drop_to).is_err());
    let symlink_home = root.join("symlink-home");
    std::os::unix::fs::symlink(&dir_0000, &symlink_home).unwrap();
    let err_sym = probe_dir_isolated_local(&symlink_home, drop_to).unwrap_err();
    assert!(
        err_sym.contains("symlink"),
        "symlink home must fail closed: {err_sym}"
    );

    // Non-root privilege drop failure MUST fail closed (never silently pass).
    if effective_uid() != 0 {
        let err_drop = probe_dir_isolated_local(&dir_0000, Some((RUNNER_UID, 20))).unwrap_err();
        assert!(
            err_drop.contains("reduced runner identity"),
            "failed privilege drop must fail closed: {err_drop}"
        );
    }

    // `verify_local_personal_home_isolation` enumerates personal homes and includes reversible ACL remedy.
    let fake_users = root.join("fake-users");
    let nckrtl_home = fake_users.join("nckrtl");
    let runner_home = fake_users.join("ci-runner");
    fs::create_dir_all(&nckrtl_home).unwrap();
    fs::create_dir_all(&runner_home).unwrap();
    fs::set_permissions(&nckrtl_home, fs::Permissions::from_mode(0o750)).unwrap();
    let current_uid = effective_uid();
    let runner_acct = RunnerAccount {
        username: RUNNER_USER.into(),
        uid: RUNNER_UID,
        gid: 20,
        home: runner_home,
        is_privileged_group_member: false,
    };
    let primary_acct = RunnerAccount {
        username: "nckrtl".into(),
        uid: current_uid,
        gid: 20,
        home: nckrtl_home.clone(),
        is_privileged_group_member: true,
    };
    if current_uid != 0 {
        let drop_err = verify_local_personal_home_isolation(
            &runner_acct,
            Some(&primary_acct),
            &fake_users,
            true,
        )
        .unwrap_err();
        assert!(drop_err.contains("setgroups failed"), "{drop_err}");
        assert!(!drop_err.contains("chmod"), "{drop_err}");

        let iso_err = verify_local_personal_home_isolation(
            &runner_acct,
            Some(&primary_acct),
            &fake_users,
            false,
        )
        .unwrap_err();
        assert!(
            iso_err.contains("user:ci-runner deny list,search"),
            "failure must include reversible ACL remedy: {iso_err}"
        );
        assert!(
            iso_err.contains("chmod -a"),
            "failure must include rollback command: {iso_err}"
        );

        fs::set_permissions(&nckrtl_home, fs::Permissions::from_mode(0o000)).unwrap();
        verify_local_personal_home_isolation(&runner_acct, Some(&primary_acct), &fake_users, false)
            .expect("isolated personal home must pass");
    }

    // NativeRunner preflight refuses job with `ci.macos_personal_home_not_isolated` + `NotCreated`.
    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    host.mutate(|s| {
        s.force_personal_home_isolation =
            Err("personal home /Users/nckrtl is listable by ci-runner".into());
    });
    let runner = NativeRunner::with_host(
        &root.join("state-home-iso"),
        test_config(&root, script, source),
        host,
    );
    let wire = sample_macos_wire_assignment("run-iso-1", "runner-iso-1", "jit-iso-1", 5, 5);
    let mut params = serde_json::to_value(&wire).unwrap();
    let res = runner.execute_order_action("ord.iso.1", uuid::Uuid::new_v4(), &mut params);
    assert!(!res.ok);
    assert_eq!(
        res.error_code.as_deref(),
        Some("ci.macos_personal_home_not_isolated")
    );
    let att: CleanupAttestation = serde_json::from_value(res.output).unwrap();
    assert_eq!(att.common().disposition, CleanupDisposition::NotCreated);
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn launchctl_missing_gui_domain_exit_112_is_classified_conservatively() {
    // Exact verified macOS output on `nick` for missing `gui/503` domain (exit 112).
    assert_eq!(
        classify_launchctl_gui_print(
            RUNNER_UID,
            Some(112),
            "",
            "Could not find domain for user gui: 503\n",
        ),
        RunnerSessionState::Headless
    );
    // Older macOS phrasing with exit 113 and exact domain token.
    assert_eq!(
        classify_launchctl_gui_print(
            RUNNER_UID,
            Some(113),
            "",
            "Could not find domain for \"gui/503\"\n",
        ),
        RunnerSessionState::Headless
    );
    // Active domain (exit 0) -> GuiActive.
    assert!(matches!(
        classify_launchctl_gui_print(RUNNER_UID, Some(0), "gui/503 = {\n}", ""),
        RunnerSessionState::GuiActive(_)
    ));
    // Ambiguous / mismatched / unexpected outputs MUST fail closed as Unknown.
    for (code, stdout, stderr) in [
        (Some(112), "", ""),
        (Some(113), "", "Could not find service \"gui/503\"\n"),
        (Some(112), "", "Could not find domain for user gui: 501\n"),
        (Some(112), "", "Could not find domain for user gui: 5030\n"),
        (
            Some(112),
            "gui/503 = { ... }\n",
            "Could not find domain for user gui: 503\n",
        ),
        (Some(1), "", "Could not find domain for user gui: 503\n"),
        (None, "", "Could not find domain for user gui: 503\n"),
    ] {
        assert!(
            matches!(
                classify_launchctl_gui_print(RUNNER_UID, code, stdout, stderr),
                RunnerSessionState::Unknown(_)
            ),
            "expected Unknown for code={code:?} stdout={stdout:?} stderr={stderr:?}"
        );
    }
}

#[test]
fn per_job_apple_cache_and_home_environment_is_scoped_inside_job_dirs() {
    let tmp = TestTempDir::new();
    let root = tmp.path().to_path_buf();
    let script = write_script(&root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
    let source = create_pinned_runner_source(
        &root,
        r#"#!/bin/sh
set -eu
[ "$CFFIXED_USER_HOME" = "$HOME" ]
[ "$RUSTUP_HOME" = "$HOME/.rustup" ]
[ "$CARGO_HOME" = "$HOME/.cargo" ]
[ -d "$HOME/Library/Caches" ]
[ "$CLANG_MODULE_CACHE_PATH" = "$ORBIT_CI_CACHE_DIR/clang-module-cache" ]
[ "$SWIFTPM_MODULECACHE_OVERRIDE" = "$ORBIT_CI_CACHE_DIR/swift-module-cache" ]
[ "$HOMEBREW_CACHE" = "$ORBIT_CI_CACHE_DIR/homebrew" ]
[ "$HOMEBREW_TEMP" = "$ORBIT_CI_TMP_DIR/homebrew" ]
[ "$HOMEBREW_LOGS" = "$ORBIT_CI_TMP_DIR/homebrew-logs" ]
[ "$DOTNET_CLI_HOME" = "$HOME" ]
[ "$XDG_STATE_HOME" = "$HOME/.local/state" ]
[ "$GIT_CONFIG_GLOBAL" = "$HOME/.gitconfig" ]
[ "$NPM_CONFIG_CACHE" = "$ORBIT_CI_CACHE_DIR/npm" ]
echo "apple-env-scoped-ok"
"#,
    );
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = NativeRunner::with_host(
        &root.join("state-apple-env"),
        test_config(&root, script, source),
        host,
    );
    let jit = ProtectedJitConfig::try_new("jit-apple-env").unwrap();
    let outcome = runner
        .execute(sample_assignment("ord-apple-env", "run-apple-env", jit))
        .expect("Apple cache/home env variables must be scoped inside per-job dirs");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.cleanup_verified);
    assert!(outcome.output_tail.contains("apple-env-scoped-ok"));
}

/// A Mac that is trusted with scale sets, for the tests of what brings their orders. Each job notes its start and runs until
/// [`Self::release`].
#[cfg(target_os = "macos")]
pub(in crate::macos) struct Fixture {
    runner: NativeRunner<OfflineUnixHost>,
    starts: PathBuf,
    gate: PathBuf,
}

#[cfg(target_os = "macos")]
impl Fixture {
    pub(in crate::macos) fn new(root: &Path) -> Self {
        let (starts, gate) = (root.join("starts"), root.join("gate"));
        let script = write_script(root, "bootstrap.sh", MACOS_BOOTSTRAP_CONTRACT);
        let job = format!(
            "#!/bin/sh\nset -eu\necho \"$ORBIT_CI_RUN_ID\" >> \"{}\"\nwhile [ ! -f \"{}\" ]; do sleep 0.02; done\n",
            starts.display(),
            gate.display()
        );
        let source = create_pinned_runner_source(root, &job);
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(root));
        host.mutate(|s| s.profile.runner_session = RunnerSessionState::Headless);
        let config = test_config(root, script, source);
        Self {
            runner: NativeRunner::with_host(&root.join("scaleset"), config, host),
            starts,
            gate,
        }
    }

    /// The parameters of a job's order.
    pub(in crate::macos) fn job(run_id: &str, runner_name: &str, jit: &str) -> serde_json::Value {
        let job = sample_macos_wire_assignment(run_id, runner_name, jit, 60, 10);
        serde_json::to_value(job).unwrap()
    }

    pub(in crate::macos) fn run(
        &self,
        order: &str,
        request: &mut orbit_proto::ActionRequest,
    ) -> orbit_proto::ActionResult {
        self.runner
            .execute_order_action_with_cancel(order, request.id, &mut request.params, None)
    }

    /// The run of each job that started.
    pub(in crate::macos) fn started(&self) -> Vec<String> {
        let starts = fs::read_to_string(&self.starts).unwrap_or_default();
        starts.lines().map(str::to_owned).collect()
    }

    pub(in crate::macos) fn release(&self) {
        fs::write(&self.gate, "").unwrap();
    }
}
