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
