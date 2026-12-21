//! Exercise the real bridge with a loopback Hub. The test can observe each
//! chunk before sending the next one, so buffering either direction fails.
use super::*;
use http_body_util::BodyExt as _;
use hyper::{HeaderMap, Request, body::Incoming};
use tokio::sync::mpsc;

const ROOT: &str = "/api/v1/annotations";
const SCREENSHOT: &str = "/api/v1/annotations/42/screenshot";
const MIB: usize = 1024 * 1024;

struct Door {
    bridge: Bridge,
    listener: TcpListener,
    key: String,
}

impl Door {
    async fn start() -> Self {
        let hub = Arc::new(Hub::default());
        let key = hub.key(SIBLING_A);
        // Missing task policy denies models, but must never block annotations.
        hub.tag(SIBLING_A, None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bridge =
            Bridge::at_origin(hub, Guards::default(), listener.local_addr().unwrap()).await;
        *bridge.sender.lock().unwrap() = format!("instance-{SIBLING_A}");
        Self {
            bridge,
            listener,
            key,
        }
    }

    async fn request(&self, method: &str, path: &str, headers: &str) -> TcpStream {
        let mut guest = TcpStream::connect(self.bridge.address).await.unwrap();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {}\r\nConnection: close\r\n{headers}\r\n",
            self.key
        );
        guest.write_all(head.as_bytes()).await.unwrap();
        guest
    }

    fn record(self) -> mpsc::UnboundedReceiver<Event> {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (socket, _) = self.listener.accept().await.unwrap();
            let service = service_fn(move |request: Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let (parts, mut body) = request.into_parts();
                    tx.send(Event::Head(parts.uri.to_string(), parts.headers))
                        .unwrap();
                    while let Some(frame) = body.frame().await {
                        if let Ok(bytes) = frame?.into_data() {
                            tx.send(Event::Data(bytes)).unwrap();
                        }
                    }
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                }
            });
            // An over-limit chunk aborts the upstream connection.
            let limits = orbit_http1_server::Limits::new(1, Duration::from_secs(5));
            let _ = orbit_http1_server::serve_connection(socket, &limits, service).await;
        });
        rx
    }
}

enum Event {
    Head(String, HeaderMap),
    Data(Bytes),
}

async fn answer(mut guest: TcpStream, status: u16) -> String {
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), guest.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    response
}

async fn received(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn annotation_door_routes_only_the_annotation_table() {
    let door = Door::start().await;
    for (method, tail) in [
        ("POST", ""),
        ("GET", ""),
        ("PATCH", "/1"),
        ("DELETE", "/12"),
        ("POST", "/1/claim"),
        ("POST", "/1/complete"),
        ("POST", "/1/release"),
        ("POST", "/1/reassign"),
        ("PUT", "/1/screenshot"),
        ("GET", "/1/screenshot"),
    ] {
        assert!(crate::annotation_route(
            &method.parse().unwrap(),
            &format!("{ROOT}{tail}").parse().unwrap()
        ));
    }
    for (method, path) in [
        ("GET", "/api/v1/annotations/resolve-target"),
        ("POST", "/api/v1/annotations/resolve-target"),
        ("POST", "/api/v1/tasks/batch"),
        ("POST", "/api/v1/realtime/auth"),
        ("DELETE", "/api/v1/annotations/0"),
        ("PATCH", "/api/v1/annotations/+1"),
        ("POST", "/api/v1/annotations/-1/claim"),
        ("GET", "/api/v1/annotations/1"),
        ("GET", "/api/v1/annotations/%31/screenshot"),
        ("POST", SCREENSHOT),
        ("PUT", ROOT),
        ("POST", "/api/v1/annotations/1/claim/"),
    ] {
        let guest = door.request(method, path, "").await;
        assert!(
            answer(guest, 404).await.contains("model_route_not_found"),
            "{path}"
        );
    }
    door.bridge.snapshot.send_replace(None);
    assert!(
        answer(door.request("GET", ROOT, "").await, 503)
            .await
            .contains("model_relay_unavailable")
    );
}

#[tokio::test]
async fn annotation_door_strips_forged_identity_headers() {
    let door = Door::start().await;
    let mut guest = door
        .request(
            "POST",
            ROOT,
            concat!(
                "X-Orbit-Instance: 99\r\nX-Orbit-Model-Forwarder: forged\r\n",
                "Cookie: private\r\nForwarded: forged\r\nX-Forwarded-For: forged\r\n",
                "X-Forwarded-Host: forged\r\nX-Api-Key: private\r\nX-Other: private\r\n",
                "Accept: application/json\r\nIdempotency-Key: capture\r\n",
                "Content-Type: application/json\r\nContent-Length: 2\r\n"
            ),
        )
        .await;
    guest.write_all(b"{}").await.unwrap();
    let mut events = door.record();
    answer(guest, 200).await;
    let Event::Head(path, headers) = received(&mut events).await else {
        panic!()
    };
    assert_eq!(path, ROOT);
    assert_eq!(headers["accept"], "application/json");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["content-length"], "2");
    assert_eq!(headers["idempotency-key"], "capture");
    assert_eq!(headers[crate::NODE_PROOF], "proof");
    assert_eq!(headers["x-orbit-instance"], "2");
    assert_eq!(headers.len(), 7); // six above plus Hyper's Host
    assert!(matches!(received(&mut events).await, Event::Data(b) if b == "{}"));
}

#[tokio::test]
async fn annotation_door_sets_instance_from_the_credential() {
    let mut door = Door::start().await;
    door.bridge.hub.revoke(SIBLING_A);
    assert!(
        answer(door.request("GET", ROOT, "").await, 401)
            .await
            .contains("model_key_revoked")
    );
    door.key = door.bridge.hub.reissue(SIBLING_A);
    let path = "/api/v1/annotations?thread_id=a%2Fb&environment_id=other";
    let guest = door.request("GET", path, "X-Orbit-Instance: 1\r\n").await;
    let mut events = door.record();
    answer(guest, 200).await;
    let Event::Head(actual, headers) = received(&mut events).await else {
        panic!()
    };
    assert_eq!(actual, path);
    assert_eq!(headers["x-orbit-instance"], SIBLING_A.to_string());
}

async fn upload_to_limit() -> (TcpStream, mpsc::UnboundedReceiver<Event>) {
    let door = Door::start().await;
    let mut guest = door
        .request("PUT", SCREENSHOT, "Transfer-Encoding: chunked\r\n")
        .await;
    let mut events = door.record();
    guest.write_all(b"1\r\nx\r\n").await.unwrap();
    let Event::Head(path, headers) = received(&mut events).await else {
        panic!()
    };
    assert_eq!(path, SCREENSHOT);
    assert_eq!(headers["transfer-encoding"], "chunked");
    assert!(
        matches!(received(&mut events).await, Event::Data(b) if b == "x"),
        "Hub must see the first chunk before EOF"
    );
    guest.write_all(b"7fffff\r\n").await.unwrap();
    guest.write_all(&vec![1; 8 * MIB - 1]).await.unwrap();
    guest.write_all(b"\r\n").await.unwrap();
    let mut total = 1;
    while total < 8 * MIB {
        let Event::Data(bytes) = received(&mut events).await else {
            panic!()
        };
        total += bytes.len();
    }
    assert_eq!(total, 8 * MIB, "Hub must receive every permitted byte");
    (guest, events)
}

#[tokio::test]
async fn annotation_door_streams_a_chunked_8_mib_upload() {
    let (mut guest, _events) = upload_to_limit().await;
    guest.write_all(b"0\r\n\r\n").await.unwrap();
    answer(guest, 200).await;
}

#[tokio::test]
async fn annotation_door_refuses_8_mib_plus_one_before_hub_gets_it() {
    let door = Door::start().await;
    let guest = door
        .request("PUT", SCREENSHOT, "Content-Length: 8388609\r\n")
        .await;
    answer(guest, 413).await;
    let (mut guest, mut events) = upload_to_limit().await;
    guest.write_all(b"1\r\ny\r\n0\r\n\r\n").await.unwrap();
    answer(guest, 413).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .is_none(),
        "Hub received another frame after 8 MiB"
    );
}

#[tokio::test]
async fn annotation_door_keeps_a_slow_upload_within_the_upload_deadline() {
    let door = Door::start().await;
    let mut guest = door
        .request("PUT", SCREENSHOT, "Content-Length: 2\r\n")
        .await;
    let mut events = door.record();
    guest.write_all(b"x").await.unwrap();
    assert!(matches!(received(&mut events).await, Event::Head(..)));
    assert!(
        matches!(received(&mut events).await, Event::Data(b) if b == "x"),
        "Hub must see the first chunk before EOF"
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(590)).await;
    tokio::time::resume();
    guest.write_all(b"y").await.unwrap();
    answer(guest, 200).await;
    assert!(matches!(received(&mut events).await, Event::Data(b) if b == "y"));
}

#[tokio::test]
async fn annotation_door_streams_the_download() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    let door = Door::start().await;
    let mut guest = BufReader::new(door.request("GET", SCREENSHOT, "").await);
    let (socket, _) = door.listener.accept().await.unwrap();
    let mut hub = BufReader::new(socket);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(hub.read_line(&mut request).await.unwrap(), 0);
    }
    assert!(request.starts_with("GET /api/v1/annotations/42/screenshot "));
    hub.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 6\r\nSet-Cookie: private\r\n\r\nabc").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(guest.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(headers.contains("content-length: 6"));
        assert!(!headers.contains("private"));
        let mut first = [0; 3];
        guest.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"abc");
    })
    .await
    .unwrap();
    hub.write_all(b"def").await.unwrap();
    let mut rest = String::new();
    guest.read_to_string(&mut rest).await.unwrap();
    assert_eq!(rest, "def");
}

#[tokio::test]
async fn annotation_door_mac_identity_check_admits_and_refuses() {
    let mut door = Door::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    door.bridge.address = listener.local_addr().unwrap();
    let forwarder = Forwarder::with(
        Authentication::Seed("seed".into()),
        "proof",
        door.bridge.snapshot.subscribe(),
        Arc::<Hub>::clone(&door.bridge.hub),
    )
    .unwrap()
    .with_identity_check(|name| name == "instance-7");
    tokio::spawn(forwarder.serve(listener, |_| true));
    door.key = crate::placeholder("seed", "instance-8");
    answer(door.request("GET", ROOT, "").await, 401).await;
    door.key = crate::placeholder("seed", "instance-7");
    let guest = door.request("GET", ROOT, "").await;
    let mut events = door.record();
    answer(guest, 200).await;
    let Event::Head(_, headers) = received(&mut events).await else {
        panic!()
    };
    assert_eq!(headers["x-orbit-instance"], "7");
}

#[tokio::test]
async fn annotation_door_model_routes_unchanged() {
    let hub = Arc::new(Hub::default());
    let key = hub.key(DEFAULT);
    hub.tag(DEFAULT, Some(&["grok"]));
    let bridge = Bridge::start(hub, Guards::default()).await;
    refused(&bridge.infer(DEFAULT, &key).await, 403, "model_not_allowed");
    let list = bridge.send(DEFAULT, &key, "/v1/models").await;
    ok(&list);
    assert_eq!(list.1, r#"{"data":[{"id":"grok"}]}"#);
}
