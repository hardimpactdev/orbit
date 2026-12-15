//! Dedicated offline tests for native macOS Scale Set execution using an injected test [`Host`]
//! backed by real local Unix subprocesses.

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
    Host, ProcessGroupState, ProcessSignal, SignalOutcome, SpawnSpec, SpawnedProcess,
};
use super::policy::{
    HostArch, HostOs, HostProfile, HostTrust, NativeExecution, NativeRunnerConfig, RunnerAccount,
    SessionMode,
};
use super::runtime::NativeRunner;
use super::state::{DurableStore, SlotRecord};
use super::system::{
    effective_uid, inspect_local_pgid, local_path_exists, prepare_local_job_dirs,
    remove_local_job_dir, signal_local_pgid, spawn_local_unix_runner, verify_local_entrypoint,
};
use super::types::{
    CancelOutcome, JobAssignment, JobDirs, JobTimeouts, ProtectedJitConfig, RUNNER_UID,
    RUNNER_USER, ScalesetError, SlotId, SlotRecoveryOutcome, SlotStatus, TimeoutBounds,
};

#[derive(Clone)]
struct FakeHostState {
    profile: HostProfile,
    account: Option<RunnerAccount>,
    real_process_uid: u32,
    fail_spawn: Option<String>,
    fail_remove_dir: Option<String>,
    force_inspect_state: Option<ProcessGroupState>,
    signaled_pgids: Vec<(i32, ProcessSignal)>,
}

/// Injected offline host that simulates macOS ARM64 `ci-runner` (UID 503) metadata while running
/// **real local Unix subprocesses**, real process groups, real stdin pipes, and real `0700`
/// filesystem directories.
#[derive(Clone)]
struct OfflineUnixHost {
    inner: Arc<Mutex<FakeHostState>>,
}

impl OfflineUnixHost {
    fn trusted_macos_arm64() -> Self {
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
                fail_spawn: None,
                fail_remove_dir: None,
                force_inspect_state: None,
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
}

impl Host for OfflineUnixHost {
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
        // Offline non-root tests cannot chown scripts to root, so enforce every check except
        // root UID ownership.
        verify_local_entrypoint(path, false)
    }

    fn prepare_job_dirs(
        &self,
        jobs_root: &Path,
        slot: SlotId,
        run_id: &str,
        _account: &RunnerAccount,
    ) -> Result<JobDirs, String> {
        prepare_local_job_dirs(jobs_root, slot, run_id, None)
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

    fn inspect_process_group(&self, pgid: i32, _expected_uid: u32) -> ProcessGroupState {
        let (forced, real_uid) = {
            let guard = self.inner.lock().expect("fake host lock");
            (guard.force_inspect_state.clone(), guard.real_process_uid)
        };
        if let Some(state) = forced {
            return state;
        }
        inspect_local_pgid(pgid, real_uid)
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
        remove_local_job_dir(path)
    }

    fn path_exists(&self, path: &Path) -> Result<bool, String> {
        local_path_exists(path)
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write test script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn fast_timeout_bounds() -> TimeoutBounds {
    TimeoutBounds {
        min_run: Duration::from_millis(50),
        max_run: Duration::from_secs(60),
        min_cleanup: Duration::from_millis(50),
        max_cleanup: Duration::from_secs(30),
    }
}

fn test_config(tmp: &TempDir, script: PathBuf) -> NativeRunnerConfig {
    NativeRunnerConfig {
        execution: NativeExecution::Enabled,
        trust: HostTrust::Trusted,
        primary_user: Some("developer".into()),
        runner_entrypoint: script,
        jobs_root: tmp.path().join("jobs"),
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
fn disabled_by_default_and_untrusted_host_are_denied() {
    let tmp = TempDir::new().unwrap();
    let script = write_script(tmp.path(), "runner.sh", "#!/bin/sh\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64();
    let jit = ProtectedJitConfig::try_new("eyJ0b2tlbiI6ImFiYyJ9").unwrap();

    // Default config is disabled and untrusted.
    let default_cfg = NativeRunnerConfig::default();
    assert_eq!(default_cfg.execution, NativeExecution::Disabled);
    assert_eq!(default_cfg.trust, HostTrust::Untrusted);

    let runner = NativeRunner::with_host(tmp.path(), default_cfg, host.clone());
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
    let mut untrusted_cfg = test_config(&tmp, script);
    untrusted_cfg.trust = HostTrust::Untrusted;
    let runner = NativeRunner::with_host(tmp.path(), untrusted_cfg, host);
    let err = runner
        .execute(sample_assignment("ord-untrusted-1", "run-untrusted-1", jit))
        .unwrap_err();
    assert_eq!(err, ScalesetError::UntrustedHost);
    assert_eq!(err.code(), "ci.macos_untrusted_host");
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn unsupported_os_arch_session_account_install_and_input_are_denied() {
    let tmp = TempDir::new().unwrap();
    let script = write_script(tmp.path(), "runner.sh", "#!/bin/sh\nexit 0\n");
    let jit = ProtectedJitConfig::try_new("eyJ0b2tlbiI6InZhbGlkIn0=").unwrap();

    // Non-macOS OS refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.profile.os = HostOs::Other("linux".into()));
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment("ord-os", "run-os", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_unsupported_host");

    // x86_64 architecture refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.profile.arch = HostArch::Other("x86_64".into()));
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment("ord-arch", "run-arch", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_unsupported_arch");

    // Interactive console session refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.profile.session = SessionMode::Interactive { console_uid: 501 });
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment("ord-gui", "run-gui", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_not_headless");

    // Unknown console session refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.profile.session = SessionMode::Unknown("stat failed".into()));
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment(
            "ord-unknown-session",
            "run-unknown-session",
            jit,
        ))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_not_headless");

    // Wrong runner UID (not 503) refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.account.as_mut().unwrap().uid = 502);
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment("ord-uid", "run-uid", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_account_invalid");

    // Privileged admin group membership refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.account.as_mut().unwrap().is_privileged_group_member = true);
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment("ord-admin", "run-admin", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_account_invalid");

    // Missing runner account refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.account = None);
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment(
            "ord-missing-acct",
            "run-missing-acct",
            jit,
        ))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_account_invalid");

    // `primary_user` aliasing `ci-runner` refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    let mut cfg = test_config(&tmp, script.clone());
    cfg.primary_user = Some(RUNNER_USER.into());
    let runner = NativeRunner::with_host(tmp.path(), cfg, host);
    let err = runner
        .execute(sample_assignment("ord-primary", "run-primary", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_account_invalid");

    // Agent running under unrelated non-root UID refused.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.profile.effective_uid = 501);
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script.clone()), host);
    let err = runner
        .execute(sample_assignment("ord-euid", "run-euid", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_account_invalid");

    // World-writable runner entrypoint refused.
    let bad_script = write_script(tmp.path(), "writable.sh", "#!/bin/sh\nexit 0\n");
    fs::set_permissions(&bad_script, fs::Permissions::from_mode(0o777)).unwrap();
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, bad_script), host);
    let err = runner
        .execute(sample_assignment("ord-writable", "run-writable", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_install_untrusted");

    // Symlink runner entrypoint refused.
    let link_path = tmp.path().join("link.sh");
    std::os::unix::fs::symlink(&script, &link_path).unwrap();
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, link_path), host);
    let err = runner
        .execute(sample_assignment("ord-symlink", "run-symlink", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.macos_runner_install_untrusted");

    // Invalid JIT configs and production timeout bounds refused.
    for bad in ["", "has space", "line\nbreak", "has\0nul", "tab\there"] {
        assert!(ProtectedJitConfig::try_new(bad).is_err(), "{bad:?}");
    }
    let host = OfflineUnixHost::trusted_macos_arm64();
    let mut prod_bounds_cfg = test_config(&tmp, script);
    prod_bounds_cfg.timeout_bounds = TimeoutBounds::default();
    let runner = NativeRunner::with_host(tmp.path(), prod_bounds_cfg, host);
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

#[test]
fn two_host_wide_slots_overlap_third_waits_upstream_and_reuses_released_slot() {
    let tmp = TempDir::new().unwrap();
    let gate_dir = tmp.path().join("gates");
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
    let script = write_script(tmp.path(), "overlap.sh", &script_body);
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = Arc::new(NativeRunner::with_host(
        tmp.path(),
        test_config(&tmp, script),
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
    assert!(!tmp.path().join("jobs/slot-0/proj-c-run-3").exists());
    assert!(!tmp.path().join("jobs/slot-1/proj-c-run-3").exists());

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
fn private_work_home_tmp_cache_isolated_per_job_and_readonly_files_cleaned() {
    let tmp = TempDir::new().unwrap();
    let report_dir = tmp.path().join("reports");
    fs::create_dir_all(&report_dir).unwrap();
    let release = report_dir.join("release");

    // Set a parent secret env var to verify `env_clear()` prevents leakage.
    let script_body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r _jit
printf "PWD=%s\nHOME=%s\nTMPDIR=%s\nTEMP=%s\nTMP=%s\nCACHE=%s\nLEAK=%s\n" \
    "$(pwd)" "$HOME" "$TMPDIR" "$TEMP" "$TMP" "$XDG_CACHE_HOME" "${{ORBIT_TEST_LEAK_CANARY:-absent}}" \
    > "{reports}/$ORBIT_CI_RUN_ID.env"
# Write into every private dir, including a read-only 0500/0444 tree like Go module caches.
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
    let script = write_script(tmp.path(), "isolate.sh", &script_body);
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = Arc::new(NativeRunner::with_host(
        tmp.path(),
        test_config(&tmp, script),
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

    // Verify all 4 directories per job exist with strict 0700 permissions and disjoint paths.
    let mut seen_paths = HashSet::new();
    let mut job_roots = Vec::new();
    for slot in SlotId::ALL {
        let slot_dir = tmp.path().join("jobs").join(slot.label());
        let entries: Vec<_> = fs::read_dir(&slot_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "expected 1 job dir in {slot}");
        let root = entries[0].clone();
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for sub in ["work", "home", "tmp", "cache"] {
            let p = root.join(sub);
            assert!(p.is_dir(), "missing {}", p.display());
            assert_eq!(
                fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert!(seen_paths.insert(p), "duplicate job subdir");
        }
        job_roots.push(root);
    }

    fs::write(&release, b"go").unwrap();
    let out1 = t1.join().unwrap().unwrap();
    let out2 = t2.join().unwrap().unwrap();
    assert!(out1.cleanup_verified);
    assert!(out2.cleanup_verified);

    // Every job directory (including 0500/0444 read-only subtrees) is completely removed.
    for root in job_roots {
        assert!(!root.exists(), "job root leaked: {}", root.display());
    }

    // Confirm isolated env vars per job and zero leaked parent env.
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
fn private_jit_secret_via_stdin_never_in_argv_env_logs_errors_or_disk() {
    let tmp = TempDir::new().unwrap();
    let canary = "CANARY_JIT_SECRET_987654321_XYZ";
    let jit = ProtectedJitConfig::try_new(canary).unwrap();
    let assignment = sample_assignment("ord-secret-1", "run-secret-1", jit);

    // Debug formatting always redacts.
    assert!(!format!("{jit:?}").contains(canary));
    assert!(format!("{jit:?}").contains("REDACTED"));
    assert!(!format!("{assignment:?}").contains(canary));

    let marker_dir = tmp.path().join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let ready = marker_dir.join("ready");
    let release = marker_dir.join("release");

    let script_body = format!(
        r#"#!/bin/sh
set -eu
# Verify secret is NOT in argv and NOT in initial env.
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
# Deliberately echo secret to both stdout and stderr to test output redaction.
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
    let script = write_script(tmp.path(), "secret_check.sh", &script_body);
    let host = OfflineUnixHost::trusted_macos_arm64();
    let state_dir = tmp.path().join("state");
    let runner = Arc::new(NativeRunner::with_host(
        &state_dir,
        test_config(&tmp, script),
        host,
    ));

    let r = Arc::clone(&runner);
    let handle = thread::spawn(move || {
        let jit = ProtectedJitConfig::try_new(canary).unwrap();
        r.execute(sample_assignment("ord-secret-1", "run-secret-1", jit))
    });

    wait_for_file(&ready, Duration::from_secs(5));
    // Scan every durable file under `state_dir` and `jobs` while the job is running.
    assert_no_file_contains(&state_dir, canary);
    assert_no_file_contains(&tmp.path().join("jobs"), canary);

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
    let gate_dir = tmp.path().join("cancel-gates");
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
    let script = write_script(tmp.path(), "cancel.sh", &script_body);
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = Arc::new(NativeRunner::with_host(
        tmp.path(),
        test_config(&tmp, script),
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

    // Cancel ONLY order A.
    assert_eq!(
        runner.cancel_order("ord-cancel-a").unwrap(),
        CancelOutcome::Signaled
    );

    let err_a = t_a.join().unwrap().unwrap_err();
    assert_eq!(err_a.code(), "operation.cancelled");
    assert!(err_a.cleanup_verified());
    assert_eq!(err_a.quarantined_slot(), None);
    assert_eq!(err_a.into_action_error().code(), "operation.cancelled");

    // Grandchild in Job A's process group must be completely gone.
    assert!(
        wait_until_pid_absent(grandchild_pid, Duration::from_secs(2)),
        "grandchild {grandchild_pid} survived process-group cancel"
    );

    // One slot is free while Job B is still running untouched.
    assert_eq!(runner.status().active_count(), 1);
    assert_eq!(runner.status().free_count(), 1);

    // Release Job B and confirm it completes normally.
    fs::write(&release_b, b"go").unwrap();
    let out_b = t_b.join().unwrap().expect("job B survived job A cancel");
    assert_eq!(out_b.exit_code, 0);
    assert!(out_b.cleanup_verified);
    assert!(out_b.output_tail.contains("b-survived"));
    assert_eq!(runner.status().free_count(), 2);

    // Cancelling an already-finished order reports AlreadyFinished.
    assert_eq!(
        runner.cancel_order("ord-keep-b").unwrap(),
        CancelOutcome::AlreadyFinished
    );
}

#[test]
fn failed_startup_cleans_up_and_releases_slot() {
    let tmp = TempDir::new().unwrap();
    let script = write_script(tmp.path(), "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| s.fail_spawn = Some("simulated exec failure".into()));
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script), host.clone());

    let jit = ProtectedJitConfig::try_new("jit-fail-start").unwrap();
    let err = runner
        .execute(sample_assignment("ord-start-fail", "run-start-fail", jit))
        .unwrap_err();
    assert_eq!(err.code(), "ci.runner_start_failed");
    assert!(err.cleanup_verified());
    assert_eq!(err.quarantined_slot(), None);
    assert_eq!(runner.status().free_count(), 2);
    assert!(!tmp.path().join("jobs/slot-0/run-start-fail").exists());

    // Slot is cleanly reusable once spawn succeeds.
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
    let pid_file = tmp.path().join("timeout-grandchild.pid");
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
    let script = write_script(tmp.path(), "timeout.sh", &script_body);
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script), host);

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
    assert!(!tmp.path().join("jobs/slot-0/run-timeout-1").exists());
    assert_eq!(runner.status().free_count(), 2);
}

#[test]
fn normal_exit_kills_stray_grandchild_before_release() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("stray-grandchild.pid");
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
    let script = write_script(tmp.path(), "stray.sh", &script_body);
    let host = OfflineUnixHost::trusted_macos_arm64();
    let runner = NativeRunner::with_host(tmp.path(), test_config(&tmp, script), host);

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
    let gate_dir = tmp.path().join("q-gates");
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
    let script = write_script(tmp.path(), "quarantine.sh", &script_body);
    let state_dir = tmp.path().join("state");

    // 1. Force uncertain process-group state during cleanup -> Slot0 must be durably quarantined.
    let host = OfflineUnixHost::trusted_macos_arm64();
    host.mutate(|s| {
        s.force_inspect_state = Some(ProcessGroupState::Uncertain("simulated EPERM".into()));
    });
    let runner =
        NativeRunner::with_host(&state_dir, test_config(&tmp, script.clone()), host.clone());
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

    // 2. Simulate daemon restart: new NativeRunner loads durable quarantine and startup recovery
    //    keeps Slot0 quarantined.
    host.mutate(|s| s.force_inspect_state = None);
    let restarted = Arc::new(NativeRunner::with_host(
        &state_dir,
        test_config(&tmp, script.clone()),
        host.clone(),
    ));
    let report = restarted.recover_on_startup();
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

    // 4. Explicit quarantine clear succeeds once process group is absent and dir is removed.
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
fn startup_recovery_handles_active_starting_uncertain_reboot_corrupt_and_replay() {
    let tmp = TempDir::new().unwrap();
    let script = write_script(tmp.path(), "ok.sh", "#!/bin/sh\nIFS= read -r _\nexit 0\n");

    // Case A: Active leftover real Unix subprocess group on same boot -> safely killed & recovered.
    {
        let state_dir = tmp.path().join("case-a-state");
        let jobs_dir = tmp.path().join("case-a-jobs");
        let job_dir = jobs_dir.join("slot-0/run-crashed-active");
        fs::create_dir_all(&job_dir).unwrap();
        let store = DurableStore::new(&state_dir);

        // Spawn a real detached subprocess group simulating an orphaned runner after agent crash.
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

        // Keep a background thread ready to reap our direct test child once recovery kills it so
        // it doesn't sit as a zombie owned by this test process.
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
                    job_dir: job_dir.clone(),
                    started_at: Utc::now(),
                },
            )
            .unwrap();
        store
            .save_order(
                "ord-crashed-active",
                &super::state::LedgerRecord::Started {
                    order_id: "ord-crashed-active".into(),
                    run_id: "run-crashed-active".into(),
                    slot: 0,
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64();
        let mut cfg = test_config(&tmp, script.clone());
        cfg.jobs_root = jobs_dir;
        let runner = NativeRunner::with_host(&state_dir, cfg, host);

        // Fail-closed before recover_on_startup: Slot0 is NOT free yet.
        assert!(matches!(
            runner.status().get(SlotId::Slot0),
            SlotStatus::Quarantined { .. }
        ));

        let report = runner.recover_on_startup();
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

    // Case B: Starting record (uncertain spawn) & Corrupt JSON both fail closed into quarantine.
    {
        let state_dir = tmp.path().join("case-b-state");
        let store = DurableStore::new(&state_dir);
        store
            .save_slot(
                SlotId::Slot0,
                &SlotRecord::Starting {
                    order_id: "ord-starting".into(),
                    run_id: "run-starting".into(),
                    runner_name: "runner-start".into(),
                    boot_id: "boot-test-1".into(),
                    job_dir: tmp.path().join("case-b-jobs/slot-0/run-starting"),
                    started_at: Utc::now(),
                },
            )
            .unwrap();
        let corrupt_path = store.slot_path(SlotId::Slot1);
        fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        fs::write(&corrupt_path, b"{not valid json").unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64();
        let runner = NativeRunner::with_host(&state_dir, test_config(&tmp, script.clone()), host);
        let report = runner.recover_on_startup();
        assert!(matches!(
            report.slots[0],
            (SlotId::Slot0, SlotRecoveryOutcome::Quarantined { .. })
        ));
        assert!(matches!(
            report.slots[1],
            (SlotId::Slot1, SlotRecoveryOutcome::Quarantined { .. })
        ));
        assert_eq!(runner.status().quarantined_count(), 2);
    }

    // Case C: Active slot with Uncertain PGID ownership -> NEVER signalled, transitions to quarantine.
    {
        let state_dir = tmp.path().join("case-c-state");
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
                    job_dir: tmp.path().join("case-c-jobs/slot-0/run-uncertain-pgid"),
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64();
        host.mutate(|s| {
            s.force_inspect_state = Some(ProcessGroupState::Uncertain(
                "different uid owns pgid".into(),
            ));
        });
        let runner =
            NativeRunner::with_host(&state_dir, test_config(&tmp, script.clone()), host.clone());
        let report = runner.recover_on_startup();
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
        let state_dir = tmp.path().join("case-d-state");
        let job_dir = tmp.path().join("case-d-jobs/slot-0/run-old-boot");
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
                    job_dir: job_dir.clone(),
                    started_at: Utc::now(),
                },
            )
            .unwrap();

        let host = OfflineUnixHost::trusted_macos_arm64();
        let runner =
            NativeRunner::with_host(&state_dir, test_config(&tmp, script.clone()), host.clone());
        let report = runner.recover_on_startup();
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
        let state_dir = tmp.path().join("case-e-state");
        let host = OfflineUnixHost::trusted_macos_arm64();
        let runner = NativeRunner::with_host(&state_dir, test_config(&tmp, script), host);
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
