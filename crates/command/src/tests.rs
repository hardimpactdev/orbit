use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use super::*;

fn sh(script: &str, timeout: Duration) -> BoundedCommand {
    let mut command = BoundedCommand::new("/bin/sh", timeout);
    command.args(["-c", script]);
    command
}

/// Whether a process id still names a live (not zombie-reaped) process, waiting up to two seconds for it to go: a killed
/// grandchild is reparented and reaped by init or launchd shortly after it dies.
fn gone(pid: libc::pid_t) -> bool {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pids(stdout: &[u8]) -> Vec<libc::pid_t> {
    String::from_utf8_lossy(stdout)
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect()
}

#[test]
fn exit_zero_captures_both_streams() {
    let out = sh("printf out; printf err >&2", Duration::from_secs(10))
        .run()
        .expect("runs");
    assert!(out.success());
    assert_eq!(out.code(), Some(0));
    assert_eq!(out.stdout, b"out");
    assert_eq!(out.stderr, b"err");
    assert!(!out.stdout_truncated && !out.stderr_truncated);
}

#[test]
fn non_zero_exit_is_an_output_not_an_error() {
    let out = sh("echo nope >&2; echo half; exit 7", Duration::from_secs(10))
        .run()
        .expect("runs");
    assert!(!out.success());
    assert_eq!(out.code(), Some(7));
    assert_eq!(out.stdout_lossy(), "half\n");
    assert_eq!(out.stderr_lossy(), "nope");
}

#[test]
fn a_signal_has_no_code() {
    let out = sh("kill -TERM $$", Duration::from_secs(10))
        .run()
        .expect("runs");
    assert_eq!(out.code(), None);
}

#[test]
fn a_missing_program_fails_to_spawn() {
    let error = BoundedCommand::new("/nonexistent/orbit-command-test", Duration::from_secs(1))
        .run()
        .expect_err("no such program");
    assert!(matches!(error, Error::Spawn(_)));
}

#[test]
fn args_env_and_folder_reach_the_child() {
    let folder = std::env::temp_dir().canonicalize().expect("temp folder");
    let mut command = BoundedCommand::new("/bin/sh", Duration::from_secs(10));
    command
        .args([
            "-c",
            "printf '%s|%s|%s|%s' \"$1\" \"$KEEP\" \"${HOME-unset}\" \"$(pwd -P)\"",
            "sh",
            "one arg",
        ])
        .env_clear()
        .env("KEEP", "kept")
        .current_dir(&folder);
    let out = command.run().expect("runs");
    assert_eq!(
        out.stdout_lossy(),
        format!("one arg|kept|unset|{}", folder.display())
    );
}

#[test]
fn stdin_is_null_without_input() {
    // `cat` on `/dev/null` ends at once; on an inherited terminal or pipe it would wait.
    let out = BoundedCommand::new("cat", Duration::from_secs(5))
        .run()
        .expect("runs");
    assert!(out.success());
    assert_eq!(out.stdout, b"");
}

#[test]
fn from_argv_splits_program_and_arguments() {
    assert!(BoundedCommand::from_argv::<&str>(&[], Duration::from_secs(1)).is_none());
    let out = BoundedCommand::from_argv(&["echo", "a", "b"], Duration::from_secs(5))
        .expect("argv")
        .run()
        .expect("runs");
    assert_eq!(out.stdout_lossy(), "a b\n");
}

#[test]
fn timeout_kills_the_whole_group_and_reaps() {
    // The child starts a grandchild that holds both pipes open, prints both ids, then waits.
    let started = Instant::now();
    let error = sh("sleep 60 & echo $$ $!; wait", Duration::from_millis(300))
        .run()
        .expect_err("times out");
    let elapsed = started.elapsed();
    assert!(error.is_timeout(), "{error:?}");
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    let partial = error.partial().expect("partial output");
    let ids = pids(&partial.stdout);
    assert_eq!(ids.len(), 2, "child and grandchild ids: {ids:?}");
    for pid in ids {
        assert!(gone(pid), "process {pid} survived the timeout");
    }
}

#[test]
fn timeout_kills_a_grandchild_that_outlives_its_parent() {
    // The child exits at once, but its grandchild keeps the output pipes open: the run must not wait 60 s for them.
    let started = Instant::now();
    let error = sh("sleep 60 & echo $!", Duration::from_millis(300))
        .run()
        .expect_err("pipes stay open past the limit");
    assert!(error.is_timeout(), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    let ids = pids(&error.partial().expect("partial").stdout);
    assert_eq!(ids.len(), 1);
    assert!(gone(ids[0]), "grandchild survived");
}

#[test]
fn a_past_deadline_never_starts_the_program() {
    let mut command = sh("echo ran", Duration::from_secs(10));
    command.deadline(Instant::now());
    let error = command.run().expect_err("deadline passed");
    assert!(error.is_timeout());
    assert_eq!(error.partial().expect("partial").stdout, b"");
}

#[test]
fn the_earlier_of_deadline_and_timeout_stops_the_run() {
    let started = Instant::now();
    let mut command = sh("sleep 30", Duration::from_secs(30));
    command.deadline(Instant::now() + Duration::from_millis(200));
    let error = command.run().expect_err("deadline");
    assert!(error.is_timeout());
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn output_past_the_cap_is_truncated_without_deadlock() {
    // 512 KiB on each stream, far above both the 16 KiB cap and a 64 KiB pipe buffer.
    let mut command = sh(
        "head -c 524288 /dev/zero; head -c 524288 /dev/zero >&2; echo done >&2",
        Duration::from_secs(20),
    );
    command.output_limit(16 * 1024);
    let out = command.run().expect("runs");
    assert!(out.success());
    assert_eq!(out.stdout.len(), 16 * 1024);
    assert_eq!(out.stderr.len(), 16 * 1024);
    assert!(out.stdout_truncated && out.stderr_truncated);
}

#[test]
fn separate_caps_apply_per_stream() {
    let mut command = sh(
        "printf 0123456789; printf abcdef >&2",
        Duration::from_secs(5),
    );
    command.stdout_limit(4).stderr_limit(100);
    let out = command.run().expect("runs");
    assert_eq!(out.stdout, b"0123");
    assert!(out.stdout_truncated);
    assert_eq!(out.stderr, b"abcdef");
    assert!(!out.stderr_truncated);
}

#[test]
fn overflow_kill_stops_the_group() {
    let started = Instant::now();
    let mut command = sh(
        "echo $$; while :; do head -c 65536 /dev/zero; done",
        Duration::from_secs(30),
    );
    command.output_limit(16 * 1024).on_overflow(Overflow::Kill);
    let error = command.run().expect_err("overflows");
    assert!(matches!(error, Error::OutputLimit(_)), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let partial = error.partial().expect("partial");
    assert_eq!(partial.stdout.len(), 16 * 1024);
    let ids = pids(
        partial
            .stdout
            .split(|byte| *byte == 0)
            .next()
            .unwrap_or_default(),
    );
    assert_eq!(ids.len(), 1);
    assert!(gone(ids[0]), "child survived the overflow");
}

#[test]
fn discarded_streams_are_not_captured() {
    let mut command = sh("echo out; echo err >&2", Duration::from_secs(5));
    command.discard_stdout().discard_stderr();
    let out = command.run().expect("runs");
    assert!(out.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
}

#[test]
fn large_stdin_and_large_output_do_not_deadlock() {
    // 1 MiB in; `cat` echoes it to standard output while `tee` copies it to standard error, so all three pipes are full
    // at once.
    let input: Vec<u8> = (0..1024 * 1024)
        .map(|at: usize| u8::try_from(at % 251).expect("below 256"))
        .collect();
    let mut command = sh("tee /dev/stderr", Duration::from_secs(30));
    command.stdin(input.clone());
    let out = command.run().expect("runs");
    assert!(out.success(), "{out:?}");
    assert_eq!(out.stdout, input);
    assert_eq!(out.stderr, input);
}

#[test]
fn a_child_that_ignores_large_stdin_exits_cleanly() {
    let mut command = BoundedCommand::new("true", Duration::from_secs(10));
    command.stdin(vec![b'x'; 4 * 1024 * 1024]);
    let out = command.run().expect("broken pipe is not an error");
    assert!(out.success());
}

#[test]
fn small_stdin_is_delivered_and_closed() {
    let mut command = BoundedCommand::new("cat", Duration::from_secs(5));
    command.stdin(b"hello".to_vec());
    let out = command.run().expect("runs");
    assert_eq!(out.stdout, b"hello");
}

#[test]
fn cancellation_kills_the_group_promptly() {
    let flag = Arc::new(AtomicBool::new(false));
    let setter = Arc::clone(&flag);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        setter.store(true, std::sync::atomic::Ordering::Release);
    });
    let started = Instant::now();
    let mut command = sh("sleep 60 & echo $$ $!; wait", Duration::from_secs(60));
    command.cancel_on(flag);
    let error = command.run().expect_err("cancelled");
    assert!(matches!(error, Error::Cancelled(_)), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    let ids = pids(&error.partial().expect("partial").stdout);
    assert_eq!(ids.len(), 2);
    for pid in ids {
        assert!(gone(pid), "process {pid} survived the cancellation");
    }
}

#[test]
fn a_set_flag_never_starts_the_program() {
    let flag = Arc::new(AtomicBool::new(true));
    let mut command = sh("echo ran", Duration::from_secs(5));
    command.cancel_on(flag);
    assert!(matches!(command.run(), Err(Error::Cancelled(_))));
}

#[test]
fn a_finished_run_ignores_its_flag() {
    let flag = Arc::new(AtomicBool::new(false));
    let mut command = sh("echo fast", Duration::from_secs(5));
    command.cancel_on(Arc::clone(&flag));
    let out = command.run().expect("runs");
    assert_eq!(out.stdout_lossy(), "fast\n");
}

#[test]
fn sensitive_runs_capture_the_same_bytes() {
    let input: Vec<u8> = (0..300_000)
        .map(|at: usize| u8::try_from(at % 7).expect("below 256"))
        .collect();
    let mut command = BoundedCommand::new("cat", Duration::from_secs(10));
    command.stdin(input.clone()).sensitive();
    let out = command.run().expect("runs");
    assert_eq!(out.stdout, input);
}

#[test]
fn pre_exec_runs_in_the_child_before_exec() {
    let mut command = sh("echo $HOOKED", Duration::from_secs(5));
    // SAFETY: the hook only returns; it calls nothing.
    unsafe {
        command.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EPERM)));
    }
    let error = command.run().expect_err("the hook refuses");
    assert!(matches!(error, Error::Spawn(ref e) if e.raw_os_error() == Some(libc::EPERM)));
}

#[test]
fn the_child_leads_its_own_process_group() {
    let out = sh("ps -o pgid= -p $$; echo $$", Duration::from_secs(5))
        .run()
        .expect("runs");
    let ids = pids(&out.stdout);
    assert_eq!(ids.len(), 2, "{}", out.stdout_lossy());
    assert_eq!(ids[0], ids[1], "the child is its group's leader");
}

#[test]
fn debug_hides_output() {
    let out = sh("echo secret", Duration::from_secs(5))
        .run()
        .expect("runs");
    assert!(!format!("{out:?}").contains("secret"));
}

#[test]
fn from_std_keeps_the_callers_command_and_bounds_it() {
    let mut std_command = std::process::Command::new("/bin/sh");
    std_command
        .args(["-c", "printf '%s' \"$ONLY\"; sleep 60"])
        .env_clear()
        .env("ONLY", "kept")
        .stdin(std::process::Stdio::inherit());
    let started = Instant::now();
    let error = BoundedCommand::from_std(std_command, Duration::from_millis(200))
        .run()
        .expect_err("times out");
    assert!(error.is_timeout());
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(error.partial().expect("partial").stdout, b"kept");
}
