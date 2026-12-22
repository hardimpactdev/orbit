use std::convert::Infallible;
use std::time::Duration;

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, Response};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::*;

/// A listener that yields what the test sends it, then waits forever.
struct Scripted(mpsc::UnboundedReceiver<io::Result<(DuplexStream, &'static str)>>);

impl Accept for Scripted {
    type Stream = DuplexStream;
    type Addr = &'static str;

    async fn accept(&mut self) -> io::Result<(Self::Stream, Self::Addr)> {
        match self.0.recv().await {
            Some(next) => next,
            None => std::future::pending().await,
        }
    }
}

type Script = mpsc::UnboundedSender<io::Result<(DuplexStream, &'static str)>>;

fn ok_service(
    peer: &'static str,
) -> impl HttpService<Incoming, ResBody = Full<Bytes>, Future: Send> + Send + 'static {
    hyper::service::service_fn(move |_: Request<Incoming>| async move {
        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(peer))))
    })
}

/// Serves `limits` on a scripted listener; admits every peer except `"refused"`.
fn scripted(limits: Limits) -> (Script, tokio::task::JoinHandle<io::Result<()>>) {
    let (script, accepts) = mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        Scripted(accepts),
        limits,
        |_: &DuplexStream, peer: &&'static str| (*peer != "refused").then_some(*peer),
        ok_service,
        std::future::pending(),
    ));
    (script, server)
}

fn connect(script: &Script, peer: &'static str) -> DuplexStream {
    let (client, server) = tokio::io::duplex(4096);
    script.send(Ok((server, peer))).unwrap();
    client
}

const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n";

async fn answer<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) -> String {
    stream.write_all(REQUEST).await.unwrap();
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out).await;
    String::from_utf8_lossy(&out).into_owned()
}

fn os_error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

#[test]
fn accept_errors_are_classified() {
    for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
        assert_eq!(AcceptFailure::of(&os_error(code)), AcceptFailure::Backoff);
    }
    for code in [
        libc::ECONNABORTED,
        libc::ECONNRESET,
        libc::EAGAIN,
        libc::EINTR,
        libc::EPROTO,
    ] {
        assert_eq!(AcceptFailure::of(&os_error(code)), AcceptFailure::Retry);
    }
    for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
        assert_eq!(AcceptFailure::of(&os_error(code)), AcceptFailure::Fatal);
    }
    let aborted = io::Error::from(io::ErrorKind::ConnectionAborted);
    assert_eq!(AcceptFailure::of(&aborted), AcceptFailure::Retry);
    assert_eq!(
        AcceptFailure::of(&io::Error::other("unknown")),
        AcceptFailure::Backoff
    );
}

#[test]
fn backoff_doubles_to_its_cap_and_resets() {
    let mut backoff = AcceptBackoff::default();
    let waits: Vec<_> = (0..10).map(|_| backoff.next_wait()).collect();
    assert_eq!(waits[0], MIN_ACCEPT_BACKOFF);
    assert_eq!(waits[1], MIN_ACCEPT_BACKOFF * 2);
    assert!(waits.windows(2).all(|pair| pair[0] <= pair[1]));
    assert_eq!(*waits.last().unwrap(), MAX_ACCEPT_BACKOFF);
    backoff.reset();
    assert_eq!(backoff.next_wait(), MIN_ACCEPT_BACKOFF);
}

#[tokio::test(start_paused = true)]
async fn transient_accept_errors_back_off_and_the_loop_keeps_serving() {
    let (script, server) = scripted(Limits::new(4, Duration::from_secs(5)));
    for code in [
        libc::EMFILE,
        libc::ECONNABORTED,
        libc::ENFILE,
        libc::ECONNRESET,
        libc::EAGAIN,
    ] {
        script.send(Err(os_error(code))).unwrap();
    }
    let started = tokio::time::Instant::now();
    let client = connect(&script, "after-errors");
    let response = answer(client).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("after-errors"), "{response}");
    // EMFILE then ENFILE waited the first two backoffs; the connection errors did not wait.
    assert!(started.elapsed() >= MIN_ACCEPT_BACKOFF * 3);
    assert!(!server.is_finished());
}

#[tokio::test]
async fn a_fatal_accept_error_ends_the_loop() {
    let (script, server) = scripted(Limits::new(4, Duration::from_secs(5)));
    script.send(Err(os_error(libc::EBADF))).unwrap();
    let error = server.await.unwrap().unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBADF));
}

#[tokio::test]
async fn the_slot_cap_bounds_connections_and_refused_peers_never_wait_for_one() {
    let (script, _server) = scripted(Limits::new(2, Duration::from_secs(60)));
    // Two admitted peers that never send a request take both slots.
    let first = connect(&script, "first");
    let second = connect(&script, "second");
    // A refused peer is closed at once although every slot is taken.
    let mut refused = connect(&script, "refused");
    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(2), refused.read(&mut buf)).await;
    assert!(
        matches!(closed, Ok(Ok(0) | Err(_))),
        "refused peer: {closed:?}"
    );
    // A third admitted peer waits for a slot.
    let third = tokio::spawn(answer(connect(&script, "third")));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!third.is_finished(), "a third connection was served");
    // Once one slot frees, the waiting peer is served.
    drop(first);
    let response = tokio::time::timeout(Duration::from_secs(5), third)
        .await
        .unwrap()
        .unwrap();
    assert!(response.ends_with("third"), "{response}");
    drop(second);
}

/// Serves `limits` on loopback TCP, with a service that answers after `delay`.
async fn tcp(limits: Limits, delay: Duration) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(serve(
        listener,
        limits,
        |_: &TcpStream, _: &std::net::SocketAddr| Some(()),
        move |()| {
            hyper::service::service_fn(move |_: Request<Incoming>| async move {
                tokio::time::sleep(delay).await;
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
            })
        },
        std::future::pending(),
    ));
    address
}

#[tokio::test]
async fn header_read_timeout_closes_a_slowloris_connection() {
    let address = tcp(Limits::new(4, Duration::from_millis(300)), Duration::ZERO).await;
    let mut slow = TcpStream::connect(address).await.unwrap();
    slow.write_all(b"GET / HTTP/1.1\r\nHost: test\r\nX-Slow: ")
        .await
        .unwrap();
    let mut out = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(5), slow.read_to_end(&mut out)).await;
    assert!(closed.is_ok(), "the slow connection stayed open");
    assert!(
        !String::from_utf8_lossy(&out).contains("200 OK"),
        "a request without complete headers was served"
    );
    // A prompt client is still served.
    let response = answer(TcpStream::connect(address).await.unwrap()).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

#[tokio::test]
async fn connection_timeout_closes_a_connection_that_runs_too_long() {
    let address = tcp(
        Limits::new(4, Duration::from_secs(5)).connection_timeout(Duration::from_millis(300)),
        Duration::from_secs(30),
    )
    .await;
    let closed = tokio::time::timeout(
        Duration::from_secs(5),
        answer(TcpStream::connect(address).await.unwrap()),
    )
    .await;
    let response = closed.expect("the connection outlived its total timeout");
    assert!(!response.contains("200 OK"), "{response}");
}

#[tokio::test]
async fn without_keep_alive_each_connection_carries_one_request() {
    let address = tcp(
        Limits::new(4, Duration::from_secs(5)).one_request_per_connection(),
        Duration::ZERO,
    )
    .await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out))
        .await
        .expect("the server kept the connection open")
        .unwrap();
    let response = String::from_utf8_lossy(&out);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.to_ascii_lowercase().contains("connection: close"),
        "{response}"
    );
}

#[tokio::test]
async fn shutdown_ends_the_loop() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(
        listener,
        Limits::new(1, Duration::from_secs(5)),
        |_: &TcpStream, _: &std::net::SocketAddr| Some("peer"),
        ok_service,
        async {
            let _ = stopped.await;
        },
    ));
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_upgraded_connect_tunnel_holds_its_slot_until_it_closes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    let limits = Limits::new(1, Duration::from_secs(5)).with_upgrades();
    tokio::spawn(serve_with_slot(
        listener,
        limits,
        |_: &TcpStream, _: &std::net::SocketAddr| Some(()),
        |(), slot: Slot| {
            hyper::service::service_fn(move |req: Request<Incoming>| {
                let slot = slot.clone();
                async move {
                    if req.method() == hyper::Method::CONNECT {
                        let upgrade = hyper::upgrade::on(req);
                        tokio::spawn(async move {
                            let _slot = slot;
                            if let Ok(upgraded) = upgrade.await {
                                let mut io = TokioIo::new(upgraded);
                                let mut buf = [0_u8; 4];
                                if io.read_exact(&mut buf).await.is_ok() {
                                    let _ = io.write_all(b"pong").await;
                                    // Hold the tunnel open until the client closes it.
                                    let mut drain = [0_u8; 16];
                                    while let Ok(n) = io.read(&mut drain).await {
                                        if n == 0 {
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                        return Ok::<_, Infallible>(Response::new(Full::new(Bytes::new())));
                    }
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                }
            })
        },
        std::future::pending(),
    ));

    // Open a CONNECT tunnel on the single available slot and confirm the upgrade is active.
    let mut tunnel = TcpStream::connect(address).await.expect("connect tunnel");
    tunnel
        .write_all(b"CONNECT target:443 HTTP/1.1\r\nHost: target:443\r\n\r\n")
        .await
        .expect("write CONNECT");
    let mut headers = Vec::new();
    let mut byte = [0_u8; 1];
    while !headers.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), tunnel.read(&mut byte))
            .await
            .expect("CONNECT response timed out")
            .expect("read CONNECT response");
        assert_ne!(n, 0, "unexpected EOF before CONNECT headers finished");
        headers.push(byte[0]);
    }
    let header_text = String::from_utf8_lossy(&headers);
    assert!(header_text.starts_with("HTTP/1.1 200"), "{header_text}");

    // Round-trip bytes through the upgraded tunnel so hyper's HTTP/1 phase is definitely complete.
    tunnel.write_all(b"ping").await.expect("write ping");
    let mut reply = [0_u8; 4];
    tokio::time::timeout(Duration::from_secs(5), tunnel.read_exact(&mut reply))
        .await
        .expect("pong timed out")
        .expect("read pong");
    assert_eq!(&reply, b"pong");

    // While the upgraded tunnel stays open, a second client must wait for the single slot.
    let waiting = tokio::spawn(answer(
        TcpStream::connect(address).await.expect("connect second"),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !waiting.is_finished(),
        "second client was served while an upgraded CONNECT tunnel still held the only slot"
    );

    // Closing the tunnel frees the slot and lets the waiting client proceed.
    drop(tunnel);
    let response = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("waiting client timed out after tunnel closed")
        .expect("waiting task panicked");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"), "{response}");
}

#[tokio::test]
async fn proxy_merge_drains_an_accepted_socket_waiting_for_a_slot() {
    let (script, accepts) = mpsc::unbounded_channel();
    let (accepted, mut observed) = mpsc::unbounded_channel();
    let (retire, shutdown) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(
        Scripted(accepts),
        Limits::new(1, Duration::from_secs(60)).drain_on_replacement(),
        move |_: &DuplexStream, peer: &&'static str| {
            accepted.send(*peer).unwrap();
            Some(*peer)
        },
        ok_service,
        async { shutdown.await.unwrap() },
    ));
    let first = connect(&script, "first");
    let waiting = connect(&script, "waiting");
    assert_eq!(observed.recv().await, Some("first"));
    assert_eq!(observed.recv().await, Some("waiting"));
    retire.send(()).unwrap();
    assert!(answer(first).await.ends_with("first"));
    assert!(answer(waiting).await.ends_with("waiting"));
    server.await.unwrap().unwrap();
}
