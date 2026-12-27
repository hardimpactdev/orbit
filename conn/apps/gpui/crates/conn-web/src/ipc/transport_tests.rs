//! Limited reads and the independent shutdown handle, on real sockets in this process.

use super::*;
use std::sync::Arc;

const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";

/// A connected pair: (server side, client side).
fn pair(root: &Path) -> (IpcServer, Connection, Connection) {
    let dir = root.join("ns");
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let client = connect(&dir, &PeerRequirement::SameUser).expect("connect");
    let accepted = server.accept().expect("accept");
    (server, accepted, client)
}

/// A header announcing 100 payload bytes, then 10 of them, then nothing.
fn send_partial_frame(client: &Connection) {
    let mut bytes = vec![100, 0, 0, 0, 0, 0, 0, 0];
    bytes.extend_from_slice(&[7; 10]);
    send_raw_for_tests(client, &bytes, &[]).expect("partial");
}

#[test]
fn a_partial_frame_stall_times_out_at_the_absolute_deadline() {
    let root = tempfile::tempdir().expect("tempdir");
    let (_server, mut accepted, client) = pair(root.path());
    send_partial_frame(&client);
    let started = Instant::now();
    let limit = ReadLimit::new(started + Duration::from_millis(300), None);
    let err = accepted.recv_limited(limit).err();
    let took = started.elapsed();
    assert!(matches!(err, Some(IpcError::TimedOut)), "{err:?}");
    assert!(took >= Duration::from_millis(290), "{took:?}");
    assert!(took < Duration::from_millis(900), "{took:?}");
    // Trickling bytes cannot extend it either.
    let (_server2, mut accepted, client) = pair(&root.path().join("b"));
    let trickle = std::thread::spawn(move || {
        send_raw_for_tests(&client, &[200, 0, 0, 0, 0, 0, 0, 0], &[]).expect("header");
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(25));
            if send_raw_for_tests(&client, &[1], &[]).is_err() {
                break;
            }
        }
        client
    });
    let started = Instant::now();
    let limit = ReadLimit::new(started + Duration::from_millis(300), None);
    assert!(matches!(
        accepted.recv_limited(limit),
        Err(IpcError::TimedOut)
    ));
    assert!(started.elapsed() < Duration::from_millis(900));
    drop(trickle.join());
}

#[test]
fn a_cancel_ends_a_limited_read_within_a_slice() {
    let root = tempfile::tempdir().expect("tempdir");
    let (_server, mut accepted, client) = pair(root.path());
    send_partial_frame(&client);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let limit = ReadLimit::new(started + Duration::from_secs(30), Some(&cancel));
    assert!(matches!(
        accepted.recv_limited(limit),
        Err(IpcError::Cancelled)
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
    setter.join().expect("setter");
}

#[test]
fn a_limited_handshake_with_a_silent_peer_times_out() {
    let root = tempfile::tempdir().expect("tempdir");
    let (_server, _accepted, mut client) = pair(root.path());
    let started = Instant::now();
    let limit = ReadLimit::new(started + Duration::from_millis(250), None);
    assert!(matches!(
        client.handshake_limited(&Hello::new(ARCHIVE, "dev"), limit),
        Err(IpcError::TimedOut)
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_whole_frame_within_the_limit_reads_as_usual() {
    let root = tempfile::tempdir().expect("tempdir");
    let (_server, mut accepted, mut client) = pair(root.path());
    client.send(b"hello", None).expect("send");
    let limit = ReadLimit::new(Instant::now() + Duration::from_secs(5), None);
    let received = accepted.recv_limited(limit).expect("recv");
    assert_eq!(received.payload, b"hello");
}

#[test]
fn the_shutdown_handle_closes_a_connection_blocked_writing() {
    let root = tempfile::tempdir().expect("tempdir");
    let (_server, _accepted, client) = pair(root.path());
    let handle = client.shutdown_handle().expect("handle");
    let writer = std::thread::spawn(move || {
        let mut client = client;
        let payload = vec![0u8; 512 * 1024];
        loop {
            if let Err(err) = client.send(&payload, None) {
                return err;
            }
        }
    });
    // The peer never reads: the writer blocks once the buffers fill.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!writer.is_finished(), "the writer is blocked");
    let started = Instant::now();
    handle.shutdown();
    let err = writer.join().expect("writer");
    assert!(matches!(err, IpcError::Disconnected), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn the_lock_holder_writes_its_pid_and_probes_read_it() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    assert!(!host_lock_is_held(&dir).expect("absent dir"), "nothing yet");
    assert_eq!(host_lock_holder_pid(&dir).expect("absent dir"), None);
    let lock = HostLock::acquire(&dir).expect("acquire");
    assert!(host_lock_is_held(&dir).expect("probe"), "held");
    assert_eq!(
        host_lock_holder_pid(&dir).expect("pid"),
        Some(std::process::id()),
        "the holder's pid"
    );
    assert!(
        matches!(HostLock::acquire(&dir), Err(IpcError::AlreadyRunning)),
        "a second holder is refused"
    );
    crate::spawn::drop_lock(lock);
    assert!(!host_lock_is_held(&dir).expect("probe"), "released");
    assert_eq!(host_lock_holder_pid(&dir).expect("pid"), None, "nobody");
    // A stale pid left in the file says nothing once the lock is free.
    assert!(
        fs::read_to_string(dir.join(LOCK_FILE))
            .expect("read")
            .ends_with('\n'),
        "a complete record"
    );
}

#[test]
fn a_partial_or_empty_pid_record_is_transient_contention() {
    assert_eq!(parse_lock_pid(b"123\n"), Some(123), "complete");
    assert_eq!(parse_lock_pid(b""), None, "empty");
    assert_eq!(parse_lock_pid(b"12"), None, "no newline yet");
    assert_eq!(parse_lock_pid(b"\n"), None, "no digits");
    assert_eq!(parse_lock_pid(b"0\n"), None, "no pid zero");
    assert_eq!(parse_lock_pid(b"12 3\n"), None, "junk");
    assert_eq!(parse_lock_pid(&[b'9'; 40]), None, "overlong");

    // Held, with nothing written yet: held, but no pid.
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    ensure_private_dir(&dir).expect("dir");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(LOCK_FILE))
        .expect("create");
    file.try_lock().expect("lock");
    assert!(host_lock_is_held(&dir).expect("probe"), "held");
    assert_eq!(
        host_lock_holder_pid(&dir).expect("probe"),
        None,
        "transient"
    );
}

#[test]
fn a_hard_linked_fifo_or_symlinked_lock_file_is_refused_without_blocking() {
    let root = tempfile::tempdir().expect("tempdir");
    let refused = |dir: &Path| {
        let started = Instant::now();
        assert!(
            matches!(host_lock_is_held(dir), Err(IpcError::InsecureDirectory(_))),
            "probe refused"
        );
        assert!(
            matches!(
                host_lock_holder_pid(dir),
                Err(IpcError::InsecureDirectory(_))
            ),
            "pid probe refused"
        );
        assert!(
            matches!(HostLock::acquire(dir), Err(IpcError::InsecureDirectory(_))),
            "acquire refused"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "nothing blocked"
        );
    };

    let hard = root.path().join("hard");
    ensure_private_dir(&hard).expect("dir");
    fs::write(root.path().join("elsewhere"), b"").expect("file");
    fs::hard_link(root.path().join("elsewhere"), hard.join(LOCK_FILE)).expect("link");
    refused(&hard);

    let fifo = root.path().join("fifo");
    ensure_private_dir(&fifo).expect("dir");
    // `mkfifo(2)`, not the tool: a forked child would hold other tests' lock files for a moment.
    let path =
        std::ffi::CString::new(fifo.join(LOCK_FILE).as_os_str().as_encoded_bytes()).expect("path");
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");
    refused(&fifo);

    let link = root.path().join("link");
    ensure_private_dir(&link).expect("dir");
    std::os::unix::fs::symlink(root.path().join("elsewhere"), link.join(LOCK_FILE))
        .expect("symlink");
    refused(&link);
}

#[test]
fn raw_frames_round_trip_and_refuse_descriptors() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let mut client = connect(&dir, &PeerRequirement::SameUser).expect("connect");
    let mut accepted = server.accept_raw().expect("accept");
    let deadline = Instant::now() + Duration::from_secs(5);
    client
        .send_raw_frame_until(b"\x00\xffraw", Some(deadline))
        .expect("send");
    let limit = ReadLimit::new(deadline, None);
    assert_eq!(
        accepted.recv_raw_frame_limited(limit).expect("recv"),
        b"\x00\xffraw",
        "the bytes as sent"
    );
    let file = tempfile::tempfile().expect("file");
    client.send(b"x", Some(file.as_fd())).expect("send fd");
    assert!(
        matches!(
            accepted.recv_raw_frame_limited(limit),
            Err(IpcError::Malformed(_))
        ),
        "a descriptor is refused"
    );
    let too_big = vec![0u8; MAX_MESSAGE_BYTES + 1];
    assert!(
        matches!(
            client.send_raw_frame_until(&too_big, Some(deadline)),
            Err(IpcError::Codec(_))
        ),
        "over the frame limit"
    );
}

#[test]
fn the_running_cdhash_comes_from_the_kernel_and_matches_the_signed_binary() {
    let root = tempfile::tempdir().expect("tempdir");
    let (_server, accepted, client) = pair(root.path());
    let exe = std::env::current_exe().expect("exe");
    let on_disk = RunningCode::Cdhash(
        super::auth::executable_cdhash(&exe)
            .expect("the test binary is signed (at least by the linker)"),
    );
    assert_eq!(
        accepted.peer_running_code(),
        on_disk,
        "the client's, from the kernel"
    );
    assert_eq!(
        client.peer_running_code(),
        on_disk,
        "the server's, from the kernel"
    );

    // The peer closes its end and runs on: the socket gives no token now, the kept one does.
    assert!(!client.peer_closed(), "still open");
    crate::spawn::drop_lock(accepted);
    assert!(client.peer_closed(), "closed");
    assert!(super::auth::peer_audit_token(client.stream.as_fd()).is_err());
    assert_eq!(client.peer_running_code(), on_disk, "after the close");
}

#[test]
fn a_peer_that_closed_before_it_was_identified_has_no_credentials() {
    let (ours, theirs) = UnixStream::pair().expect("pair");
    drop(theirs);
    let result = Connection::authenticated(ours, &PeerRequirement::SameUser);
    assert!(
        matches!(
            result,
            Err(IpcError::PeerRejected(auth::PeerRejection::Credentials(_)))
        ),
        "{result:?}"
    );
}
