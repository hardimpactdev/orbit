//! Dedicated offline tests for native macOS Scale Set execution using an injected test [`Host`]
//! backed by real local Unix subprocesses, real `flock` host locks, and descriptor-relative
//! `O_NOFOLLOW` filesystem operations.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
    SessionMode,
};
use super::runtime::NativeRunner;
use super::state::{DurableStore, LedgerRecord, SlotRecord};
use super::system::{
    SystemHost, acquire_local_host_lock, effective_uid, inspect_local_pgid,
    inspect_local_pgid_live, local_path_exists, local_process_start_time, local_slot_dir_is_empty,
    prepare_local_job_dirs, remove_local_job_dir, signal_local_pgid, spawn_local_unix_runner,
    verify_local_entrypoint, verify_local_jobs_root, verify_local_runner_source,
};
use super::types::{
    CancelOutcome, JobAssignment, JobDirs, JobTimeouts, MACOS_BOOTSTRAP_CONTRACT,
    ProtectedJitConfig, RUNNER_UID, RUNNER_USER, ScalesetError, SlotId, SlotRecoveryOutcome,
    SlotStatus, TimeoutBounds,
};

#[derive(Clone)]
struct FakeHostState {
    profile: HostProfile,
    account: Option<RunnerAccount>,
    real_process_uid: u32,
    lock_path: PathBuf,
    fail_spawn: Option<String>,
    fail_remove_dir: Option<String>,
    force_inspect_state: Option<ProcessGroupState>,
    force_post_reap_inspect_state: Option<ProcessGroupState>,
    force_runner_processes_state: Option<RunnerProcessesState>,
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
                real_process_uid: uid,
                lock_path,
                fail_spawn: None,
                fail_remove_dir: None,
                force_inspect_state: None,
                force_post_reap_inspect_state: None,
                force_runner_processes_state: None,
                signaled_pgids: Vec::new(),
            })),
        }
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

    fn verify_production_bootstrap(&self) -> Result<(), String> {
        // Offline tests explicitly bypass the production macOS Runner 2.339.0 gate to test the
        // runtime mechanics; production `SystemHost` fail-closed behavior is tested separately.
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
        spawn_local_unix_runner(spec, false)
    }

    fn process_start_time(&self, pid: u32) -> Option<u64> {
        local_process_start_time(pid)
    }

    fn signal_process_group(
        &self,
        pgid: i32,
        signal: ProcessSignal,
    ) -> Result<SignalOutcome, String> {
        self.inner
            .lock()
            .expect("fake host lock")
            .signaled_pgids
            .push((pgid, signal));
        signal_local_pgid(pgid, signal)
    }

    fn inspect_process_group_live(
        &self,
        pgid: i32,
        leader_pid: u32,
        _expected_uid: u32,
    ) -> ProcessGroupState {
        let (forced, real_uid) = {
            let guard = self.inner.lock().expect("fake host lock");
            (guard.force_inspect_state.clone(), guard.real_process_uid)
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
            let guard = self.inner.lock().expect("fake host lock");
            (
                guard.force_inspect_state.clone(),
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
        inspect_local_pgid(pgid, real_uid, expected_leader)
    }

    fn inspect_runner_processes(&self, _expected_uid: u32) -> RunnerProcessesState {
        if let Some(forced) = self
            .inner
            .lock()
            .expect("fake host lock")
            .force_runner_processes_state
            .clone()
        {
            return forced;
        }
        // In non-root offline tests the test process itself shares `real_process_uid`, so default
        // to `SomeAlive` unless a test explicitly injects a positive host-wide `None` proof.
        RunnerProcessesState::SomeAlive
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

/// Canonicalized temp directory root so `O_NOFOLLOW` traversal has zero symlink ancestors on both
/// Linux and macOS (where `/var` -> `/private/var`).
fn canonical_root(tmp: &TempDir) -> PathBuf {
    fs::canonicalize(tmp.path()).expect("canonicalize tempdir")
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
        primary_user: Some("developer".into()),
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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

    // Production `SystemHost` fails closed even if config is enabled + trusted, keeping real Mac
    // activation impossible until Runner 2.339.0 macOS arm64 bootstrap is verified.
    let prod_runner = NativeRunner::new(&root, test_config(&root, script, source));
    let prod_err = prod_runner
        .execute(sample_assignment("ord-prod-1", "run-prod-1", jit))
        .unwrap_err();
    assert_eq!(prod_err.code(), "ci.macos_bootstrap_unsupported");
    assert!(matches!(
        prod_err,
        ScalesetError::UnsupportedProductionBootstrap(_)
    ));

    // Production `SystemHost` also refuses non-root host lock acquisition.
    if effective_uid() != 0 {
        let lock_err = SystemHost::new().acquire_host_lock().unwrap_err();
        assert!(lock_err.contains("requires root"), "{lock_err}");
    }
}

#[test]
fn unsupported_os_arch_session_account_root_controller_install_and_input_are_denied() {
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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

    // Interactive console session refused.
    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
        host.mutate(|s| s.profile.session = SessionMode::Interactive { console_uid: 501 });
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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

    wait_for_file(&gate_dir.join("ready-proj-a-run-1"), Duration::from_secs(5));
    wait_for_file(&gate_dir.join("ready-proj-b-run-2"), Duration::from_secs(5));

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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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

    wait_for_file(&report_dir.join("ready-run-iso-1"), Duration::from_secs(5));
    wait_for_file(&report_dir.join("ready-run-iso-2"), Duration::from_secs(5));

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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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

    wait_for_file(&ready, Duration::from_secs(5));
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
        CancelOutcome::Fenced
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

    wait_for_file(&gate_dir.join("ready-a"), Duration::from_secs(5));
    wait_for_file(&gate_dir.join("ready-b"), Duration::from_secs(5));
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
        CancelOutcome::Signaled
    );

    let err_a = t_a.join().unwrap().unwrap_err();
    assert_eq!(err_a.code(), "operation.cancelled");
    assert!(err_a.cleanup_verified());
    assert_eq!(err_a.quarantined_slot(), None);
    assert_eq!(err_a.into_action_error().code(), "operation.cancelled");

    assert!(
        wait_until_pid_absent(grandchild_pid, Duration::from_secs(2)),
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
        CancelOutcome::AlreadyFinished
    );
}

#[test]
fn failed_startup_cleans_up_and_releases_slot() {
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
    let started = Instant::now();
    let err = runner
        .execute(JobAssignment {
            order_id: "ord-timeout-1",
            run_id: "run-timeout-1",
            runner_name: "runner-timeout",
            jit_config: jit,
            timeouts: JobTimeouts {
                run: Duration::from_millis(200),
                cleanup: Duration::from_secs(2),
            },
        })
        .unwrap_err();
    assert_eq!(err.code(), "ci.runner_timeout");
    assert!(err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took too long: {:?}",
        started.elapsed()
    );

    if pid_file.exists() {
        let gpid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_until_pid_absent(gpid, Duration::from_secs(2)),
            "grandchild {gpid} survived timeout SIGKILL"
        );
    }
    assert!(!root.join("jobs/slot-0/run-timeout-1").exists());
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn normal_exit_kills_stray_grandchild_before_release() {
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
        wait_until_pid_absent(gpid, Duration::from_secs(2)),
        "stray grandchild {gpid} was not killed before slot release"
    );
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn unverified_cleanup_durably_quarantines_slot_across_restart_and_limits_capacity() {
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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

    // 2. Simulate daemon restart: new NativeRunner loads durable quarantine and startup recovery
    //    keeps Slot0 quarantined.
    host.mutate(|s| s.force_inspect_state = None);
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

    // 3. Only 1 job (Slot1) can run while Slot0 is quarantined; a 2nd concurrent job waits upstream.
    let r_hold = Arc::clone(&restarted);
    let t_hold = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new("jit-hold").unwrap();
        r_hold.execute(sample_assignment("ord-hold-1", "run-hold-slot1", jit))
    });
    wait_for_file(&gate_dir.join("ready-slot1"), Duration::from_secs(5));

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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
            .save_order(
                "ord-crashed-active",
                &LedgerRecord::Started {
                    order_id: "ord-crashed-active".into(),
                    run_id: "run-crashed-active".into(),
                    slot: 0,
                    started_at: Utc::now(),
                },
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
        assert_eq!(replay_err.code(), "ci.scaleset_interrupted");
        assert_eq!(
            runner.cancel_order("ord-crashed-active").unwrap(),
            CancelOutcome::Recovering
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
        let mut unrelated = cmd.spawn().unwrap();
        let pid = unrelated.id();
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
        // Clean up our test subprocess.
        let _ = unrelated.kill();
        let _ = unrelated.wait();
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
        let job_dir = root.join("case-d-jobs/slot-0/run-old-boot");
        fs::create_dir_all(&job_dir).unwrap();
        let store = DurableStore::new(&state_dir);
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
    wait_for_file(&gate_dir.join("ready"), Duration::from_secs(5));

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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
    let script = write_script(&root, "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let state_dir = root.join("starting-q-state");
    let store = DurableStore::new(&state_dir);

    let job_dir_0 = root.join("jobs/slot-0/run-starting");
    fs::create_dir_all(&job_dir_0).unwrap();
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
    host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive));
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
    let escaped_pid_file = root.join("escaped-holder.pid");

    // Spawn a descendant in a NEW session (`setsid`) so it escapes the job's process group while
    // intentionally keeping stdout open (`sleep 30`).
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
if command -v setsid >/dev/null 2>&1; then
    setsid sh -c 'echo $$ > "{pid_file}"; exec sleep 30' </dev/null &
else
    python3 -c 'import os, time; os.setsid(); open("{pid_file}", "w").write(str(os.getpid())); time.sleep(30)' </dev/null &
fi
while [ ! -s "{pid_file}" ]; do sleep 0.01; done
echo "leader-exiting-with-escaped-pipe-holder"
exit 0
"#,
        pid_file = escaped_pid_file.display(),
    );
    let script = write_script(&root, "escaped_pipe.sh", &script_body);
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
    let runner = NativeRunner::with_host(
        &root.join("state"),
        test_config(&root, script, source),
        host.clone(),
    );

    let jit = ProtectedJitConfig::try_new("jit-escaped-pipe").unwrap();
    let started = Instant::now();
    let err = runner
        .execute(JobAssignment {
            order_id: "ord-escaped-1",
            run_id: "run-escaped-1",
            runner_name: "runner-escaped",
            jit_config: jit,
            timeouts: JobTimeouts {
                run: Duration::from_secs(5),
                cleanup: Duration::from_secs(2),
            },
        })
        .unwrap_err();
    let elapsed = started.elapsed();

    // Must NOT hang on the escaped pipe holder; must return promptly and quarantine fail-closed.
    assert!(
        elapsed < Duration::from_secs(4),
        "escaped pipe holder blocked teardown too long: {elapsed:?}"
    );
    assert_eq!(err.code(), "ci.runner_cleanup_unverified");
    assert!(!err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), Some(SlotId::Slot0));
    assert!(matches!(
        runner.status().get(SlotId::Slot0),
        SlotStatus::Quarantined { .. }
    ));

    // Same-boot quarantine clear MUST be refused while escaped process exists (no positive proof).
    host.mutate(|s| s.force_runner_processes_state = Some(RunnerProcessesState::SomeAlive));
    assert!(runner.try_clear_quarantine(SlotId::Slot0).is_err());

    // Clean up our escaped test helper process so the test leaves zero stray processes.
    let escaped_pid: i32 = fs::read_to_string(&escaped_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: terminating our own test helper process created in this test.
    unsafe {
        libc::kill(escaped_pid, libc::SIGKILL);
    }
    let _ = wait_until_pid_absent(escaped_pid, Duration::from_secs(2));
}

#[test]
fn post_reap_alive_pgid_is_never_signalled_and_quarantines_slot() {
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
    let jit = ProtectedJitConfig::try_new("jit-symlink-test").unwrap();

    // 1. Symlink ancestor of runner_entrypoint is refused.
    let real_bin = root.join("real-bin");
    fs::create_dir_all(&real_bin).unwrap();
    let real_script = write_script(&real_bin, "entry.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let link_bin = root.join("link-bin");
    std::os::unix::fs::symlink(&real_bin, &link_bin).unwrap();
    let source = create_pinned_runner_source(&root, "#!/bin/sh\nexit 0\n");

    {
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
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
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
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
        let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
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
    let host = OfflineUnixHost::trusted_macos_arm64(host_lock_path(&root));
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
    let tmp = TempDir::new().unwrap();
    let root = canonical_root(&tmp);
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
        Duration::from_secs(5),
    );
    wait_for_file(
        &report_dir.join("ready-run-stage-2"),
        Duration::from_secs(5),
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
