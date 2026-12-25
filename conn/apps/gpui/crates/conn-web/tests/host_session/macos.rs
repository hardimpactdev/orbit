//! [`HostSession`] launches, watches and reaps real child processes: this binary re-executes
//! itself as a scripted `conn-cef-host` (`--fake-host <mode>`), which prints what the mode says
//! on stdout and, once ready, serves the real host socket and handshake.
//!
//! The persistent modes (`persist`) behave like the real host where `connect_or_start` looks:
//! they take `host.lock` first (exiting `EXIT_ALREADY_RUNNING` when another holds it), hold the
//! profile's `conn-app.lock` with their pid in it, serve any number of clients that come and go,
//! answer a first-frame `Replaced` with `host_exiting` and exit, and leave after a short grace
//! with no client. Flags tune them: `--fake-archive-other` (another build's `HELLO`),
//! `--fake-no-profile`, `--fake-lock-delay-ms`, `--fake-linger-ms` (stay alive after letting go
//! of everything on `Replaced`), `--fake-marker-dir` (one file per spawn) and
//! `--fake-grace-ms`. `--fake-adopt-staging` records descriptor flags across adoption.
//!
//! The tests run one at a time (`harness = false`), like `ipc_shm`, so no child inherits another
//! test's socket. Every host a test starts is shut down or exits on its own grace before the next
//! test, so none outlives the suite.

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "helpers shared by the tests and the fake host panic as assertions"
)]

use conn_web::host_client::{HostCommand, HostOptions, HostSession, LaunchError};
use conn_web::host_process::EXIT_ALREADY_RUNNING;
use conn_web::host_runtime::HostRuntime;
use conn_web::ipc::{FirstFrame, HostLock, IpcError, IpcServer, PeerRequirement};
use conn_web::proxy::ProxyError;
use conn_web::spawn::process_path;
use conn_web::{AppChannel, PINNED_CEF_ARCHIVE_SHA256, WebError, WebRuntimeState};
use conn_web_proto::ShutdownReason;
use conn_web_proto::{ClientToHost, Hello, PageId};
use std::ffi::OsString;
use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const FAKE: &str = "--fake-host";
// A lock probe briefly holds LOCK_EX. Bound retries well below the 400 ms for which
// a_lock_held_with_no_winner_is_waited_out_then_launched_again simulates a real rival.
const LOCK_RETRY_LIMIT: Duration = Duration::from_millis(100);
const LOCK_RETRY_POLL: Duration = Duration::from_millis(2);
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
        "a_release_launch_requires_exactly_the_pinned_build",
        a_release_launch_requires_exactly_the_pinned_build,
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
    (
        "an_exit_already_running_is_reported_not_masked",
        an_exit_already_running_is_reported_not_masked,
    ),
    (
        "connect_or_start_launches_then_attaches_and_drop_only_detaches",
        connect_or_start_launches_then_attaches_and_drop_only_detaches,
    ),
    (
        "idle_recovery_skips_the_departing_hosts_final_hello",
        idle_recovery_skips_the_departing_hosts_final_hello,
    ),
    (
        "racing_commanders_share_one_host",
        racing_commanders_share_one_host,
    ),
    (
        "a_lock_held_with_no_winner_is_waited_out_then_launched_again",
        a_lock_held_with_no_winner_is_waited_out_then_launched_again,
    ),
    (
        "a_staged_host_adopts_the_inherited_lock",
        a_staged_host_adopts_the_inherited_lock,
    ),
    (
        "a_staged_copy_in_use_is_waited_out",
        a_staged_copy_in_use_is_waited_out,
    ),
    (
        "a_hello_mismatch_is_replaced_by_a_new_host",
        a_hello_mismatch_is_replaced_by_a_new_host,
    ),
    (
        "a_stale_staged_bundle_is_replaced_and_restaged",
        a_stale_staged_bundle_is_replaced_and_restaged,
    ),
    (
        "a_cdhash_mismatch_is_replaced_and_restaged",
        a_cdhash_mismatch_is_replaced_and_restaged,
    ),
    (
        "a_debug_build_with_its_own_cef_root_leaves_the_daily_host_alone",
        a_debug_build_with_its_own_cef_root_leaves_the_daily_host_alone,
    ),
    (
        "imposters_are_refused_and_never_replaced",
        imposters_are_refused_and_never_replaced,
    ),
    (
        "a_matching_successor_is_attached_during_the_mismatch_wait",
        a_matching_successor_is_attached_during_the_mismatch_wait,
    ),
    (
        "another_process_answering_after_ready_is_a_lost_race",
        another_process_answering_after_ready_is_a_lost_race,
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
        "exit-already-running" => {
            eprintln!("fake host: another host holds the directory");
            std::process::exit(i32::from(EXIT_ALREADY_RUNNING));
        }
        "persist" => persistent_host(args, &dir, &archive, &channel),
        "proxy-ready" => proxy_ready(args, &dir),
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

/// Holds `conn-app.lock` in `profile` the way the host's Chromium start does, with this pid.
fn hold_profile(profile: &Path) -> std::fs::File {
    std::fs::create_dir_all(profile).expect("profile");
    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(profile.join("conn-app.lock"))
        .expect("profile lock");
    // A concurrent profile proof briefly takes LOCK_EX when the file is free.
    let deadline = Instant::now() + LOCK_RETRY_LIMIT;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY_POLL);
            }
            Err(err) => panic!("the profile must be free: {err}"),
        }
    }
    file.set_len(0).expect("truncate");
    write!(file, "{}", std::process::id()).expect("pid");
    file
}

fn descriptor_flags(fd: i32) -> i32 {
    // SAFETY: F_GETFD only queries the descriptor and fails for an invalid number.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(flags >= 0, "F_GETFD: {}", std::io::Error::last_os_error());
    flags
}

/// A host like the real one where `connect_or_start` looks (see the module docs).
fn persistent_host(args: &[String], dir: &Path, archive: &str, channel: &str) -> ! {
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let millis = |name: &str, default: u64| {
        value_of(args, name).map_or(default, |ms| ms.parse().expect("milliseconds"))
    };
    if let Some(markers) = value_of(args, "--fake-marker-dir") {
        std::fs::create_dir_all(&markers).expect("markers");
        std::fs::write(
            Path::new(&markers).join(format!("spawned-{}", std::process::id())),
            b"",
        )
        .expect("marker");
    }
    std::thread::sleep(Duration::from_millis(millis("--fake-lock-delay-ms", 0)));
    let _staging = flag("--fake-adopt-staging").then(|| {
        let fd = value_of(args, "--staging-lock-fd")
            .expect("inherited fd")
            .parse()
            .expect("fd");
        let before = descriptor_flags(fd);
        let lock = conn_web::host_staging::AdoptedStagingLock::adopt(fd).expect("adopt");
        let after = descriptor_flags(fd);
        std::fs::write(dir.join("staging-flags"), format!("{before} {after}")).expect("flags");
        lock
    });
    // host_lock_is_held briefly takes LOCK_EX too. A real winner still gets the directory.
    let deadline = Instant::now() + LOCK_RETRY_LIMIT;
    let lock = loop {
        match HostLock::acquire(dir) {
            Ok(lock) => break lock,
            Err(IpcError::AlreadyRunning) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY_POLL);
            }
            Err(IpcError::AlreadyRunning) => {
                eprintln!("fake host: another host holds {}", dir.display());
                std::process::exit(i32::from(EXIT_ALREADY_RUNNING));
            }
            Err(err) => panic!("lock: {err}"),
        }
    };
    let profile = PathBuf::from(value_of(args, "--profile-dir").expect("--profile-dir"));
    let profile_lock = (!flag("--fake-no-profile")).then(|| hold_profile(&profile));
    let server = IpcServer::bind_with_lock(&lock, PeerRequirement::SameUser).expect("bind");
    let archive = if flag("--fake-archive-other") {
        "0".repeat(64)
    } else {
        archive.to_owned()
    };
    let hello = Hello::new(archive, channel);
    say(&format!(
        "READY {}",
        dir.join(conn_web::ipc::SOCKET_FILE).display()
    ));
    if flag("--fake-final-hello") {
        // The first Commander detaches. Its successor inherits this host, which says
        // goodbye but still has one accept in flight, as older daemons sometimes do.
        let accept = || {
            let mut conn = server
                .accept_timeout(Duration::from_secs(5))
                .expect("accept");
            assert!(
                matches!(
                    conn.accept_preamble(&hello, Duration::from_secs(2)),
                    Ok(FirstFrame::Hello)
                ),
                "expected HELLO"
            );
            conn
        };
        drop(accept());
        accept().close(ShutdownReason::HostExiting);
        let last = accept();
        std::fs::write(dir.join("final-hello"), b"").expect("record final HELLO");
        drop(last);
        std::process::exit(0);
    }
    if flag("--fake-require-warm") {
        assert_eq!(
            value_of(args, "--idle-exit-ms").as_deref(),
            Some("0"),
            "the replacement host must disable connected idle exit"
        );
    }
    let grace = Duration::from_millis(millis("--fake-grace-ms", 3000));
    let clients = Arc::new(AtomicUsize::new(0));
    let mut alone_since = Some(Instant::now());
    loop {
        if let Ok(mut conn) = server.accept_timeout(Duration::from_millis(50)) {
            match conn.accept_preamble(&hello, Duration::from_secs(2)) {
                Ok(FirstFrame::Hello) => {
                    clients.fetch_add(1, Ordering::SeqCst);
                    let clients = Arc::clone(&clients);
                    std::thread::spawn(move || {
                        loop {
                            match conn.recv_message::<ClientToHost>() {
                                // Exits at once: the socket file stays, a stale one nobody
                                // accepts on.
                                Ok((ClientToHost::ShutdownHost { .. }, _)) => std::process::exit(0),
                                Ok(_) => {}
                                Err(_) => break,
                            }
                        }
                        clients.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                Ok(FirstFrame::Shutdown(ShutdownReason::Replaced)) => {
                    let _ = conn.send_shutdown(ShutdownReason::HostExiting);
                    // The real host's order: the socket, then the profile, then the lock.
                    drop(server);
                    drop(profile_lock);
                    drop(lock);
                    std::thread::sleep(Duration::from_millis(millis("--fake-linger-ms", 0)));
                    std::process::exit(0);
                }
                Ok(FirstFrame::Shutdown(_)) | Err(_) => {}
            }
        }
        if clients.load(Ordering::SeqCst) == 0 {
            let since = *alone_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= grace {
                drop(server);
                drop(profile_lock);
                drop(lock);
                std::process::exit(0);
            }
        } else {
            alone_since = None;
        }
    }
}

/// Starts a persistent host of its own on the same socket, waits for its `READY`, then claims
/// that `READY` as its own: another process answers the socket it announces.
fn proxy_ready(args: &[String], dir: &Path) -> ! {
    let forwarded: Vec<String> = args
        .iter()
        .map(|arg| {
            if arg == "proxy-ready" {
                "persist".to_owned()
            } else {
                arg.clone()
            }
        })
        .collect();
    let mut child = Command::new(std::env::current_exe().expect("exe"))
        .args(&forwarded)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("grandchild");
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = std::io::BufReader::new(stdout).lines();
    let ready = lines
        .find_map(|line| line.ok().filter(|line| line.starts_with("READY ")))
        .expect("the grandchild is ready");
    assert!(
        ready.ends_with(&dir.join(conn_web::ipc::SOCKET_FILE).display().to_string()),
        "the grandchild serves the same socket: {ready}"
    );
    let pid_file =
        PathBuf::from(value_of(args, "--fake-marker-dir").expect("marker dir")).join("grandchild");
    std::fs::write(&pid_file, child.id().to_string()).expect("grandchild pid");
    say(&ready);
    // It never exits on its own; whoever reaps this process leaves the grandchild to the
    // grandchild's own grace.
    let _ = child.wait();
    forever();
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
            identifier: "dev.hardimpact.conn.cef-host".into(),
        },
        AppChannel::Dev,
    );
    let err = fx.fail("ready", &[]);
    assert!(runtime_message(&err).contains("handshake"), "{err}");
    assert!(runtime_message(&err).contains("peer"), "{err}");
    assert_reaped(&err);
}

/// A freshly launched Release host must be exactly Commander's verified build: the launch keeps
/// the pinned requirement (Developer ID and the host's code directory hash), even though an
/// attach to a running host does not pin it. This ad-hoc test binary is never that build, even
/// when the pin names its own hash, and is reaped.
fn a_release_launch_requires_exactly_the_pinned_build() {
    let mut fx = fixture();
    let exe = fx.command.exe().to_path_buf();
    let own = conn_web::ipc::executable_cdhash(&exe).expect("the test binary is signed");
    let own: String = own.iter().map(|byte| format!("{byte:02x}")).collect();
    fx.command = HostCommand::new(
        exe,
        fx.command.hello().clone(),
        PeerRequirement::developer_id_pinned(conn_web::ipc::CEF_HOST_SIGNING_ID, &own),
        AppChannel::Release,
    );
    assert_eq!(
        *fx.command.attach_requirement(),
        PeerRequirement::developer_id(conn_web::ipc::CEF_HOST_SIGNING_ID),
        "only an attach drops the pin"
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
        runtime.start(Box::new(move |progress, start| {
            let mut options = launch_fx.options("silent", &["--fake-steps", "5"]);
            options.stall_timeout = Duration::from_secs(30);
            start.apply_to(&mut options);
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
        runtime.start(Box::new(move |progress, start| {
            let mut options = fx.options(mode, &[]);
            start.apply_to(&mut options);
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

// ---------------------------------------------------------------------------------------------
// Connect or start
// ---------------------------------------------------------------------------------------------

fn connect(command: &HostCommand, options: &HostOptions) -> Result<HostSession, LaunchError> {
    HostSession::connect_or_start(command, options, &mut |_| {})
}

fn alive(pid: u32) -> bool {
    process_path(pid).is_some()
}

/// Waits until `pid` is gone and nobody's zombie.
fn wait_reaped(pid: u32, within: Duration) {
    let deadline = Instant::now() + within;
    while !reaped(pid) {
        assert!(Instant::now() < deadline, "{pid} is still there");
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Fixture {
    fn persist(&self, extra: &[&str]) -> HostOptions {
        let mut options = self.options("persist", extra);
        options.stall_timeout = Duration::from_secs(10);
        options.contention_budget = Duration::from_secs(15);
        options
    }
}

fn an_exit_already_running_is_reported_not_masked() {
    let fx = fixture();
    let started = Instant::now();
    let err = fx.fail("exit-already-running", &[]);
    assert!(err.already_running(), "{err}");
    assert_eq!(
        err.exit_status().and_then(|status| status.code()),
        Some(i32::from(EXIT_ALREADY_RUNNING)),
        "its own exit status, not a SIGKILL"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_reaped(&err);
}

fn connect_or_start_launches_then_attaches_and_drop_only_detaches() {
    let fx = fixture();
    let options = fx.persist(&[]);
    let mut states = Vec::new();
    let first = HostSession::connect_or_start(&fx.command, &options, &mut |state| {
        states.push(state);
    })
    .expect("launch");
    assert!(!first.is_attached(), "nothing served: launched");
    assert_eq!(
        states.last(),
        Some(&WebRuntimeState::Running),
        "the start ends running"
    );
    let pid = first.pid();
    drop(first);
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(pid), "dropping only detached: the host lives on");
    assert!(
        conn_web::ipc::host_lock_is_held(&options.socket_dir).expect("probe"),
        "and still holds its directory"
    );
    let second = connect(&fx.command, &options).expect("attach");
    assert!(second.is_attached(), "the next Commander attaches");
    assert_eq!(second.pid(), pid, "to the same host");
    assert_eq!(
        second.state(),
        WebRuntimeState::Running,
        "attached and running"
    );
    // An attached session shuts the host down too; the reaper the first drop started reaps it.
    assert_eq!(second.shutdown(), None, "not our child: no status");
    wait_reaped(pid, Duration::from_secs(5));
    assert!(
        !conn_web::ipc::host_lock_is_held(&options.socket_dir).expect("probe"),
        "the directory is free"
    );
    assert!(options.socket_dir.is_dir(), "and no Commander removed it");
}

fn idle_recovery_skips_the_departing_hosts_final_hello() {
    let fx = Arc::new(fixture());
    let original = connect(&fx.command, &fx.persist(&["--fake-final-hello"])).expect("old host");
    let old_pid = original.pid();
    drop(original);

    let runtime = leaked_runtime();
    let (wake, idle) = std::sync::mpsc::channel();
    runtime.claim_exclusive(move || wake.send(()).expect("wake owner"));
    let start = || {
        let fx = Arc::clone(&fx);
        runtime.start(Box::new(move |progress, start| {
            let mut options = fx.persist(&["--fake-require-warm"]);
            options.idle_exit_ms = Some(0);
            start.apply_to(&mut options);
            HostSession::connect_or_start(&fx.command, &options, progress)
        }))
    };
    let inherited = start().expect("attach to inherited host");
    idle.recv_timeout(Duration::from_secs(5))
        .expect("clean idle exit");
    let recovered = start().expect("recover");
    wait_reaped(old_pid, Duration::from_secs(5));
    assert!(
        fx.root.path().join("ns/final-hello").exists(),
        "old host answered another HELLO"
    );
    assert_eq!(
        recovered,
        inherited + 1,
        "the last HELLO never became a session"
    );
    let new_pid = runtime.host_pid().expect("writable replacement");
    assert_ne!(new_pid, old_pid, "never reattach to the departing process");
    assert_eq!(
        runtime.generation(),
        Some(recovered),
        "the replacement generation must survive the old host exiting"
    );
    assert_eq!(
        runtime.state(),
        WebRuntimeState::Running,
        "the replacement must stay running after the final socket closes"
    );
    assert!(!runtime.is_read_only(), "the successor is writable");
    runtime.shutdown();
    wait_reaped(new_pid, Duration::from_secs(5));
}

fn racing_commanders_share_one_host() {
    let fx = Arc::new(fixture());
    let markers = fx.root.path().join("markers");
    let marker_arg = markers.display().to_string();
    let options = Arc::new(fx.persist(&[
        "--fake-lock-delay-ms",
        "400",
        "--fake-marker-dir",
        &marker_arg,
    ]));
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (fx, options, barrier) =
                (Arc::clone(&fx), Arc::clone(&options), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                connect(&fx.command, &options).expect("one host for both")
            })
        })
        .collect();
    let sessions: Vec<HostSession> = racers
        .into_iter()
        .map(|racer| racer.join().expect("racer"))
        .collect();
    assert_eq!(sessions[0].pid(), sessions[1].pid(), "both on the winner");
    assert_eq!(
        sessions.iter().filter(|s| s.is_attached()).count(),
        1,
        "one launched it, the other attached"
    );
    let spawned: Vec<u32> = std::fs::read_dir(&markers)
        .expect("markers")
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()?
                .strip_prefix("spawned-")?
                .parse()
                .ok()
        })
        .collect();
    assert_eq!(spawned.len(), 2, "both launched: {spawned:?}");
    for pid in &spawned {
        if *pid != sessions[0].pid() {
            wait_reaped(*pid, Duration::from_secs(5));
        }
    }
    let pid = sessions[0].pid();
    sessions[0].shutdown();
    drop(sessions);
    wait_reaped(pid, Duration::from_secs(5));
}

fn a_lock_held_with_no_winner_is_waited_out_then_launched_again() {
    let fx = Arc::new(fixture());
    let markers = fx.root.path().join("markers");
    let marker_arg = markers.display().to_string();
    let options = Arc::new(fx.persist(&[
        "--fake-lock-delay-ms",
        "500",
        "--fake-marker-dir",
        &marker_arg,
    ]));
    let dir = options.socket_dir.clone();
    let holder = {
        let markers = markers.clone();
        std::thread::spawn(move || {
            // The first launch is under way: take the lock before its host does, never serve.
            let deadline = Instant::now() + Duration::from_secs(10);
            while std::fs::read_dir(&markers).map_or(0, Iterator::count) == 0 {
                assert!(Instant::now() < deadline, "the first launch spawned");
                std::thread::sleep(Duration::from_millis(5));
            }
            let lock = HostLock::acquire(&dir).expect("take the lock first");
            std::thread::sleep(Duration::from_millis(900));
            drop(lock);
        })
    };
    let session = connect(&fx.command, &options).expect("launched once the lock was free");
    holder.join().expect("holder");
    let spawned = std::fs::read_dir(&markers).expect("markers").count();
    assert_eq!(spawned, 2, "the loser exited 75, then a second launch won");
    assert!(!session.is_attached(), "the second launch's own host");
    let pid = session.pid();
    session.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
}

/// A development `Conn CEF Host.app` whose executable is a copy of this test binary.
fn bundled_command(root: &Path) -> (HostCommand, PathBuf, PathBuf) {
    let bundle = root
        .join("Conn Dev.app/Contents/Helpers")
        .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME);
    let macos = bundle.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).expect("bundle");
    std::fs::write(bundle.join("Contents/Info.plist"), b"<plist>one</plist>").expect("plist");
    let exe = macos.join(conn_web::OFFICIAL_HOST_BIN_NAME);
    std::fs::copy(std::env::current_exe().expect("exe"), &exe).expect("copy");
    let command = HostCommand::new(
        exe,
        Hello::new(PINNED_CEF_ARCHIVE_SHA256, "dev"),
        PeerRequirement::SameUser,
        AppChannel::Dev,
    )
    .with_dev_bundle(bundle.clone());
    let stage_dir = root.join("cef/host-staged-dev");
    (command, bundle, stage_dir)
}

fn staged_exe(stage_dir: &Path) -> PathBuf {
    stage_dir
        .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME)
        .join("Contents/MacOS")
        .join(conn_web::OFFICIAL_HOST_BIN_NAME)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).expect("canonical")
}

fn a_staged_host_adopts_the_inherited_lock() {
    let fx = fixture();
    let (command, _, stage_dir) = bundled_command(fx.root.path());
    let mut options = fx.persist(&["--fake-adopt-staging"]);
    options.stage_dir = Some(stage_dir.clone());
    let session = HostSession::start(&command, &options).expect("staged host");
    let pid = session.pid();
    assert_eq!(
        process_path(pid).map(|path| canonical(&path)),
        Some(canonical(&staged_exe(&stage_dir))),
        "running the staged host"
    );
    let flags = std::fs::read_to_string(options.socket_dir.join("staging-flags")).expect("flags");
    let (before, after) = flags.split_once(' ').expect("two descriptor flags");
    assert_eq!(
        before.parse::<i32>().expect("before") & libc::FD_CLOEXEC,
        0,
        "inherited across exec"
    );
    assert_ne!(
        after.parse::<i32>().expect("after") & libc::FD_CLOEXEC,
        0,
        "adoption restores close-on-exec"
    );
    assert!(
        !conn_web::host_staging::staging_lock_is_free(&stage_dir).expect("held"),
        "host holds the staging lock"
    );
    session.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
    assert!(
        conn_web::host_staging::staging_lock_is_free(&stage_dir).expect("released"),
        "host exit releases the staging lock"
    );
}

fn a_staged_copy_in_use_is_waited_out() {
    let fx = fixture();
    let (command, _bundle, stage_dir) = bundled_command(fx.root.path());
    let mut options = fx.persist(&[]);
    options.stage_dir = Some(stage_dir.clone());
    // Another host (of another profile, say) still runs from the staged copy: it holds the
    // shared staging lock, so nothing may replace the copy yet.
    std::fs::create_dir_all(&stage_dir).expect("stage dir");
    std::fs::set_permissions(
        &stage_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("chmod");
    let lock_file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(stage_dir.join("staging.lock"))
        .expect("staging lock");
    std::fs::set_permissions(
        stage_dir.join("staging.lock"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .expect("chmod");
    lock_file.try_lock_shared().expect("shared");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        drop(lock_file);
    });
    let started = Instant::now();
    let session = connect(&command, &options).expect("launched once the copy was free");
    assert!(
        started.elapsed() >= Duration::from_millis(700),
        "it waited ({:?})",
        started.elapsed()
    );
    release.join().expect("release");
    assert_eq!(
        process_path(session.pid()).map(|path| canonical(&path)),
        Some(canonical(&staged_exe(&stage_dir))),
        "the host runs from the staged copy"
    );
    let pid = session.pid();
    session.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
}

fn a_hello_mismatch_is_replaced_by_a_new_host() {
    let fx = fixture();
    let old = HostSession::start(&fx.command, &fx.persist(&["--fake-archive-other"]));
    // The old host speaks another HELLO, so even its own launch refuses it; it stays up.
    let err = old.expect_err("the launcher refuses the other HELLO");
    assert!(runtime_message(&err).contains("handshake"), "{err}");
    let old_pid = err.pid().expect("pid");
    // `start` reaped its own child; start the other build detached instead and leave it.
    assert!(!alive(old_pid), "its launch reaped it");
    let old = start_detached(&fx, &["--fake-archive-other"]);
    let session = connect(&fx.command, &fx.persist(&[])).expect("replaced");
    assert!(!session.is_attached(), "a new host");
    assert_ne!(session.pid(), old, "a new host");
    wait_reaped(old, Duration::from_secs(5));
    let pid = session.pid();
    session.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
}

/// Starts a persistent fake host outside any session (as an earlier Commander left it) and
/// returns its pid once it serves.
fn start_detached(fx: &Fixture, extra: &[&str]) -> u32 {
    start_detached_as(&std::env::current_exe().expect("exe"), fx, extra)
}

fn start_detached_as(exe: &Path, fx: &Fixture, extra: &[&str]) -> u32 {
    let options = fx.persist(extra);
    let mut command = Command::new(exe);
    command
        .args([
            "--backend",
            "cef",
            "--cef-archive-sha256",
            PINNED_CEF_ARCHIVE_SHA256,
            "--channel",
            "dev",
            "--socket-dir",
        ])
        .arg(&options.socket_dir)
        .arg("--profile-dir")
        .arg(&options.profile_dir)
        .args(&options.extra_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
    let mut child = command.spawn().expect("spawn");
    let pid = child.id();
    let stdout = child.stdout.take().expect("stdout");
    let ready = std::io::BufReader::new(stdout)
        .lines()
        .find_map(|line| line.ok().filter(|line| line.starts_with("READY ")));
    assert!(ready.is_some(), "the detached host is ready");
    // Reaped by a thread of its own whenever it exits.
    std::thread::spawn(move || child.wait());
    pid
}

fn a_stale_staged_bundle_is_replaced_and_restaged() {
    let fx = fixture();
    let (command, bundle, stage_dir) = bundled_command(fx.root.path());
    let mut options = fx.persist(&[]);
    options.stage_dir = Some(stage_dir.clone());
    let first = connect(&command, &options).expect("launch");
    let old = first.pid();
    drop(first);
    assert!(alive(old), "dropping only detached");
    // Same executable, but the source bundle moved on.
    std::fs::write(bundle.join("Contents/Info.plist"), b"<plist>two</plist>").expect("plist");
    let session = connect(&command, &options).expect("replaced");
    assert!(!session.is_attached(), "launched anew");
    assert_ne!(session.pid(), old, "a new host");
    wait_reaped(old, Duration::from_secs(5));
    assert_eq!(
        std::fs::read(
            stage_dir
                .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME)
                .join("Contents/Info.plist")
        )
        .expect("staged plist"),
        b"<plist>two</plist>",
        "restaged"
    );
    assert!(
        conn_web::host_staging::staged_bundle_matches_source(&bundle, &stage_dir).expect("fresh"),
        "the staged copy matches the source again"
    );
    let pid = session.pid();
    session.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
}

fn a_cdhash_mismatch_is_replaced_and_restaged() {
    let fx = fixture();
    let (command, _bundle, stage_dir) = bundled_command(fx.root.path());
    let mut options = fx.persist(&[]);
    options.stage_dir = Some(stage_dir);
    let first = connect(&command, &options).expect("launch");
    let old = first.pid();
    let old_hash = conn_web::ipc::executable_cdhash(command.exe()).expect("signed");
    drop(first);
    // Another build of the same program: re-signed ad hoc with another identifier.
    let other = fx.root.path().join("other-build");
    std::fs::copy(command.exe(), &other).expect("copy");
    let signed = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "com.example.other-build",
        ])
        .arg(&other)
        .output()
        .expect("codesign");
    assert!(
        signed.status.success(),
        "{}",
        String::from_utf8_lossy(&signed.stderr)
    );
    std::fs::copy(&other, command.exe()).expect("replace the source executable");
    let new_hash = conn_web::ipc::executable_cdhash(command.exe()).expect("signed");
    assert_ne!(old_hash, new_hash, "another build");
    let session = connect(&command, &options).expect("replaced");
    assert_ne!(session.pid(), old, "a new host");
    wait_reaped(old, Duration::from_secs(5));
    assert_eq!(
        session.proxy().peer().cdhash.as_ref(),
        Some(&new_hash),
        "running the new build"
    );
    let pid = session.pid();
    session.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
}

/// The daily app with a page open, and another build beside it as `run-app.sh` and the other
/// automation launchers start it: with `CONN_GPUI_CEF_DIR`. Without it that build replaces the host.
fn a_debug_build_with_its_own_cef_root_leaves_the_daily_host_alone() {
    let root = tempfile::tempdir_in("/tmp").expect("tempdir");
    let fx = fixture();
    let home = root.path().join("home");
    // Where a development build with this environment keeps its profile, socket and staged host.
    let options = |cef_dir: Option<&Path>| {
        let env = |name: &str| match name {
            "HOME" => Some(home.clone().into_os_string()),
            "CONN_GPUI_CEF_DIR" => cef_dir.map(|dir| dir.as_os_str().to_owned()),
            _ => None,
        };
        let mut options = fx.persist(&[]);
        options.profile_dir = AppChannel::Dev.profile_dir_with(env).expect("profile");
        options.stage_dir = Some(AppChannel::Dev.staged_host_dir_with(env).expect("staging"));
        options.socket_dir = conn_web::host_runtime::commander_socket_dir(
            AppChannel::Dev,
            root.path(),
            &options.profile_dir,
            conn_web::ipc::own_euid(),
        )
        .expect("socket");
        options
    };
    let (daily, ..) = bundled_command(&root.path().join("daily"));
    let (debug, ..) = bundled_command(&root.path().join("debug"));
    let signed = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "com.example.debug",
        ])
        .arg(debug.exe())
        .output()
        .expect("codesign");
    assert!(signed.status.success(), "another build");

    let page = connect(&daily, &options(None)).expect("the daily host");
    let cef_dir = root.path().join("dev/cef");
    let beside = connect(&debug, &options(Some(&cef_dir))).expect("the debug host");
    assert!(!beside.is_attached(), "a host of its own");
    let pid = beside.pid();
    beside.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
    assert_eq!(page.state(), WebRuntimeState::Running, "still connected");
    assert!(alive(page.pid()), "the page's host lives on");

    let shared = connect(&debug, &options(None)).expect("the debug host");
    let pid = shared.pid();
    assert_ne!(
        pid,
        page.pid(),
        "on the shared profile it replaces the host"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while page.state() == WebRuntimeState::Running {
        assert!(Instant::now() < deadline, "and the page is lost");
        std::thread::sleep(Duration::from_millis(20));
    }
    shared.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
}

fn imposters_are_refused_and_never_replaced() {
    // Another executable on the socket.
    let fx = fixture();
    let elsewhere = fx.root.path().join("not-the-host");
    std::fs::copy(std::env::current_exe().expect("exe"), &elsewhere).expect("copy");
    let imposter = start_detached_as(&elsewhere, &fx, &[]);
    let err = connect(&fx.command, &fx.persist(&[])).expect_err("refused");
    assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
    assert_eq!(err.pid(), None, "nothing launched");
    std::thread::sleep(Duration::from_millis(200));
    assert!(alive(imposter), "never sent `Replaced`");
    assert!(
        std::os::unix::net::UnixStream::connect(fx.persist(&[]).socket_dir.join("host.sock"))
            .is_ok(),
        "and still serving"
    );
    stop(imposter);

    // The right executable, but not holding the expected profile.
    let fx = fixture();
    let imposter = start_detached(&fx, &["--fake-no-profile"]);
    let err = connect(&fx.command, &fx.persist(&[])).expect_err("refused");
    assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
    assert!(err.to_string().contains("profile"), "{err}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(alive(imposter), "never sent `Replaced`");
    stop(imposter);
}

fn stop(pid: u32) {
    let _ = Command::new("/bin/kill").arg(pid.to_string()).status();
    wait_reaped(pid, Duration::from_secs(5));
}

fn a_matching_successor_is_attached_during_the_mismatch_wait() {
    let fx = Arc::new(fixture());
    // Another build that, once replaced, lets go of everything but lingers as a process.
    let old = start_detached(&fx, &["--fake-archive-other", "--fake-linger-ms", "4000"]);
    let options = fx.persist(&[]);
    let dir = options.socket_dir.clone();
    let waiter = {
        let fx = Arc::clone(&fx);
        std::thread::spawn(move || {
            let started = Instant::now();
            let session = connect(&fx.command, &fx.persist(&[])).unwrap_or_else(|err| {
                panic!(
                    "waiter failed after {:?} (old={old}, test={}): {err:?}",
                    started.elapsed(),
                    std::process::id()
                )
            });
            (session, started.elapsed())
        })
    };
    // Once the old host let go of the directory (but still runs), another Commander starts a
    // matching successor.
    let deadline = Instant::now() + Duration::from_secs(10);
    while conn_web::ipc::host_lock_is_held(&dir).unwrap_or(true) {
        assert!(Instant::now() < deadline, "the old host let go");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(alive(old), "it lingers");
    let successor = HostSession::start(&fx.command, &options).expect("successor");
    let (session, took) = waiter.join().unwrap_or_else(|_| {
        panic!(
            "waiter failed (old={old}, test={}, successor={})",
            std::process::id(),
            successor.pid()
        )
    });
    assert!(session.is_attached(), "the waiting Commander attached");
    assert_eq!(session.pid(), successor.pid(), "to the successor");
    assert!(
        took < Duration::from_secs(4),
        "before the old host exited ({took:?})"
    );
    drop(session);
    let pid = successor.pid();
    successor.shutdown();
    wait_reaped(pid, Duration::from_secs(5));
    wait_reaped(old, Duration::from_secs(10));
}

fn another_process_answering_after_ready_is_a_lost_race() {
    let fx = fixture();
    let markers = fx.root.path().join("markers");
    std::fs::create_dir_all(&markers).expect("markers");
    let marker_arg = markers.display().to_string();
    let mut options = fx.persist(&["--fake-marker-dir", &marker_arg]);
    options.extra_args[1] = "proxy-ready".into();
    let err = HostSession::start(&fx.command, &options).expect_err("lost");
    assert!(err.lost_race(), "{err}");
    assert_reaped(&err);
    let grandchild: u32 = std::fs::read_to_string(markers.join("grandchild"))
        .expect("grandchild pid")
        .parse()
        .expect("pid");
    assert!(alive(grandchild), "the process that answered serves on");
    // The next look attaches to it.
    let session = connect(&fx.command, &fx.persist(&[])).expect("attach");
    assert!(session.is_attached(), "attached");
    assert_eq!(session.pid(), grandchild, "to the process that answered");
    session.shutdown();
    wait_reaped(grandchild, Duration::from_secs(5));
}
