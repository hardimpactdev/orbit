//! [`HostSession`] launches, watches and reaps real child processes: this binary re-executes
//! itself as a scripted `conn-cef-host` (`--fake-host <mode>`), which prints what the mode says
//! on stdout and, once ready, serves the real host socket and handshake.
//!
//! The tests run one at a time (`harness = false`), like `ipc_shm`, so no child inherits another
//! test's socket.

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "helpers shared by the tests and the fake host panic as assertions"
)]

use conn_web::host_client::{HostCommand, HostOptions, HostSession, LaunchError};
use conn_web::host_runtime::HostRuntime;
use conn_web::ipc::{IpcServer, PeerRequirement};
use conn_web::proxy::ProxyError;
use conn_web::{AppChannel, PINNED_CEF_ARCHIVE_SHA256, WebError, WebRuntimeState};
use conn_web_proto::{ClientToHost, Hello, PageId};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const FAKE: &str = "--fake-host";
const STALL: Duration = Duration::from_millis(600);

const TESTS: &[(&str, fn())] = &[
    (
        "rising_progress_then_ready_connects_and_shuts_down",
        rising_progress_then_ready_connects_and_shuts_down,
    ),
    (
        "slow_rising_progress_keeps_extending_the_deadline",
        slow_rising_progress_keeps_extending_the_deadline,
    ),
    (
        "repeated_progress_stalls_out_and_is_reaped",
        repeated_progress_stalls_out_and_is_reaped,
    ),
    (
        "regressing_progress_stalls_out_and_is_reaped",
        regressing_progress_stalls_out_and_is_reaped,
    ),
    (
        "silence_stalls_out_and_is_reaped",
        silence_stalls_out_and_is_reaped,
    ),
    (
        "a_malformed_line_fails_and_is_reaped",
        a_malformed_line_fails_and_is_reaped,
    ),
    (
        "ready_on_another_socket_fails_and_is_reaped",
        ready_on_another_socket_fails_and_is_reaped,
    ),
    (
        "an_exit_before_ready_fails_with_the_stderr_tail",
        an_exit_before_ready_fails_with_the_stderr_tail,
    ),
    (
        "a_hello_mismatch_fails_and_is_reaped",
        a_hello_mismatch_fails_and_is_reaped,
    ),
    (
        "a_peer_mismatch_fails_and_is_reaped",
        a_peer_mismatch_fails_and_is_reaped,
    ),
    (
        "a_live_socket_is_never_shared",
        a_live_socket_is_never_shared,
    ),
    (
        "shutdown_is_bounded_behind_a_wedged_sender",
        shutdown_is_bounded_behind_a_wedged_sender,
    ),
    (
        "a_host_that_ignores_shutdown_is_killed_after_the_grace",
        a_host_that_ignores_shutdown_is_killed_after_the_grace,
    ),
    (
        "an_unexpected_exit_is_failed_and_never_respawned",
        an_unexpected_exit_is_failed_and_never_respawned,
    ),
    (
        "a_runtime_quit_during_a_start_reaps_the_child",
        a_runtime_quit_during_a_start_reaps_the_child,
    ),
    (
        "a_runtime_restarts_cleanly_after_its_host_dies",
        a_runtime_restarts_cleanly_after_its_host_dies,
    ),
];

pub(crate) fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == FAKE) {
        fake_host(&args);
        return;
    }
    let filter = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .cloned()
        .unwrap_or_default();
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, test) in TESTS
        .iter()
        .filter(|(name, _)| name.contains(filter.as_str()))
    {
        ran += 1;
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(test);
        let verdict = if outcome.is_ok() { "ok" } else { "FAILED" };
        println!("test {name} ... {verdict} ({:.2?})", started.elapsed());
        if outcome.is_err() {
            failed.push(*name);
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if !failed.is_empty() {
        println!("failures: {failed:?}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------------------------
// The fake host
// ---------------------------------------------------------------------------------------------

fn value_of(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn fake_host(args: &[String]) {
    let mode = value_of(args, FAKE).expect("mode");
    let dir = PathBuf::from(value_of(args, "--socket-dir").expect("--socket-dir"));
    let archive = value_of(args, "--cef-archive-sha256").expect("archive");
    let channel = value_of(args, "--channel").expect("channel");
    let steps: Vec<u8> = value_of(args, "--fake-steps")
        .map(|steps| steps.split(',').map(|s| s.parse().expect("step")).collect())
        .unwrap_or_default();
    let interval = Duration::from_millis(
        value_of(args, "--fake-interval-ms").map_or(20, |ms| ms.parse().expect("interval")),
    );
    for step in &steps {
        say(&format!("DOWNLOADING {step}"));
        std::thread::sleep(interval);
    }
    match mode.as_str() {
        "repeat" => loop {
            say("DOWNLOADING 10");
            std::thread::sleep(Duration::from_millis(100));
        },
        "regress" => {
            for pct in (0..=50).rev() {
                say(&format!("DOWNLOADING {pct}"));
                std::thread::sleep(Duration::from_millis(100));
            }
            forever();
        }
        "silent" => forever(),
        "malformed" => {
            say("DOWNLOADING ten");
            forever();
        }
        "wrong-ready" => {
            say(&format!("READY {}", dir.join("elsewhere.sock").display()));
            forever();
        }
        "exit-early" => {
            eprintln!("fake host: no runtime for you");
            std::process::exit(4);
        }
        _ => {}
    }
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    say(&format!(
        "READY {}",
        dir.join(conn_web::ipc::SOCKET_FILE).display()
    ));
    let mut conn = server.accept().expect("accept");
    let hello = if mode == "bad-hello" {
        Hello::new(archive, "release")
    } else {
        Hello::new(archive, channel)
    };
    if conn.handshake(&hello).is_err() {
        forever();
    }
    match mode.as_str() {
        "deaf" => forever(),
        "exit-after-ready" => {
            std::thread::sleep(Duration::from_millis(300));
            std::process::exit(3);
        }
        "ignore-shutdown" => loop {
            if conn.recv_message::<ClientToHost>().is_err() {
                forever();
            }
        },
        _ => loop {
            match conn.recv_message::<ClientToHost>() {
                Ok((ClientToHost::ShutdownHost { .. }, _)) | Err(_) => std::process::exit(0),
                Ok(_) => {}
            }
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

struct Fixture {
    root: tempfile::TempDir,
    command: HostCommand,
}

fn fixture() -> Fixture {
    let exe = std::env::current_exe().expect("current exe");
    Fixture {
        root: tempfile::tempdir().expect("tempdir"),
        command: HostCommand::new(
            exe,
            Hello::new(PINNED_CEF_ARCHIVE_SHA256, "dev"),
            PeerRequirement::SameUser,
            AppChannel::Dev,
        ),
    }
}

impl Fixture {
    fn options(&self, mode: &str, extra: &[&str]) -> HostOptions {
        let mut options = HostOptions::new(
            self.root.path().join("ns"),
            self.root.path().join("profile"),
        );
        options.install_if_missing = false;
        options.stall_timeout = STALL;
        options.shutdown_grace = Duration::from_millis(800);
        options.extra_args = [FAKE, mode]
            .iter()
            .chain(extra)
            .map(OsString::from)
            .collect();
        options
    }

    fn start(&self, mode: &str, extra: &[&str]) -> Result<HostSession, LaunchError> {
        HostSession::start(&self.command, &self.options(mode, extra))
    }

    fn fail(&self, mode: &str, extra: &[&str]) -> LaunchError {
        match self.start(mode, extra) {
            Ok(_) => panic!("{mode} must fail"),
            Err(err) => err,
        }
    }
}

/// True once `pid` is gone and reaped: `ps` knows no such process (a zombie still shows).
fn reaped(pid: u32) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    !output.status.success() && output.stdout.is_empty()
}

fn assert_reaped(err: &LaunchError) {
    let pid = err.pid().expect("a child was spawned");
    assert!(reaped(pid), "pid {pid} is reaped after {err}");
}

fn runtime_message(err: &LaunchError) -> String {
    match err.error() {
        WebError::Runtime(message) => message.clone(),
        other => panic!("expected a runtime error, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

fn rising_progress_then_ready_connects_and_shuts_down() {
    let fx = fixture();
    let mut states = Vec::new();
    let session = HostSession::start_with_progress(
        &fx.command,
        &fx.options("ready", &["--fake-steps", "0,0,5,5,3,40,100,100"]),
        &mut |state| states.push(state),
    )
    .expect("start");
    let downloading = |pct| WebRuntimeState::Downloading {
        progress_percent: pct,
    };
    assert_eq!(
        states,
        vec![
            downloading(0),
            downloading(5),
            downloading(40),
            downloading(100),
            WebRuntimeState::Starting,
            WebRuntimeState::Running,
        ],
        "only rising progress is reported"
    );
    assert_eq!(session.state(), WebRuntimeState::Running, "running");
    let pid = session.pid();
    let status = session.shutdown().expect("exit status");
    assert!(
        status.success(),
        "the host exited on ShutdownHost: {status}"
    );
    assert!(reaped(pid), "reaped on shutdown");
    assert_eq!(session.shutdown(), Some(status), "idempotent");
    drop(session);
    assert!(reaped(pid), "still reaped after drop");
}

fn slow_rising_progress_keeps_extending_the_deadline() {
    let fx = fixture();
    let started = Instant::now();
    // Seven steps 250 ms apart: well past one 600 ms stall window in all.
    let session = fx
        .start(
            "ready",
            &[
                "--fake-steps",
                "0,15,30,45,60,80,100",
                "--fake-interval-ms",
                "250",
            ],
        )
        .expect("rising progress never stalls");
    assert!(started.elapsed() > STALL * 2, "outlived one stall window");
    session.shutdown();
}

fn repeated_progress_stalls_out_and_is_reaped() {
    let fx = fixture();
    let started = Instant::now();
    let err = fx.fail("repeat", &[]);
    assert!(runtime_message(&err).contains("no progress"), "{err}");
    assert!(
        started.elapsed() < STALL * 4,
        "a repeated percentage never extends the deadline ({:?})",
        started.elapsed()
    );
    assert_reaped(&err);
}

fn regressing_progress_stalls_out_and_is_reaped() {
    let fx = fixture();
    let started = Instant::now();
    let err = fx.fail("regress", &[]);
    assert!(runtime_message(&err).contains("no progress"), "{err}");
    assert!(started.elapsed() < STALL * 4, "{:?}", started.elapsed());
    assert_reaped(&err);
}

fn silence_stalls_out_and_is_reaped() {
    let fx = fixture();
    let err = fx.fail("silent", &[]);
    assert!(runtime_message(&err).contains("no progress"), "{err}");
    assert_reaped(&err);
}

fn a_malformed_line_fails_and_is_reaped() {
    let fx = fixture();
    let err = fx.fail("malformed", &[]);
    assert!(runtime_message(&err).contains("unexpected line"), "{err}");
    assert_reaped(&err);
}

fn ready_on_another_socket_fails_and_is_reaped() {
    let fx = fixture();
    let err = fx.fail("wrong-ready", &[]);
    assert!(runtime_message(&err).contains("another socket"), "{err}");
    assert_reaped(&err);
}

fn an_exit_before_ready_fails_with_the_stderr_tail() {
    let fx = fixture();
    let err = fx.fail("exit-early", &[]);
    assert!(runtime_message(&err).contains("before READY"), "{err}");
    assert_reaped(&err);
    // The stderr reader may lag the exit by a moment.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !err.stderr_tail().contains("no runtime for you") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        err.stderr_tail().contains("no runtime for you"),
        "{:?}",
        err.stderr_tail()
    );
}

fn a_hello_mismatch_fails_and_is_reaped() {
    let fx = fixture();
    let err = fx.fail("bad-hello", &[]);
    assert!(runtime_message(&err).contains("handshake"), "{err}");
    assert_reaped(&err);
}

fn a_peer_mismatch_fails_and_is_reaped() {
    let mut fx = fixture();
    fx.command = HostCommand::new(
        fx.command.exe().to_path_buf(),
        fx.command.hello().clone(),
        PeerRequirement::AdHocIdentifier {
            identifier: "com.nckrtl.conn.cef-host".into(),
        },
        AppChannel::Dev,
    );
    let err = fx.fail("ready", &[]);
    assert!(runtime_message(&err).contains("handshake"), "{err}");
    assert!(runtime_message(&err).contains("peer"), "{err}");
    assert_reaped(&err);
}

fn a_live_socket_is_never_shared() {
    let fx = fixture();
    let first = fx.start("ready", &[]).expect("first");
    let err = fx.fail("ready", &[]);
    assert_eq!(err.pid(), None, "nothing was spawned");
    assert!(runtime_message(&err).contains("already serves"), "{err}");
    first.shutdown();
    // Once the host is gone its directory is free again.
    let again = fx.start("ready", &[]).expect("again");
    again.shutdown();
}

fn shutdown_is_bounded_behind_a_wedged_sender() {
    let fx = fixture();
    let session = Arc::new(fx.start("deaf", &[]).expect("start"));
    let pid = session.pid();
    let sent = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let flood = {
        let proxy = session.proxy().clone();
        let (sent, done) = (Arc::clone(&sent), Arc::clone(&done));
        std::thread::spawn(move || {
            let url = "x".repeat(512 * 1024);
            let result: Result<(), ProxyError> = loop {
                if let Err(err) = proxy.send(&ClientToHost::Navigate {
                    page: PageId(1),
                    epoch: conn_web_proto::ControllerEpoch(1),
                    url: url.clone(),
                }) {
                    break Err(err);
                }
                sent.fetch_add(1, Ordering::SeqCst);
            };
            done.store(true, Ordering::SeqCst);
            result
        })
    };
    // Wait until the sender is wedged: the host never reads, so its socket buffer fills.
    let mut last = usize::MAX;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = sent.load(Ordering::SeqCst);
        if now == last {
            break;
        }
        last = now;
    }
    assert!(!done.load(Ordering::SeqCst), "the sender is blocked");
    let started = Instant::now();
    let status = session.shutdown();
    let took = started.elapsed();
    assert!(
        took < Duration::from_millis(800) + Duration::from_secs(2),
        "shutdown is bounded by its grace ({took:?})"
    );
    assert!(status.is_some_and(|s| !s.success()), "killed: {status:?}");
    assert!(reaped(pid), "reaped after the kill");
    let flooded = flood.join().expect("flood thread");
    assert!(
        flooded.is_err(),
        "the wedged sender fails once the host is gone"
    );
    assert_eq!(session.shutdown(), status, "idempotent");
}

fn a_host_that_ignores_shutdown_is_killed_after_the_grace() {
    let fx = fixture();
    let session = fx.start("ignore-shutdown", &[]).expect("start");
    let pid = session.pid();
    let started = Instant::now();
    let status = session.shutdown();
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(700),
        "waited for the grace ({took:?})"
    );
    assert!(took < Duration::from_secs(3), "then killed ({took:?})");
    assert!(status.is_some_and(|s| !s.success()), "{status:?}");
    assert!(reaped(pid), "reaped after the kill");
    drop(session);
}

fn an_unexpected_exit_is_failed_and_never_respawned() {
    let fx = fixture();
    let session = fx.start("exit-after-ready", &[]).expect("start");
    let pid = session.pid();
    let deadline = Instant::now() + Duration::from_secs(5);
    let state = loop {
        let state = session.state();
        if state != WebRuntimeState::Running || Instant::now() > deadline {
            break state;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    match &state {
        WebRuntimeState::Failed(message) => assert!(message.contains("unexpectedly"), "{message}"),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(reaped(pid), "noticed and reaped");
    assert_eq!(session.pid(), pid, "never respawned");
    assert!(
        matches!(session.state(), WebRuntimeState::Failed(_)),
        "stays failed"
    );
    let status = session.shutdown();
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(3),
        "its own exit status"
    );
    assert_eq!(session.shutdown(), status, "idempotent");
    drop(session);
}

fn leaked_runtime() -> &'static HostRuntime {
    Box::leak(Box::new(HostRuntime::new()))
}

fn a_runtime_quit_during_a_start_reaps_the_child() {
    let fx = Arc::new(fixture());
    let runtime = leaked_runtime();
    let pid_seen = Arc::new(AtomicUsize::new(0));
    let launch_fx = Arc::clone(&fx);
    let seen = Arc::clone(&pid_seen);
    let start = std::thread::spawn(move || {
        runtime.start(Box::new(move |progress, cancel| {
            let mut options = launch_fx.options("silent", &["--fake-steps", "5"]);
            options.stall_timeout = Duration::from_secs(30);
            options.cancel = Some(cancel);
            let result = HostSession::start_with_progress(&launch_fx.command, &options, progress);
            if let Err(err) = &result {
                seen.store(err.pid().map_or(0, |pid| pid as usize), Ordering::SeqCst);
            }
            result
        }))
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.state()
        != (WebRuntimeState::Downloading {
            progress_percent: 5,
        })
    {
        assert!(Instant::now() < deadline, "the start reported its progress");
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    runtime.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the quit did not wait for the stall"
    );
    assert!(
        start.join().expect("start thread").is_err(),
        "the start failed"
    );
    let pid = pid_seen.load(Ordering::SeqCst);
    assert_ne!(pid, 0, "a child was spawned");
    assert!(reaped(pid as u32), "the quit reaped the child it cancelled");
    assert!(!runtime.is_running(), "nothing runs after the quit");
}

fn a_runtime_restarts_cleanly_after_its_host_dies() {
    let fx = Arc::new(fixture());
    let runtime = leaked_runtime();
    let start = |mode: &'static str| {
        let fx = Arc::clone(&fx);
        runtime.start(Box::new(move |progress, cancel| {
            let mut options = fx.options(mode, &[]);
            options.cancel = Some(cancel);
            HostSession::start_with_progress(&fx.command, &options, progress)
        }))
    };
    let first = start("exit-after-ready").expect("first start");
    assert_eq!(runtime.generation(), Some(first), "the first session runs");
    let pid = runtime.host_pid().expect("pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.is_running() {
        assert!(Instant::now() < deadline, "the host's death was noticed");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        matches!(runtime.state(), WebRuntimeState::Failed(_)),
        "the dead host failed the runtime"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !reaped(pid) {
        assert!(Instant::now() < deadline, "the dead host was reaped");
        std::thread::sleep(Duration::from_millis(20));
    }
    let second = start("ready").expect("restart");
    assert!(second > first, "every session gets a higher generation");
    assert_ne!(runtime.host_pid(), Some(pid), "a new host");
    let live = runtime.host_pid().expect("second pid");
    runtime.shutdown();
    assert!(reaped(live), "shutdown reaped the second host");
    assert!(!runtime.is_running(), "nothing runs after the shutdown");
}
