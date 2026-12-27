//! Multi-process proof of the CEF host transport: real second processes authenticate over
//! `LOCAL_PEERTOKEN`, imposters are refused, the socket recovers from stale files and refuses
//! competing servers, malformed `SCM_RIGHTS` messages are refused without leaking descriptors, and
//! two reader processes copy frames from the shared-memory ring across a resize and a stalled
//! reader with zero torn frames.
//!
//! The test binary re-executes itself as the second process: with `CONN_WEB_IPC_CHILD` set,
//! [`main`] runs that child role instead of the tests.
//!
//! The tests run one at a time (`harness = false`). On macOS a socket gets close-on-exec only
//! after it is created, so a child spawned by one test while another test opens a socket could
//! inherit that socket, keep it alive, and turn a stale-socket probe into `AlreadyRunning`.

#![expect(
    clippy::expect_used,
    reason = "helpers shared by the tests and child roles panic as assertions"
)]

use conn_web::ipc::{
    self, Connection, FirstFrame, FrameRingReader, FrameRingWriter, HostLock, IpcError, IpcServer,
    PeerRejection, PeerRequirement, ReadOutcome,
};
use conn_web_proto::{
    ClientToHost, CloseReason, FrameGeometry, FrameRingAnnouncement, Hello, HostToClient, PageId,
    Preamble, RequestId, Role, ShutdownReason,
};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Every test, run in order by [`main`].
const TESTS: &[(&str, fn())] = &[
    (
        "two_reader_processes_stream_retina_frames_across_resize_with_no_torn_frames",
        two_reader_processes_stream_retina_frames_across_resize_with_no_torn_frames,
    ),
    (
        "the_host_rejects_a_process_with_another_identifier",
        the_host_rejects_a_process_with_another_identifier,
    ),
    (
        "the_host_rejects_a_resigned_imposter_binary",
        the_host_rejects_a_resigned_imposter_binary,
    ),
    (
        "the_release_requirement_rejects_an_ad_hoc_process",
        the_release_requirement_rejects_an_ad_hoc_process,
    ),
    (
        "the_client_rejects_a_host_with_another_identifier",
        the_client_rejects_a_host_with_another_identifier,
    ),
    (
        "a_live_server_in_another_process_blocks_a_second_bind",
        a_live_server_in_another_process_blocks_a_second_bind,
    ),
    (
        "a_killed_server_leaves_a_stale_socket_that_the_next_bind_recovers",
        a_killed_server_leaves_a_stale_socket_that_the_next_bind_recovers,
    ),
    (
        "competing_binds_admit_exactly_one_server",
        competing_binds_admit_exactly_one_server,
    ),
    (
        "stale_sockets_are_probed_before_removal",
        stale_sockets_are_probed_before_removal,
    ),
    (
        "a_regular_file_at_the_socket_path_is_never_removed",
        a_regular_file_at_the_socket_path_is_never_removed,
    ),
    (
        "shared_socket_directories_are_refused",
        shared_socket_directories_are_refused,
    ),
    (
        "the_default_socket_dir_is_namespaced_by_build",
        the_default_socket_dir_is_namespaced_by_build,
    ),
    (
        "malformed_scm_rights_messages_are_refused_and_their_descriptors_closed",
        malformed_scm_rights_messages_are_refused_and_their_descriptors_closed,
    ),
    ("disconnects_are_clean", disconnects_are_clean),
    (
        "handshake_requires_an_exact_match_and_sends_shutdown",
        handshake_requires_an_exact_match_and_sends_shutdown,
    ),
    (
        "a_ring_descriptor_survives_the_socket_and_maps_in_the_receiver",
        a_ring_descriptor_survives_the_socket_and_maps_in_the_receiver,
    ),
    (
        "the_host_lock_outlives_the_socket_and_admits_one_holder",
        the_host_lock_outlives_the_socket_and_admits_one_holder,
    ),
    (
        "every_directory_check_requires_exactly_0700_and_repairs_nothing",
        every_directory_check_requires_exactly_0700_and_repairs_nothing,
    ),
    (
        "a_send_deadline_is_absolute_across_partial_writes",
        a_send_deadline_is_absolute_across_partial_writes,
    ),
    (
        "the_server_reads_the_first_frame_before_its_hello",
        the_server_reads_the_first_frame_before_its_hello,
    ),
    (
        "a_first_frame_replaced_is_read_after_its_sender_left",
        a_first_frame_replaced_is_read_after_its_sender_left,
    ),
    (
        "an_idle_read_deadline_is_retryable_and_leaves_the_stream_aligned",
        an_idle_read_deadline_is_retryable_and_leaves_the_stream_aligned,
    ),
    (
        "a_read_cut_mid_frame_poisons_the_connection_and_every_clone",
        a_read_cut_mid_frame_poisons_the_connection_and_every_clone,
    ),
];

/// Runs the child role named by `CONN_WEB_IPC_CHILD`, or else every test whose name contains the
/// first non-flag argument (all tests without one), one at a time.
pub(crate) fn main() {
    if let Ok(role) = std::env::var(CHILD_ENV) {
        run_child(&role);
        return;
    }
    let filter = std::env::args()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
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

const CHILD_ENV: &str = "CONN_WEB_IPC_CHILD";
const DIR_ENV: &str = "CONN_WEB_IPC_DIR";
const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
const CHANNEL: &str = "dev";
const PAGE: PageId = PageId(1);
const TIMEOUT: Duration = Duration::from_secs(30);

fn hello() -> Hello {
    Hello::new(ARCHIVE, CHANNEL)
}

fn own_identifier() -> String {
    ipc::own_signing_identifier().expect("test binary has a signing identifier")
}

/// The requirement both ends of the multi-process tests use: same user, valid (ad-hoc)
/// signature, and exactly this test binary's identifier.
fn own_requirement() -> PeerRequirement {
    PeerRequirement::AdHocIdentifier {
        identifier: own_identifier(),
    }
}

fn socket_dir(root: &tempfile::TempDir) -> PathBuf {
    root.path().join("ns")
}

/// Runs `exe` as a child in `role`, with the socket directory `dir`.
fn spawn_child_of(exe: &Path, role: &str, dir: &Path) -> Child {
    Command::new(exe)
        .env(CHILD_ENV, role)
        .env(DIR_ENV, dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn child test process")
}

fn spawn_child(role: &str, dir: &Path) -> Child {
    let exe = std::env::current_exe().expect("current exe");
    spawn_child_of(&exe, role, dir)
}

/// The child's `RESULT ` line.
fn child_result(child: Child) -> String {
    let output = child.wait_with_output().expect("wait for child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("RESULT "))
        .unwrap_or_else(|| panic!("child printed no RESULT line; stdout:\n{stdout}"))
        .to_owned()
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Child roles
// ---------------------------------------------------------------------------------------------

fn run_child(role: &str) {
    let dir = PathBuf::from(std::env::var(DIR_ENV).expect("socket dir"));
    let result = match role {
        "reader-outgoing" => run_reader(&dir, Role::Controller, None),
        "reader-observer" => run_reader(&dir, Role::Observer, Some(Duration::from_millis(40))),
        "connect" => run_connect(&dir),
        "imposter" => run_imposter(&dir),
        "serve" => run_serve(&dir),
        other => format!("unknown role {other}"),
    };
    println!("RESULT {result}");
    std::io::stdout().flush().expect("flush");
}

/// Connects, authenticates the host, and reports whether the host let it through the handshake.
fn run_connect(dir: &Path) -> String {
    let mut conn = match ipc::connect(dir, &own_requirement()) {
        Ok(conn) => conn,
        Err(err) => return format!("connect-failed {err}"),
    };
    // macOS refuses `SO_RCVTIMEO` with `EINVAL` once the peer has closed; the host may already
    // have refused this process.
    let _ = conn.set_read_timeout(Some(TIMEOUT));
    match conn.handshake(&hello()) {
        Ok(()) => "accepted".to_owned(),
        Err(IpcError::Disconnected | IpcError::Io(_)) => "disconnected".to_owned(),
        Err(err) => format!("error {err}"),
    }
}

/// A process the host must refuse, and that refuses the host. It stays on its first connection until the host has judged
/// it, because nobody can read the signature of a process that already left. Then it checks the host itself.
fn run_imposter(dir: &Path) -> String {
    let mut conn = match ipc::connect(dir, &PeerRequirement::SameUser) {
        Ok(conn) => conn,
        Err(err) => return format!("not judged: {err}"),
    };
    // As in `run_connect`.
    let _ = conn.set_read_timeout(Some(TIMEOUT));
    match conn.handshake(&hello()) {
        Ok(()) => return "accepted".to_owned(),
        Err(IpcError::Disconnected | IpcError::Io(_)) => {}
        Err(err) => return format!("error {err}"),
    }
    match ipc::connect(dir, &own_requirement()) {
        Ok(_) => "trusted the host".to_owned(),
        Err(err) => format!("connect-failed {err}"),
    }
}

/// Binds a same-user server, prints `READY`, and serves one client until it disconnects or the
/// parent kills this process.
fn run_serve(dir: &Path) -> String {
    let server = match IpcServer::bind(dir, PeerRequirement::SameUser) {
        Ok(server) => server,
        Err(err) => return format!("bind-failed {err}"),
    };
    println!("READY");
    std::io::stdout().flush().expect("flush");
    match server.accept_timeout(TIMEOUT) {
        Ok(mut conn) => {
            let _ = conn.handshake(&hello());
            let _ = conn.set_read_timeout(Some(TIMEOUT));
            while conn.recv().is_ok() {}
            "served".to_owned()
        }
        Err(err) => format!("accept-failed {err}"),
    }
}

/// Checks a frame written by `write_test_frame`: its header names `frame_no` and every byte after
/// it is the frame's fill byte. Returns the writer's timestamp, or `None` for a torn frame.
fn check_frame(buf: &[u8], frame_no: u64) -> Option<u64> {
    let stamped = u64::from_le_bytes(buf[0..8].try_into().ok()?);
    let stamp = u64::from_le_bytes(buf[8..16].try_into().ok()?);
    let fill = fill_byte(frame_no);
    // `a[..n-1] == a[1..]` holds only when all bytes are equal, and compiles to one `memcmp`.
    let body = &buf[16..];
    let whole =
        stamped == frame_no && body.first() == Some(&fill) && body[..body.len() - 1] == body[1..];
    whole.then_some(stamp)
}

fn fill_byte(frame_no: u64) -> u8 {
    (frame_no % 251) as u8 + 1
}

/// A reader process: attaches as `role`, copies frames from each announced ring until the page
/// closes, and reports frames, torn frames, generations seen and latency.
fn run_reader(dir: &Path, role: Role, stall: Option<Duration>) -> String {
    let mut conn = ipc::connect(dir, &own_requirement()).expect("connect");
    conn.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    conn.handshake(&hello()).expect("handshake");
    conn.send_message(
        &ClientToHost::Attach {
            request: RequestId(1),
            page: PAGE,
            role,
        },
        None,
    )
    .expect("attach");

    let (tx, rx) = mpsc::channel::<(HostToClient, Option<OwnedFd>)>();
    let mut inbox = conn.try_clone().expect("clone");
    std::thread::spawn(move || {
        while let Ok(message) = inbox.recv_message::<HostToClient>() {
            if tx.send(message).is_err() {
                break;
            }
        }
    });

    let mut reader: Option<FrameRingReader> = None;
    let mut buf = Vec::new();
    let (mut frames, mut torn, mut retries, mut stalls) = (0u64, 0u64, 0u64, 0u64);
    let mut generations = Vec::new();
    let mut latencies = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    'run: while Instant::now() < deadline {
        while let Ok((message, fd)) = rx.try_recv() {
            match message {
                HostToClient::FrameRing(announcement) => {
                    let fd = fd.expect("ring descriptor");
                    let next = FrameRingReader::attach(fd).expect("attach ring");
                    assert_eq!(
                        next.geometry().generation,
                        announcement.geometry.generation,
                        "announced generation matches the ring"
                    );
                    if let Some(old) = reader.take() {
                        retries += old.retries();
                    }
                    generations.push(next.geometry().generation);
                    reader = Some(next);
                }
                HostToClient::PageClosed { .. } => break 'run,
                _ => {}
            }
        }
        let Some(ring) = reader.as_mut() else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        match ring.read_latest(&mut buf) {
            ReadOutcome::Frame { frame_no } => {
                frames += 1;
                match check_frame(&buf, frame_no) {
                    Some(stamp) => latencies.push(now_nanos().saturating_sub(stamp)),
                    None => torn += 1,
                }
                if let Some(stall) = stall
                    && frames % 10 == 0
                {
                    stalls += 1;
                    std::thread::sleep(stall);
                }
            }
            ReadOutcome::Unchanged | ReadOutcome::Contended => {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
    if let Some(ring) = reader {
        retries += ring.retries();
    }
    latencies.sort_unstable();
    let pick = |q: f64| {
        latencies
            .get(((latencies.len() as f64 * q) as usize).min(latencies.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0)
    };
    format!(
        "frames={frames} torn={torn} retries={retries} stalls={stalls} generations={} p50_us={} p95_us={} max_us={}",
        generations
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(","),
        pick(0.50) / 1000,
        pick(0.95) / 1000,
        latencies.last().copied().unwrap_or(0) / 1000,
    )
}

fn field(result: &str, key: &str) -> u64 {
    result
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("missing {key} in {result}"))
}

// ---------------------------------------------------------------------------------------------
// Multi-process tests
// ---------------------------------------------------------------------------------------------

fn write_test_frame(writer: &mut FrameRingWriter) {
    writer.write_with(|frame_no, slot| {
        slot[16..].fill(fill_byte(frame_no));
        slot[0..8].copy_from_slice(&frame_no.to_le_bytes());
        slot[8..16].copy_from_slice(&now_nanos().to_le_bytes());
    });
}

fn announce(conns: &mut [Connection], writer: &FrameRingWriter) {
    let geometry = writer.geometry();
    let message = HostToClient::FrameRing(FrameRingAnnouncement {
        page: PAGE,
        geometry: FrameGeometry {
            generation: geometry.generation,
            width: geometry.width,
            height: geometry.height,
            scale_milli: 2000,
        },
    });
    for conn in conns {
        conn.send_message(&message, Some(writer.fd()))
            .expect("announce ring");
    }
}

/// Writes frames at 120 Hz for `duration`.
fn paint_for(writer: &mut FrameRingWriter, duration: Duration) -> u64 {
    let interval = Duration::from_micros(8_333);
    let started = Instant::now();
    let mut next = started;
    let mut written = 0;
    while started.elapsed() < duration {
        write_test_frame(writer);
        written += 1;
        next += interval;
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    written
}

fn two_reader_processes_stream_retina_frames_across_resize_with_no_torn_frames() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let server = IpcServer::bind(&dir, own_requirement()).expect("bind");

    let outgoing = spawn_child("reader-outgoing", &dir);
    let observer = spawn_child("reader-observer", &dir);

    let mut conns = Vec::new();
    let mut roles = Vec::new();
    for _ in 0..2 {
        let mut conn = server.accept_timeout(TIMEOUT).expect("accept reader");
        assert_eq!(
            conn.peer().signing_identifier.as_deref(),
            Some(own_identifier().as_str()),
            "the peer's identifier comes from its audit token"
        );
        assert_ne!(
            conn.peer().pid,
            std::process::id() as i32,
            "a real second process"
        );
        conn.set_read_timeout(Some(TIMEOUT)).expect("timeout");
        conn.handshake(&hello()).expect("handshake");
        let (message, fd) = conn.recv_message::<ClientToHost>().expect("attach");
        assert!(fd.is_none(), "attach carries no descriptor");
        let ClientToHost::Attach { role, .. } = message else {
            panic!("expected attach, got {message:?}");
        };
        roles.push(role);
        conns.push(conn);
    }
    assert!(
        roles.contains(&Role::Controller) && roles.contains(&Role::Observer),
        "an outgoing and an observer reader: {roles:?}"
    );

    // Retina 2560x1600 at 120 Hz, then a resize to a fresh ring.
    let mut writer = FrameRingWriter::create(2560, 1600, 1).expect("ring");
    announce(&mut conns, &writer);
    let first = paint_for(&mut writer, Duration::from_millis(1500));
    let mut resized = writer.resize(1280, 800).expect("resize");
    announce(&mut conns, &resized);
    drop(writer);
    let second = paint_for(&mut resized, Duration::from_millis(1000));
    for conn in &mut conns {
        conn.send_message(
            &HostToClient::PageClosed {
                page: PAGE,
                reason: CloseReason::Closed,
            },
            None,
        )
        .expect("close page");
    }

    let outgoing = child_result(outgoing);
    let observer = child_result(observer);
    eprintln!("wrote {first} + {second} frames\n  outgoing: {outgoing}\n  observer: {observer}");
    for (name, result) in [("outgoing", &outgoing), ("observer", &observer)] {
        assert_eq!(field(result, "torn"), 0, "{name} saw torn frames: {result}");
        assert!(
            field(result, "frames") > 0,
            "{name} copied frames: {result}"
        );
        assert!(
            result.contains("generations=1,2"),
            "{name} followed the resize: {result}"
        );
    }
    assert!(
        field(&observer, "stalls") > 0,
        "the observer stalled: {observer}"
    );
    // Latency is printed above, not asserted: shared CI runners are too loaded for a bound to
    // mean anything. Torn frames, the resize and both readers are what this test proves.
}

fn the_host_rejects_a_process_with_another_identifier() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    // The host expects Conn; the child is this test binary.
    let server = IpcServer::bind(
        &dir,
        PeerRequirement::AdHocIdentifier {
            identifier: ipc::CONN_MAC_SIGNING_ID.to_owned(),
        },
    )
    .expect("bind");
    let child = spawn_child("connect", &dir);
    let err = server
        .accept_timeout(TIMEOUT)
        .expect_err("imposter refused");
    match err {
        IpcError::PeerRejected(PeerRejection::IdentifierMismatch { expected, actual }) => {
            assert_eq!(expected, ipc::CONN_MAC_SIGNING_ID, "expected identifier");
            assert_eq!(
                actual,
                Some(own_identifier()),
                "the child's real identifier"
            );
        }
        other => panic!("unexpected error {other:?}"),
    }
    assert_eq!(
        child_result(child),
        "disconnected",
        "the imposter got nothing"
    );
}

fn the_host_rejects_a_resigned_imposter_binary() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let imposter = root.path().join("imposter");
    std::fs::copy(std::env::current_exe().expect("exe"), &imposter).expect("copy binary");
    let status = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "dev.hardimpact.conn.imposter",
        ])
        .arg(&imposter)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run codesign");
    assert!(status.success(), "ad-hoc re-sign of the copy");

    let server = IpcServer::bind(&dir, own_requirement()).expect("bind");
    let child = spawn_child_of(&imposter, "imposter", &dir);
    let err = server
        .accept_timeout(TIMEOUT)
        .expect_err("imposter refused");
    match err {
        IpcError::PeerRejected(PeerRejection::IdentifierMismatch { actual, .. }) => {
            assert_eq!(
                actual.as_deref(),
                Some("dev.hardimpact.conn.imposter"),
                "identifier read from the imposter's own signature"
            );
        }
        other => panic!("unexpected error {other:?}"),
    }
    // The imposter in turn refuses the host: the host is not signed `dev.hardimpact.conn.imposter`.
    let result = child_result(child);
    assert!(
        result.starts_with("connect-failed"),
        "imposter result: {result}"
    );
}

fn the_release_requirement_rejects_an_ad_hoc_process() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    // Even with the right identifier, an ad-hoc signature is not a Developer ID signature.
    let server =
        IpcServer::bind(&dir, PeerRequirement::developer_id(&own_identifier())).expect("bind");
    let child = spawn_child("connect", &dir);
    let err = server.accept_timeout(TIMEOUT).expect_err("ad-hoc refused");
    assert!(
        matches!(err, IpcError::PeerRejected(PeerRejection::Requirement(_))),
        "{err:?}"
    );
    assert_eq!(child_result(child), "disconnected", "the child got nothing");
}

/// Starts a `serve` child and waits for its `READY`.
fn spawn_server_child(dir: &Path) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut child = spawn_child("serve", dir);
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    loop {
        line.clear();
        let n = stdout.read_line(&mut line).expect("read child");
        assert!(n > 0, "server child exited before READY");
        if line.trim_end() == "READY" {
            break;
        }
        assert!(!line.starts_with("RESULT"), "server child failed: {line}");
    }
    (child, stdout)
}

fn the_client_rejects_a_host_with_another_identifier() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (mut child, _stdout) = spawn_server_child(&dir);
    let err = ipc::connect(
        &dir,
        &PeerRequirement::AdHocIdentifier {
            identifier: ipc::CEF_HOST_SIGNING_ID.to_owned(),
        },
    )
    .expect_err("imposter host refused");
    assert!(
        matches!(
            err,
            IpcError::PeerRejected(PeerRejection::IdentifierMismatch { .. })
        ),
        "{err:?}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

fn a_live_server_in_another_process_blocks_a_second_bind() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (mut child, _stdout) = spawn_server_child(&dir);
    let err = IpcServer::bind(&dir, PeerRequirement::SameUser).expect_err("second server");
    assert!(matches!(err, IpcError::AlreadyRunning), "{err:?}");
    assert!(
        dir.join(ipc::SOCKET_FILE).exists(),
        "the live socket was not removed"
    );
    let _ = child.kill();
    let _ = child.wait();
}

fn a_killed_server_leaves_a_stale_socket_that_the_next_bind_recovers() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (mut child, _stdout) = spawn_server_child(&dir);
    child.kill().expect("kill server child");
    child.wait().expect("reap");
    assert!(
        dir.join(ipc::SOCKET_FILE).exists(),
        "SIGKILL left the socket file behind"
    );

    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("recover stale socket");
    let accept = std::thread::spawn(move || {
        let conn = server.accept_timeout(TIMEOUT).map(|_| ());
        (server, conn)
    });
    let conn = ipc::connect(&dir, &PeerRequirement::SameUser);
    let (_server, accepted) = accept.join().expect("accept thread");
    assert!(
        conn.is_ok() && accepted.is_ok(),
        "the recovered socket serves clients"
    );
}

// ---------------------------------------------------------------------------------------------
// In-process socket tests (real kernel sockets and peer tokens, one process)
// ---------------------------------------------------------------------------------------------

/// A connected `(host, client)` pair, both authenticated as the same user.
fn pair(dir: &Path) -> (IpcServer, Connection, Connection) {
    let server = IpcServer::bind(dir, PeerRequirement::SameUser).expect("bind");
    let accepting = std::thread::scope(|scope| {
        let accept = scope.spawn(|| server.accept_timeout(TIMEOUT));
        let client = ipc::connect(dir, &PeerRequirement::SameUser).expect("connect");
        (
            accept.join().expect("accept thread").expect("accept"),
            client,
        )
    });
    let (host, client) = accepting;
    host.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    client.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    (server, host, client)
}

fn header(len: u32, fds: u8) -> Vec<u8> {
    let mut bytes = len.to_le_bytes().to_vec();
    bytes.extend([fds, 0, 0, 0]);
    bytes
}

/// True when every read end of the pipe behind `write` is closed (a write fails with `EPIPE`).
fn read_end_closed(mut write: std::io::PipeWriter) -> bool {
    matches!(write.write(b"x"), Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe)
}

fn competing_binds_admit_exactly_one_server() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| IpcServer::bind(&dir, PeerRequirement::SameUser)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("bind thread"))
            .collect()
    });
    let winners = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(winners, 1, "exactly one server binds: {results:?}");
    assert!(
        results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|e| matches!(e, IpcError::AlreadyRunning)),
        "losers see AlreadyRunning: {results:?}"
    );
    drop(results);
    assert!(
        !dir.join(ipc::SOCKET_FILE).exists(),
        "the winner removed its socket on drop"
    );
    IpcServer::bind(&dir, PeerRequirement::SameUser).expect("rebind after the winner left");
}

fn stale_sockets_are_probed_before_removal() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    std::fs::create_dir(&dir).expect("dir");
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("chmod");
    let path = dir.join(ipc::SOCKET_FILE);

    // A live listener without the lock (an older host): refused, and left alone.
    let live = std::os::unix::net::UnixListener::bind(&path).expect("rogue listener");
    let err = IpcServer::bind(&dir, PeerRequirement::SameUser).expect_err("live socket");
    assert!(matches!(err, IpcError::AlreadyRunning), "{err:?}");
    assert!(path.exists(), "a live socket is never unlinked");

    // The same socket once nobody listens: stale, recovered.
    drop(live);
    assert!(path.exists(), "the dead listener's file remains");
    IpcServer::bind(&dir, PeerRequirement::SameUser).expect("recover stale socket");
}

fn a_regular_file_at_the_socket_path_is_never_removed() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    std::fs::create_dir(&dir).expect("dir");
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("chmod");
    let path = dir.join(ipc::SOCKET_FILE);
    std::fs::write(&path, b"keep me").expect("file");
    let err = IpcServer::bind(&dir, PeerRequirement::SameUser).expect_err("not a socket");
    assert!(matches!(err, IpcError::InsecureDirectory(_)), "{err:?}");
    assert_eq!(
        std::fs::read(&path).expect("read"),
        b"keep me",
        "file untouched"
    );
}

fn shared_socket_directories_are_refused() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    std::fs::create_dir(&dir).expect("dir");
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");
    let err = IpcServer::bind(&dir, PeerRequirement::SameUser).expect_err("0755 dir");
    assert!(matches!(err, IpcError::InsecureDirectory(_)), "{err:?}");
    let err = ipc::connect(&dir, &PeerRequirement::SameUser).expect_err("0755 dir");
    assert!(matches!(err, IpcError::InsecureDirectory(_)), "{err:?}");
}

fn the_default_socket_dir_is_namespaced_by_build() {
    let dir = ipc::default_socket_dir();
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    assert_eq!(
        name, "dev.hardimpact.conn.cef-host.dev",
        "development namespace"
    );
}

fn malformed_scm_rights_messages_are_refused_and_their_descriptors_closed() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (_server, mut host, client) = pair(&dir);

    // Declares a descriptor, sends none.
    let mut bytes = header(2, 1);
    bytes.extend(b"{}");
    ipc::send_raw_for_tests(&client, &bytes, &[]).expect("send");
    assert!(
        matches!(host.recv(), Err(IpcError::Malformed(_))),
        "missing descriptor refused"
    );

    // Declares none, sends one: refused, and the descriptor is closed.
    let (read, write) = std::io::pipe().expect("pipe");
    let mut bytes = header(2, 0);
    bytes.extend(b"{}");
    ipc::send_raw_for_tests(&client, &bytes, &[read.as_fd()]).expect("send");
    drop(read);
    assert!(
        matches!(host.recv(), Err(IpcError::Malformed(_))),
        "unexpected descriptor refused"
    );
    assert!(read_end_closed(write), "the received descriptor was closed");

    // Declares one, sends two: refused, both closed.
    let (read_a, write_a) = std::io::pipe().expect("pipe");
    let (read_b, write_b) = std::io::pipe().expect("pipe");
    let mut bytes = header(2, 1);
    bytes.extend(b"{}");
    ipc::send_raw_for_tests(&client, &bytes, &[read_a.as_fd(), read_b.as_fd()]).expect("send");
    drop((read_a, read_b));
    assert!(
        matches!(host.recv(), Err(IpcError::Malformed(_))),
        "extra descriptor refused"
    );
    assert!(read_end_closed(write_a), "first descriptor closed");
    assert!(read_end_closed(write_b), "second descriptor closed");

    // Declares more descriptors than a message may carry.
    let mut bytes = header(2, 3);
    bytes.extend(b"{}");
    ipc::send_raw_for_tests(&client, &bytes, &[]).expect("send");
    assert!(
        matches!(host.recv(), Err(IpcError::Malformed(_))),
        "too many declared"
    );

    // Non-zero reserved bytes.
    let mut bytes = vec![2, 0, 0, 0, 0, 9, 0, 0];
    bytes.extend(b"{}");
    ipc::send_raw_for_tests(&client, &bytes, &[]).expect("send");
    assert!(
        matches!(host.recv(), Err(IpcError::Malformed(_))),
        "reserved bytes refused"
    );

    // A well-formed message carrying a descriptor that is not a ring.
    let (read, _write) = std::io::pipe().expect("pipe");
    let mut client = client;
    client
        .send(b"{}", Some(read.as_fd()))
        .expect("send pipe descriptor");
    let received = host.recv().expect("well-formed message");
    let fd = received.fd.expect("descriptor arrives");
    assert!(
        FrameRingReader::attach(fd).is_err(),
        "a pipe is refused as a frame ring"
    );

    // The connection stays usable after refused messages.
    client
        .send_message(&Preamble::Hello(hello()), None)
        .expect("send");
    let (message, fd) = host.recv_message::<Preamble>().expect("valid message");
    assert_eq!(message, Preamble::Hello(hello()), "stream still aligned");
    assert!(fd.is_none(), "no descriptor");
    assert!(
        !host.is_poisoned(),
        "a whole frame refused for what it holds never poisons"
    );
}

fn disconnects_are_clean() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);

    // Between messages: Disconnected, and sending to the gone peer fails without SIGPIPE.
    let (_server, mut host, client) = pair(&dir);
    drop(client);
    assert!(
        matches!(host.recv(), Err(IpcError::Disconnected)),
        "clean EOF"
    );
    let mut failed = false;
    for _ in 0..4 {
        if host.send(b"{}", None).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "sending to a closed peer fails");
    drop((host, _server));

    // Mid-message: a truncated payload is malformed.
    let (_server, mut host, client) = pair(&root.path().join("ns2"));
    let mut bytes = header(100, 0);
    bytes.extend(b"{\"partial");
    ipc::send_raw_for_tests(&client, &bytes, &[]).expect("send");
    drop(client);
    assert!(
        matches!(host.recv(), Err(IpcError::Malformed(_))),
        "truncated payload"
    );
}

fn handshake_requires_an_exact_match_and_sends_shutdown() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (_server, mut host, mut client) = pair(&dir);
    let other = std::thread::spawn(move || {
        let result = client.handshake(&Hello::new(ARCHIVE, "release"));
        (client, result)
    });
    let host_result = host.handshake(&hello());
    let (_client, client_result) = other.join().expect("client thread");
    assert!(
        matches!(
            host_result,
            Err(IpcError::Handshake(ShutdownReason::ChannelMismatch))
        ),
        "host refuses: {host_result:?}"
    );
    assert!(
        matches!(
            client_result,
            Err(IpcError::Handshake(ShutdownReason::ChannelMismatch))
        ),
        "client refuses: {client_result:?}"
    );

    // A peer that only sends SHUTDOWN is reported with its reason.
    let (_server, mut host, mut client) = pair(&root.path().join("ns2"));
    client
        .send_message(
            &Preamble::Shutdown {
                reason: ShutdownReason::HostExiting,
            },
            None,
        )
        .expect("send");
    assert!(
        matches!(
            host.handshake(&hello()),
            Err(IpcError::PeerShutdown(ShutdownReason::HostExiting))
        ),
        "peer shutdown reported"
    );
}

fn a_ring_descriptor_survives_the_socket_and_maps_in_the_receiver() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (_server, mut host, mut client) = pair(&dir);
    let mut writer = FrameRingWriter::create(64, 64, 3).expect("ring");
    host.send(b"{}", Some(writer.fd())).expect("send ring");
    let fd = client.recv().expect("recv").fd.expect("ring descriptor");
    let mut reader = FrameRingReader::attach(fd).expect("attach");
    write_test_frame(&mut writer);
    let mut buf = Vec::new();
    assert_eq!(
        reader.read_latest(&mut buf),
        ReadOutcome::Frame { frame_no: 1 },
        "frame through a passed descriptor"
    );
    assert!(check_frame(&buf, 1).is_some(), "whole frame");
}

// ---------------------------------------------------------------------------------------------
// Persistence substrate: the host lock, private directories, send deadlines, first frames
// ---------------------------------------------------------------------------------------------

fn the_host_lock_outlives_the_socket_and_admits_one_holder() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    assert!(
        !ipc::host_lock_is_held(&dir).expect("absent dir"),
        "nothing holds a directory that does not exist"
    );
    assert!(!dir.exists(), "the read-only probe created nothing");
    let lock = HostLock::acquire(&dir).expect("lock");
    assert!(ipc::host_lock_is_held(&dir).expect("probe"), "held");
    assert!(
        matches!(HostLock::acquire(&dir), Err(IpcError::AlreadyRunning)),
        "one holder"
    );
    assert!(
        matches!(
            IpcServer::bind(&dir, PeerRequirement::SameUser),
            Err(IpcError::AlreadyRunning)
        ),
        "a server that takes the lock itself is refused"
    );
    let server = IpcServer::bind_with_lock(&lock, PeerRequirement::SameUser).expect("bind");
    let socket = dir.join(ipc::SOCKET_FILE);
    assert!(socket.exists(), "bound");
    drop(server);
    assert!(!socket.exists(), "the server removed its socket");
    assert!(
        ipc::host_lock_is_held(&dir).expect("probe"),
        "the lock outlives the socket"
    );
    assert!(
        matches!(HostLock::acquire(&dir), Err(IpcError::AlreadyRunning)),
        "nobody takes the directory while the lock lives"
    );
    drop(lock);
    assert!(!ipc::host_lock_is_held(&dir).expect("probe"), "released");
    let again = HostLock::acquire(&dir).expect("the next holder");
    // A lock file swapped under a holder is refused before it binds.
    std::fs::remove_file(dir.join(ipc::LOCK_FILE)).expect("unlink");
    std::fs::write(dir.join(ipc::LOCK_FILE), b"").expect("replace");
    assert!(
        matches!(
            IpcServer::bind_with_lock(&again, PeerRequirement::SameUser),
            Err(IpcError::InsecureDirectory(_))
        ),
        "a replaced lock file"
    );
}

fn every_directory_check_requires_exactly_0700_and_repairs_nothing() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let root = tempfile::tempdir().expect("tempdir");
    let mut tried = 0;
    for mode in [0o755, 0o750, 0o705, 0o701, 0o710, 0o1700, 0o2700, 0o4700] {
        let dir = root.path().join(format!("m{mode:o}"));
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).expect("chmod");
        let actual = std::fs::metadata(&dir).expect("meta").mode() & 0o7777;
        if actual == 0o700 {
            // The file system dropped the special bit; nothing to refuse.
            continue;
        }
        tried += 1;
        let checks: [(&str, Result<(), IpcError>); 4] = [
            (
                "bind",
                IpcServer::bind(&dir, PeerRequirement::SameUser).map(drop),
            ),
            (
                "connect",
                ipc::connect(&dir, &PeerRequirement::SameUser).map(drop),
            ),
            ("lock", HostLock::acquire(&dir).map(drop)),
            ("probe", ipc::host_lock_is_held(&dir).map(drop)),
        ];
        for (what, result) in checks {
            assert!(
                matches!(result, Err(IpcError::InsecureDirectory(_))),
                "{what} refuses mode {actual:o}: {result:?}"
            );
        }
        assert_eq!(
            std::fs::metadata(&dir).expect("meta").mode() & 0o7777,
            actual,
            "mode {actual:o} was not repaired"
        );
        assert!(
            !dir.join(ipc::LOCK_FILE).exists(),
            "no lock file in a refused directory"
        );
    }
    assert!(tried >= 5, "the plain modes were all tried");

    // A symlink to a private directory is no private directory.
    let real = root.path().join("real");
    std::fs::create_dir(&real).expect("mkdir");
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    assert!(
        matches!(
            IpcServer::bind(&link, PeerRequirement::SameUser),
            Err(IpcError::InsecureDirectory(_))
        ),
        "IpcServer::bind refuses a symlinked directory"
    );
    assert!(
        matches!(
            ipc::connect(&link, &PeerRequirement::SameUser),
            Err(IpcError::InsecureDirectory(_))
        ),
        "ipc::connect refuses a symlinked directory"
    );
    assert!(
        matches!(
            HostLock::acquire(&link),
            Err(IpcError::InsecureDirectory(_))
        ),
        "HostLock::acquire refuses a symlinked directory"
    );
    assert!(
        matches!(
            ipc::host_lock_is_held(&link),
            Err(IpcError::InsecureDirectory(_))
        ),
        "ipc::host_lock_is_held refuses a symlinked directory"
    );
    // A symlinked lock file is never followed.
    let target = root.path().join("elsewhere");
    std::fs::write(&target, b"").expect("target");
    std::os::unix::fs::symlink(&target, real.join(ipc::LOCK_FILE)).expect("symlink lock");
    assert!(HostLock::acquire(&real).is_err(), "a symlinked lock file");
    assert!(ipc::host_lock_is_held(&real).is_err(), "probe too");
}

fn a_send_deadline_is_absolute_across_partial_writes() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (_server, mut host, client) = pair(&dir);
    // The client drains a few bytes at a time, so every write makes some progress and a
    // timeout per write would never fire.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut raw = std::os::unix::net::UnixStream::from(
        client.as_fd().try_clone_to_owned().expect("dup client"),
    );
    let draining = {
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            use std::io::Read as _;
            raw.set_read_timeout(Some(Duration::from_millis(5)))
                .expect("timeout");
            let mut chunk = [0u8; 2048];
            let mut drained = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                if let Ok(n) = raw.read(&mut chunk) {
                    drained += n;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            drained
        })
    };
    let payload = vec![b'x'; conn_web_proto::MAX_MESSAGE_BYTES];
    let timeout = Duration::from_millis(300);
    host.set_write_timeout(Some(timeout));
    let started = Instant::now();
    let result = host.send(&payload, None);
    let took = started.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Release);
    let drained = draining.join().expect("drain thread");
    drop(client);
    assert!(drained > 0, "the reader made progress");
    assert!(
        matches!(result, Err(IpcError::Disconnected)),
        "a frame that cannot be written in time: {result:?}"
    );
    assert!(
        took >= timeout && took < timeout + Duration::from_millis(250),
        "the deadline is absolute: {took:?}"
    );

    // The frame was cut part-way: the connection is poisoned and shut down for every handle.
    assert!(host.is_poisoned(), "a cut write poisons");
    assert!(
        matches!(host.send(b"{}", None), Err(IpcError::Poisoned)),
        "no send after a cut frame"
    );
    assert!(
        matches!(host.recv(), Err(IpcError::Poisoned)),
        "no receive after a cut frame"
    );

    // A stalled reader: an explicit deadline bounds the send the same way.
    let (_server, mut host, _client) = pair(&root.path().join("ns2"));
    let mut clone = host.try_clone().expect("clone");
    let started = Instant::now();
    let mut failed = None;
    for _ in 0..64 {
        let deadline = Instant::now() + Duration::from_millis(100);
        if let Err(err) = host.send_until(&payload, None, Some(deadline)) {
            failed = Some(err);
            break;
        }
    }
    assert!(
        matches!(failed, Some(IpcError::Disconnected)),
        "a stalled reader: {failed:?}"
    );
    assert!(clone.is_poisoned(), "the poison is shared with clones");
    assert!(
        matches!(
            clone.send_until(b"{}", None, Some(Instant::now() + Duration::from_secs(1))),
            Err(IpcError::Poisoned)
        ),
        "the clone sends nothing"
    );
    assert!(
        matches!(
            clone.recv_limited(ipc::ReadLimit::new(Instant::now() + TIMEOUT, None)),
            Err(IpcError::Poisoned)
        ),
        "the clone receives nothing"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "bounded: {:?}",
        started.elapsed()
    );
}

fn the_server_reads_the_first_frame_before_its_hello() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (_server, mut host, mut client) = pair(&dir);
    let other = std::thread::spawn(move || {
        let result = client.handshake(&hello());
        (client, result)
    });
    let accepted = host.accept_preamble(&hello(), TIMEOUT);
    let (_client, client_result) = other.join().expect("client thread");
    assert_eq!(
        accepted.expect("host"),
        FirstFrame::Hello,
        "a matching HELLO"
    );
    client_result.expect("the client's own handshake is unchanged");

    // A mismatched HELLO still gets the server's HELLO, then SHUTDOWN.
    let (_server, mut host, mut client) = pair(&root.path().join("ns2"));
    client
        .send_message(&Preamble::Hello(Hello::new(ARCHIVE, "release")), None)
        .expect("send");
    assert!(
        matches!(
            host.accept_preamble(&hello(), TIMEOUT),
            Err(IpcError::Handshake(ShutdownReason::ChannelMismatch))
        ),
        "the server refuses the mismatch"
    );
    let (first, _) = client.recv_message::<Preamble>().expect("server HELLO");
    assert_eq!(first, Preamble::Hello(hello()), "the server's HELLO first");
    let (second, _) = client.recv_message::<Preamble>().expect("server SHUTDOWN");
    assert_eq!(
        second,
        Preamble::Shutdown {
            reason: ShutdownReason::ChannelMismatch
        },
        "then SHUTDOWN"
    );

    // Silence is a timeout, and nothing was sent.
    let (_server, mut host, mut client) = pair(&root.path().join("ns3"));
    let err = host
        .accept_preamble(&hello(), Duration::from_millis(100))
        .expect_err("silent client");
    assert!(
        matches!(&err, IpcError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock),
        "{err:?}"
    );
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("timeout");
    assert!(client.recv().is_err(), "the server said nothing");
}

fn a_first_frame_replaced_is_read_after_its_sender_left() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");

    // After the server accepted: the sender writes `SHUTDOWN` and is gone at once.
    let accepted = std::thread::scope(|scope| {
        let accept = scope.spawn(|| server.accept_timeout(TIMEOUT));
        let mut client = ipc::connect(&dir, &PeerRequirement::SameUser).expect("connect");
        let host = accept.join().expect("accept thread").expect("accept");
        client
            .send_shutdown(ShutdownReason::Replaced)
            .expect("send replaced");
        drop(client);
        host
    });
    let mut host = accepted;
    assert_eq!(
        host.accept_preamble(&hello(), TIMEOUT)
            .expect("first frame"),
        FirstFrame::Shutdown(ShutdownReason::Replaced),
        "read although its sender left"
    );
    // The acknowledgement cannot land; it fails cleanly instead of raising `SIGPIPE`.
    let ack = host.send_shutdown(ShutdownReason::HostExiting);
    let ack_again = host.send_shutdown(ShutdownReason::HostExiting);
    assert!(
        ack.is_err() || ack_again.is_err(),
        "the ack to a closed peer fails"
    );

    // Before the server accepted: the kernel no longer names the peer, so it cannot be
    // authenticated and its frame is never read. A replacing client keeps its connection open
    // until the server accepted it (its own `connect` authenticates the server first).
    let mut raw =
        std::os::unix::net::UnixStream::connect(dir.join(ipc::SOCKET_FILE)).expect("raw connect");
    let bytes = conn_web_proto::encode(&Preamble::Shutdown {
        reason: ShutdownReason::Replaced,
    })
    .expect("encode");
    let mut frame = header(u32::try_from(bytes.len()).expect("len"), 0);
    frame.extend(&bytes);
    raw.write_all(&frame).expect("write");
    drop(raw);
    let refused = server
        .accept_timeout(TIMEOUT)
        .expect_err("an unidentifiable peer");
    assert!(
        matches!(
            refused,
            IpcError::PeerRejected(PeerRejection::Credentials(_))
        ),
        "fails closed: {refused:?}"
    );
}

fn an_idle_read_deadline_is_retryable_and_leaves_the_stream_aligned() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = socket_dir(&root);
    let (_server, mut host, mut client) = pair(&dir);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    // Nothing of a frame arrived: the wait may end and be tried again, as often as it likes.
    for _ in 0..3 {
        let limit = ipc::ReadLimit::new(Instant::now() + Duration::from_millis(30), Some(&cancel));
        assert!(
            matches!(host.recv_limited(limit), Err(IpcError::TimedOut)),
            "an idle deadline"
        );
    }
    cancel.store(true, std::sync::atomic::Ordering::Release);
    let limit = ipc::ReadLimit::new(Instant::now() + TIMEOUT, Some(&cancel));
    assert!(
        matches!(host.recv_limited(limit), Err(IpcError::Cancelled)),
        "an idle cancel"
    );
    assert!(!host.is_poisoned(), "an idle wait never poisons");
    client.send(b"{\"after\":1}", None).expect("send");
    let limit = ipc::ReadLimit::new(Instant::now() + TIMEOUT, None);
    let received = host.recv_limited(limit).expect("the next frame, whole");
    assert_eq!(received.payload, b"{\"after\":1}", "aligned on the frame");
}

fn a_read_cut_mid_frame_poisons_the_connection_and_every_clone() {
    let root = tempfile::tempdir().expect("tempdir");
    // Each way a read can end after part of a frame came in.
    for case in [
        "timed_out_in_payload",
        "timed_out_in_header",
        "cancelled",
        "truncated_payload",
        "truncated_header",
        "over_the_size_limit",
    ] {
        let dir = root.path().join(case);
        let (_server, mut host, client) = pair(&dir);
        let mut clone = host.try_clone().expect("clone");
        let mut bytes = header(16, 0);
        match case {
            "timed_out_in_header" | "truncated_header" => bytes.truncate(3),
            "over_the_size_limit" => {
                bytes = header(u32::MAX, 0);
            }
            _ => bytes.extend(b"{\"cut\""),
        }
        ipc::send_raw_for_tests(&client, &bytes, &[]).expect("part of a frame");
        if case.starts_with("truncated") {
            client.shutdown();
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            if case == "cancelled" {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(60));
                    cancel.store(true, std::sync::atomic::Ordering::Release);
                });
            }
            let wait = if case.starts_with("timed_out") {
                Duration::from_millis(60)
            } else {
                TIMEOUT
            };
            host.recv_limited(ipc::ReadLimit::new(Instant::now() + wait, Some(&cancel)))
        });
        // The read's own error comes back.
        match case {
            "timed_out_in_payload" | "timed_out_in_header" => {
                assert!(
                    matches!(result, Err(IpcError::TimedOut)),
                    "{case}: {result:?}"
                );
            }
            "cancelled" => {
                assert!(
                    matches!(result, Err(IpcError::Cancelled)),
                    "{case}: {result:?}"
                );
            }
            _ => assert!(
                matches!(result, Err(IpcError::Malformed(_))),
                "{case}: {result:?}"
            ),
        }
        assert!(host.is_poisoned() && clone.is_poisoned(), "{case}");
        // Never resumed: every later call on any handle refuses.
        let limit = ipc::ReadLimit::new(Instant::now() + TIMEOUT, None);
        assert!(
            matches!(host.recv_limited(limit), Err(IpcError::Poisoned)),
            "{case}"
        );
        assert!(matches!(clone.recv(), Err(IpcError::Poisoned)), "{case}");
        assert!(
            matches!(clone.send(b"{}", None), Err(IpcError::Poisoned)),
            "{case}"
        );
        // The stream was shut down: the peer sees it end.
        let mut client = client;
        assert!(
            matches!(client.recv(), Err(IpcError::Disconnected)),
            "{case}: the peer sees the end"
        );
    }
}
