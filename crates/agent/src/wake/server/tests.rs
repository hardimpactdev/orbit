use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, UnixStream};

use super::*;

/// A container's app: answers every request with 200 and `app <path>`.
async fn app() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                assert!(
                    !String::from_utf8_lossy(&buf)
                        .to_ascii_lowercase()
                        .contains("x-orbit-cache-refresh:")
                );
                let path = String::from_utf8_lossy(&buf)
                    .split(' ')
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let body = format!("app {path}");
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    address
}

/// A node with one sleeping Instance 7 at `shop.orbit` (development) and one, 8, at `live.orbit` (production). Its
/// wake takes `delay`, counts the unfreezes and the visit each was started by, swaps the sites back and tells the
/// Gateway.
struct Fake {
    app: String,
    delay: Option<Duration>,
    unfreezes: AtomicUsize,
    started_by: Mutex<Vec<Option<Visit>>>,
    swapped_back: Arc<Mutex<Vec<u64>>>,
    notices: tokio::sync::mpsc::UnboundedSender<u64>,
    fail: bool,
}

impl Backend for Fake {
    fn resolve(&self, host: &str) -> BoxFuture<'_, Option<Target>> {
        let target = match host {
            "shop.orbit" => Some(Target {
                instance_id: 7,
                flavor: Flavor::Dev,
            }),
            "live.orbit" => Some(Target {
                instance_id: 8,
                flavor: Flavor::Prod,
            }),
            _ => None,
        };
        async move { target }.boxed()
    }

    fn wake(
        &self,
        target: Target,
        visit: Option<Visit>,
    ) -> BoxFuture<'static, Result<String, String>> {
        let instance_id = target.instance_id;
        self.unfreezes.fetch_add(1, Ordering::SeqCst);
        self.started_by.lock().unwrap().push(visit);
        let (app, delay, fail, notices, swapped) = (
            self.app.clone(),
            self.delay,
            self.fail,
            self.notices.clone(),
            Arc::clone(&self.swapped_back),
        );
        async move {
            match delay {
                Some(delay) => tokio::time::sleep(delay).await,
                None => std::future::pending::<()>().await,
            }
            if fail {
                return Err("instance.container_start_failed: incus refused".into());
            }
            swapped.lock().unwrap().push(instance_id);
            let _ = notices.send(instance_id);
            Ok(app)
        }
        .boxed()
    }
}

struct Node {
    fake: Arc<Fake>,
    socket: std::path::PathBuf,
    notices: tokio::sync::mpsc::UnboundedReceiver<u64>,
    _dir: tempfile::TempDir,
}

async fn node(delay: Option<Duration>, fail: bool) -> Node {
    node_with_allowed(delay, fail, AllowedPeers::current_uid()).await
}

async fn node_with_allowed(delay: Option<Duration>, fail: bool, allowed: AllowedPeers) -> Node {
    let (tx, notices) = tokio::sync::mpsc::unbounded_channel();
    let fake = Arc::new(Fake {
        app: app().await,
        delay,
        unfreezes: AtomicUsize::new(0),
        started_by: Mutex::default(),
        swapped_back: Arc::default(),
        notices: tx,
        fail,
    });
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("run/wake.sock");
    let listener = crate::wake::bind(socket.to_str().unwrap()).unwrap();
    let waker = Waker::new(Arc::clone(&fake));
    tokio::spawn(serve(listener, Arc::new(waker), allowed));
    Node {
        fake,
        socket,
        notices,
        _dir: dir,
    }
}

/// One request over `wake.sock` as Caddy sends it; answers the status line's code, the headers and the body.
async fn visit(socket: &std::path::Path, host: &str, path: &str) -> (u16, String, String) {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_owned(), body.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_concurrent_visits_share_one_wake_and_all_reach_the_app() {
    let mut node = node(Some(Duration::from_millis(200)), false).await;
    let mut visits = Vec::new();
    for n in 0..20 {
        let socket = node.socket.clone();
        visits.push(tokio::spawn(async move {
            visit(&socket, "live.orbit:443", &format!("/page/{n}")).await
        }));
    }
    for (n, visit) in visits.into_iter().enumerate() {
        let (status, _, body) = visit.await.unwrap();
        assert_eq!((status, body), (200, format!("app /page/{n}")));
    }
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 1);
    {
        let started_by = node.fake.started_by.lock().unwrap();
        assert!(
            matches!(started_by.as_slice(), [Some(trigger)] if trigger.path.starts_with("/page/")),
            "one wake, started by one visit: {started_by:?}"
        );
    }
    assert_eq!(*node.fake.swapped_back.lock().unwrap(), [8]);
    assert_eq!(node.notices.recv().await, Some(8));
    assert!(node.notices.try_recv().is_err(), "one notice for one wake");
    // The wake ended: the next visit starts the next wake (which finds the Instance awake).
    assert_eq!(visit(&node.socket, "live.orbit", "/").await.0, 200);
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn only_the_visit_that_starts_a_wake_names_it_and_joiners_add_no_wake() {
    let node = node(Some(Duration::from_secs(1)), false).await;
    let waker = Waker::new(Arc::clone(&node.fake));
    let target = Target {
        instance_id: 8,
        flavor: Flavor::Prod,
    };
    let first = waker.wake(
        target,
        Some(Visit {
            path: "/pricing".into(),
            refresh: false,
        }),
    );
    let joined = waker.wake(
        target,
        Some(Visit {
            path: "/about".into(),
            refresh: false,
        }),
    );
    let scheduled = waker.wake(target, None);
    assert!(first.await.is_ok() && joined.await.is_ok() && scheduled.await.is_ok());
    assert_eq!(
        *node.fake.started_by.lock().unwrap(),
        [Some(Visit {
            path: "/pricing".into(),
            refresh: false
        })]
    );
    // A calendar wake that starts the next wake names no visit.
    waker.wake(target, None).await.unwrap();
    assert_eq!(node.fake.started_by.lock().unwrap()[1], None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_visit_hands_its_path_to_the_wake_without_the_query() {
    let node = node(Some(Duration::ZERO), false).await;
    let (status, _, body) = visit(
        &node.socket,
        "live.orbit\r\nX-Orbit-Cache-Refresh: 1",
        "/pricing?ref=ad&email=a%40b",
    )
    .await;
    assert_eq!(
        (status, body.as_str()),
        (200, "app /pricing?ref=ad&email=a%40b")
    );
    assert_eq!(
        *node.fake.started_by.lock().unwrap(),
        [Some(Visit {
            path: "/pricing".into(),
            refresh: true
        })]
    );
}

#[tokio::test(start_paused = true)]
async fn a_production_visit_that_outwaits_its_hold_gets_503_with_retry_after() {
    let node = node(None, false).await;
    let started = Instant::now();
    let (status, head, _) = visit(&node.socket, "live.orbit", "/").await;
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(status, 503);
    assert!(
        head.to_ascii_lowercase().contains("\r\nretry-after: 30"),
        "{head}"
    );
    // The wake goes on after the visitor left: a second visit joins it.
    let (status, _, _) = visit(&node.socket, "live.orbit", "/").await;
    assert_eq!(status, 503);
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn production_retries_a_failed_wake_only_after_thirty_seconds() {
    let node = node(Some(Duration::ZERO), true).await;
    assert_eq!(visit(&node.socket, "live.orbit", "/").await.0, 503);
    tokio::time::advance(Duration::from_secs(29)).await;
    assert_eq!(visit(&node.socket, "live.orbit", "/").await.0, 503);
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(visit(&node.socket, "live.orbit", "/").await.0, 503);
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_wake_or_an_unknown_host_never_reaches_an_app() {
    let node = node(Some(Duration::from_millis(10)), true).await;
    let (status, head, body) = visit(&node.socket, "shop.orbit", "/").await;
    assert_eq!(status, 503);
    assert!(head.to_ascii_lowercase().contains("retry-after: 30"));
    assert!(body.contains("instance.container_start_failed"), "{body}");
    assert!(
        !body.contains("incus refused"),
        "only the code reaches the visitor"
    );
    assert_eq!(visit(&node.socket, "other.orbit", "/").await.0, 502);
    assert!(node.fake.swapped_back.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn wake_sock_closes_a_visitor_that_never_finishes_its_headers() {
    let node = node(None, false).await;
    let mut slow = UnixStream::connect(&node.socket).await.unwrap();
    slow.write_all(b"GET / HTTP/1.1\r\nHost: shop.orbit\r\nX-Slow: ")
        .await
        .unwrap();
    let started = Instant::now();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), slow.read_to_end(&mut answer))
        .await
        .expect("wake.sock kept a slowloris connection open")
        .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!(!String::from_utf8_lossy(&answer).contains("200 OK"));
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 0);
}

fn empty_request() -> Request<http_body_util::Empty<Bytes>> {
    Request::builder()
        .uri("/")
        .header(header::HOST, "shop.orbit")
        .body(http_body_util::Empty::new())
        .unwrap()
}

const QUICK: Upstream = Upstream {
    connect: Duration::from_millis(200),
    handshake: Duration::from_millis(200),
    response: Duration::from_millis(300),
};

#[tokio::test]
async fn a_woken_container_that_never_answers_gets_504_within_the_response_bound() {
    // Accepts connections and reads, but never answers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        proxy(&address, empty_request(), QUICK),
    )
    .await
    .expect("proxy waited past its response bound");
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn a_woken_container_that_cannot_be_reached_gets_502_within_the_connect_bound() {
    // A port nobody listens on refuses at once.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap().to_string();
    drop(closed);
    let response = proxy(&address, empty_request(), QUICK).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    // A blackholed address either fails at once or times out; either way the visit is answered promptly.
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        proxy("10.255.255.1:80", empty_request(), QUICK),
    )
    .await
    .expect("proxy waited past its connect bound");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn a_woken_container_that_answers_is_proxied() {
    let address = app().await;
    let response = proxy(&address, empty_request(), QUICK).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"app /");
}

#[test]
fn root_and_dynamic_caddy_user_are_the_only_admitted_peers() {
    let policy = AllowedPeers::root_or_user("orbit-caddy");

    // Before the Caddy role creates `orbit-caddy`, only root (uid 0) is admitted.
    assert!(policy.allows_with(0, |_| Ok(None)));
    assert!(!policy.allows_with(998, |_| Ok(None)));
    assert!(!policy.allows_with(1000, |_| Ok(None)));

    // Once `orbit-caddy` exists, the same policy resolves it dynamically without restarting the agent.
    let lookup = |name: &str| {
        assert_eq!(name, "orbit-caddy");
        Ok(Some(998))
    };
    assert!(policy.allows_with(0, lookup));
    assert!(policy.allows_with(998, lookup));
    assert!(!policy.allows_with(999, lookup));
    assert!(!policy.allows_with(1000, lookup));

    // A passwd lookup error fails closed for non-root peers while still admitting root.
    let err_lookup = |_: &str| Err(std::io::Error::other("passwd unavailable"));
    assert!(policy.allows_with(0, err_lookup));
    assert!(!policy.allows_with(998, err_lookup));

    // Real passwd lookup: root is admitted; a non-root UID with a missing caddy user is refused.
    let missing = AllowedPeers::root_or_user("orbit-no-such-caddy-user");
    assert!(missing.allows(0));
    assert!(!missing.allows(65_534));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_authorized_uid_is_admitted_and_served() {
    let node = node_with_allowed(Some(Duration::ZERO), false, AllowedPeers::current_uid()).await;
    let (status, _, body) = visit(&node.socket, "shop.orbit", "/ok").await;
    assert_eq!((status, body), (200, "app /ok".into()));
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 1);
    assert_eq!(*node.fake.swapped_back.lock().unwrap(), [7]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_uid_is_rejected_at_admit_without_waking_or_proxying() {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let other_uid = unsafe { libc::geteuid() }.wrapping_add(1);
    let node = node_with_allowed(
        Some(Duration::ZERO),
        false,
        AllowedPeers::exact([other_uid]),
    )
    .await;

    for _ in 0..2 {
        let mut stream = UnixStream::connect(&node.socket).await.unwrap();
        let _ = stream
            .write_all(b"GET / HTTP/1.1\r\nHost: shop.orbit\r\nConnection: close\r\n\r\n")
            .await;
        let mut answer = Vec::new();
        // Server closes the socket immediately at `admit` before reading HTTP headers; depending on
        // timing, the peer observes EOF (Ok(0)) or ECONNRESET after writing.
        match tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer))
            .await
            .expect("unauthorized peer was not closed promptly")
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("unexpected read error from rejected peer: {error}"),
        }
        assert!(
            answer.is_empty(),
            "rejected peer must receive no HTTP response, got {:?}",
            String::from_utf8_lossy(&answer)
        );
    }
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 0);
    assert!(node.fake.swapped_back.lock().unwrap().is_empty());
}
