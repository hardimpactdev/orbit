use super::*;
use crate::{config::Paths, watch::tests::replace_atomically};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex},
    sync::mpsc,
};

const ID: u64 = 7;

fn instance() -> (watch::Sender<Snapshot>, watch::Receiver<Snapshot>) {
    let home = tempfile::tempdir().unwrap();
    let mut snapshot = Snapshot::load(&Paths::under(home.path()));
    snapshot.instance = Ok(ID);
    watch::channel(snapshot)
}

fn host(
    snapshot: watch::Receiver<Snapshot>,
    status: watch::Receiver<Status>,
) -> mpsc::UnboundedReceiver<DuplexStream> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(run(snapshot, status, async move || {
        let (guest, host) = duplex(1024);
        tx.send(host).unwrap();
        Ok(guest)
    }));
    rx
}

fn status(ip: Option<Ipv4Addr>, remote_control_ready: bool) -> Message {
    Message::Status {
        ip,
        remote_control_ready,
    }
}

async fn opening(stream: &mut DuplexStream, instance_id: u64, expected: Message) {
    assert_eq!(
        vm_link::read(stream).await.unwrap(),
        Message::Hello {
            instance_id,
            version: VERSION
        }
    );
    assert_eq!(vm_link::read(stream).await.unwrap(), expected);
}

#[tokio::test(start_paused = true)]
async fn sends_only_changes_and_keeps_partial_host_frames_across_updates() {
    let (_files, snapshot) = instance();
    let (tx, rx) = watch::channel(Status::default());
    let mut sockets = host(snapshot, rx);
    let mut stream = sockets.recv().await.unwrap();
    opening(&mut stream, ID, status(None, false)).await;
    let ping = vm_link::encode(&Message::Ping);
    stream.write_all(&ping[..2]).await.unwrap();
    tokio::task::yield_now().await;
    for (ip, ready) in [
        (Some(Ipv4Addr::new(192, 168, 64, 5)), false),
        (Some(Ipv4Addr::new(192, 168, 64, 6)), false),
        (None, false),
        (None, true),
        (None, false),
    ] {
        tx.send_replace(Status { ip, ready });
        assert_eq!(vm_link::read(&mut stream).await.unwrap(), status(ip, ready));
        tx.send_replace(Status { ip, ready });
        tokio::task::yield_now().await;
    }
    stream.write_all(&ping[2..]).await.unwrap();
    assert_eq!(vm_link::read(&mut stream).await.unwrap(), Message::Pong);
}

#[tokio::test(start_paused = true)]
async fn pings_every_five_seconds_and_only_pong_extends_the_deadline() {
    let (_files, snapshot) = instance();
    let (_tx, rx) = watch::channel(Status::default());
    let mut sockets = host(snapshot, rx);
    let mut stream = sockets.recv().await.unwrap();
    opening(&mut stream, ID, status(None, false)).await;
    let start = Instant::now();
    for seconds in [5, 10, 15] {
        assert_eq!(vm_link::read(&mut stream).await.unwrap(), Message::Ping);
        assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        if seconds == 5 {
            vm_link::write(&mut stream, &Message::Pong).await.unwrap();
        } else {
            vm_link::write(&mut stream, &Message::Ping).await.unwrap();
            assert_eq!(vm_link::read(&mut stream).await.unwrap(), Message::Pong);
        }
    }
    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(start.elapsed(), Duration::from_secs(20));
}

#[tokio::test(start_paused = true)]
async fn reconnects_with_capped_backoff_and_resends_current_state() {
    let (_files, snapshot) = instance();
    let (tx, rx) = watch::channel(Status::default());
    let mut sockets = host(snapshot, rx);
    let mut stream = sockets.recv().await.unwrap();
    opening(&mut stream, ID, status(None, false)).await;
    for (i, delay) in [1, 2, 5, 10, 10, 1].into_iter().enumerate() {
        let disconnected = Instant::now();
        drop(stream);
        let ready = i % 2 == 0;
        tx.send_modify(|s| s.ready = ready);
        stream = sockets.recv().await.unwrap();
        assert_eq!(disconnected.elapsed(), Duration::from_secs(delay));
        opening(&mut stream, ID, status(None, ready)).await;
        if i == 4 {
            vm_link::write(&mut stream, &Message::Pong).await.unwrap();
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn waits_for_instance_file_and_closes_on_removal_or_replacement() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    let (snapshot, _guard) = crate::watch::spawn(paths.clone()).unwrap();
    let (_tx, rx) = watch::channel(Status::default());
    let mut sockets = host(snapshot, rx);
    tokio::task::yield_now().await;
    assert!(sockets.is_empty());
    time::timeout(Duration::from_secs(10), async {
        replace_atomically(&paths.instance, br#"{"instance_id":7}"#);
        let mut first = sockets.recv().await.unwrap();
        opening(&mut first, ID, status(None, false)).await;
        replace_atomically(&paths.instance, br#"{"instance_id":8}"#);
        assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
        let mut second = sockets.recv().await.unwrap();
        opening(&mut second, 8, status(None, false)).await;
        std::fs::remove_file(paths.instance).unwrap();
        assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
        assert!(sockets.is_empty());
    })
    .await
    .expect("file events should reach the link");
}

#[tokio::test]
async fn helper_socket_events_change_readiness_and_a_stale_socket_is_not_ready() {
    use tokio::net::UnixListener;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    std::fs::create_dir_all(paths.default_socket.parent().unwrap()).unwrap();
    drop(UnixListener::bind(&paths.default_socket).unwrap());
    std::fs::write(&paths.screen, r#"{"enabled":true}"#).unwrap();
    let (files, snapshot) = watch::channel(Snapshot::load(&paths));
    let hub = crate::hub::Hub::new(snapshot.clone());
    let mut helper = readiness::Helper::new(hub.clone(), snapshot);
    let (status, mut rx) = watch::channel(Status::default());
    helper.refresh(&status).await;
    assert!(!rx.borrow_and_update().ready);
    tokio::spawn(helper.follow(status));

    time::timeout(Duration::from_secs(10), async {
        std::fs::remove_file(&paths.default_socket).unwrap();
        let listener = UnixListener::bind(&paths.default_socket).unwrap();
        drop(rx.wait_for(|s| s.ready).await.unwrap());
        let (mut probe, _) = listener.accept().await.unwrap();
        assert_eq!(probe.read(&mut [0]).await.unwrap(), 0);

        // A live viewer remains attached while the configured socket changes.
        let _viewer = hub.join(&paths.default_socket).await.unwrap();
        let (_peer, _) = listener.accept().await.unwrap();
        files.send_modify(|s| {
            s.screen = Ok(crate::config::ScreenConfig {
                enabled: true,
                socket_path: Some(home.path().join("missing.sock")),
            });
        });
        drop(rx.wait_for(|s| !s.ready).await.unwrap());
        assert!(hub.linked());
        files.send_modify(|s| s.screen.as_mut().unwrap().socket_path = None);
        drop(rx.wait_for(|s| s.ready).await.unwrap());
        drop(listener);
        std::fs::remove_file(paths.default_socket).unwrap();
        drop(rx.wait_for(|s| !s.ready).await.unwrap());
    })
    .await
    .expect("socket events should update readiness");
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "set ORBIT_TEST_PRIMARY_IPV4 to the Mac guest’s current primary IPv4 address"]
async fn macos_reads_the_guests_primary_ipv4() {
    let expected = std::env::var("ORBIT_TEST_PRIMARY_IPV4").unwrap();
    let (tx, status) = watch::channel(Status::default());
    let _network = macos::watch_ipv4(tx)
        .await
        .expect("subscribe to network changes");
    assert_eq!(status.borrow().ip, Some(expected.parse().unwrap()));
}
