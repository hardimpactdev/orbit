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
/// wake takes `delay`, counts the unfreezes, swaps the sites back and tells the Gateway.
struct Fake {
    app: String,
    delay: Option<Duration>,
    unfreezes: AtomicUsize,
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

    fn wake(&self, instance_id: u64) -> BoxFuture<'static, Result<String, String>> {
        self.unfreezes.fetch_add(1, Ordering::SeqCst);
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
    let (tx, notices) = tokio::sync::mpsc::unbounded_channel();
    let fake = Arc::new(Fake {
        app: app().await,
        delay,
        unfreezes: AtomicUsize::new(0),
        swapped_back: Arc::default(),
        notices: tx,
        fail,
    });
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("run/wake.sock");
    let listener = crate::wake::bind(socket.to_str().unwrap()).unwrap();
    let waker = Waker::new(Arc::clone(&fake));
    tokio::spawn(serve(listener, Arc::new(waker)));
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
    assert_eq!(*node.fake.swapped_back.lock().unwrap(), [8]);
    assert_eq!(node.notices.recv().await, Some(8));
    assert!(node.notices.try_recv().is_err(), "one notice for one wake");
    // The wake ended: the next visit starts the next wake (which finds the Instance awake).
    assert_eq!(visit(&node.socket, "live.orbit", "/").await.0, 200);
    assert_eq!(node.fake.unfreezes.load(Ordering::SeqCst), 2);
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
