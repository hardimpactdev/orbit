//! The forwarder end to end over loopback, with the node's real [`Access`] state, a stand-in AI router and a stand-in
//! Hub:
//! - a model request reaches the router with the node's key in place of the Instance's, and its answer streams back;
//! - every Instance the node holds a credential for reaches every model, a restricted task Instance too;
//! - a credential works only from its own container's bridge address;
//! - a revoked or destroyed Instance is refused at once, while its siblings keep working;
//! - nothing here has a Hub to ask, so what works here works while the Hub is away.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::StreamExt as _;
use http_body_util::{BodyExt as _, StreamBody};
use hyper::{
    HeaderMap, Response,
    body::{Bytes, Frame, Incoming},
    service::service_fn,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

use super::{BridgeState, Forwarder, PeerIdentity};
use crate::{
    Access, Change, InstanceCredential, SealedRouter, Update, Version,
    access::tests::{HUB, key, snapshot},
};

const DEFAULT: i64 = 1;
const TASK: i64 = 2;
const SIBLING: i64 = 3;
const NODE_KEY: &str = "orbit-node-synthetic-key";

/// These tests seal nothing: `sealed:` stands for the box.
fn open(sealed: &str) -> Option<String> {
    sealed.strip_prefix("sealed:").map(str::to_owned)
}

/// One request as the stand-in router received it, and the sender of its answer's chunks.
struct Received {
    line: String,
    headers: HeaderMap,
    body: Bytes,
    answer: mpsc::UnboundedSender<&'static str>,
}

/// A router that answers `status` with whatever the test sends, chunk by chunk.
async fn router(status: u16) -> (SocketAddr, mpsc::UnboundedReceiver<Received>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(orbit_http1_server::serve(
        listener,
        orbit_http1_server::Limits::new(16, Duration::from_secs(5)),
        |_: &TcpStream, _: &_| Some(()),
        move |()| {
            let tx = tx.clone();
            service_fn(move |request: hyper::Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let (answer, chunks) = mpsc::unbounded_channel();
                    let _ = tx.send(Received {
                        line: format!("{} {}", parts.method, parts.uri),
                        headers: parts.headers,
                        body: body.collect().await?.to_bytes(),
                        answer,
                    });
                    let chunks = futures::stream::unfold(chunks, |mut chunks| async {
                        let chunk: &str = chunks.recv().await?;
                        Some((Frame::data(Bytes::from_static(chunk.as_bytes())), chunks))
                    });
                    let response = Response::builder()
                        .status(status)
                        .header("content-type", "text/event-stream")
                        .header("x-request-id", "upstream-1")
                        .header("x-echoed-key", NODE_KEY)
                        .body(StreamBody::new(
                            chunks.map(Ok::<_, std::convert::Infallible>),
                        ))
                        .unwrap();
                    Ok::<_, hyper::Error>(response)
                }
            })
        },
        std::future::pending(),
    ));
    (address, rx)
}

/// Containers send from loopback; the peer resolver answers whichever container the test says is sending.
struct Bridge {
    access: Arc<Access>,
    sender: Arc<Mutex<PeerIdentity>>,
    address: SocketAddr,
}

impl Bridge {
    async fn start(access: Arc<Access>) -> Self {
        let sender = Arc::new(Mutex::new(PeerIdentity::Unknown));
        let (state, peer) = (Arc::clone(&access), Arc::clone(&sender));
        let forwarder = Forwarder::new(Arc::clone(&access), move || {
            let (origin, router) = state.upstreams();
            let models = state.serves_models();
            Box::pin(std::future::ready(Some(BridgeState {
                models,
                router,
                origin,
                proof: "proof".into(),
            })))
        })
        .unwrap()
        .with_peer_identity(move |_| {
            let owner = peer.lock().unwrap().clone();
            Box::pin(async move { owner })
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(forwarder.serve(listener, |_| true));
        Self {
            access,
            sender,
            address,
        }
    }

    /// A node that holds credentials `A` of the three Instances and `router` with the node's key.
    async fn with_router(router: SocketAddr) -> Self {
        let access = Arc::new(Access::default());
        let keys = [DEFAULT, TASK, SIBLING].map(|id| key(id, 'A'));
        let mut state = snapshot(1, &keys.each_ref());
        state.router = Some(SealedRouter {
            url: format!("http://{router}/proxy"),
            sealed_key: format!("sealed:{NODE_KEY}"),
        });
        assert!(access.replace(state, &open));
        Self::start(access).await
    }

    fn sent_by(&self, id: i64) {
        *self.sender.lock().unwrap() = PeerIdentity::Container(format!("instance-{id}"));
    }

    async fn open(&self, method: &str, path: &str, headers: &str, body: &str) -> TcpStream {
        let mut guest = TcpStream::connect(self.address).await.unwrap();
        let length = body.len();
        guest
            .write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: bridge\r\nConnection: close\r\nContent-Length: {length}\r\n{headers}\r\n{body}"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        guest
    }

    /// Lists models from `id`'s container with `key`, and answers what the forwarder said when it did not go upstream.
    async fn refusal(&self, id: i64, key: &InstanceCredential) -> (u16, String) {
        self.sent_by(id);
        let guest = self.open("GET", "/v1/models", &bearer(key), "").await;
        let answer = finish(guest).await;
        let status = answer[9..12].parse().unwrap();
        (status, answer.split('"').nth(5).unwrap_or("").to_owned())
    }
}

fn bearer(key: &InstanceCredential) -> String {
    format!("Authorization: Bearer {}\r\n", key.expose())
}

async fn finish(mut guest: TcpStream) -> String {
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(5), guest.read_to_string(&mut answer))
        .await
        .expect("answer")
        .unwrap();
    answer
}

async fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("nothing arrived")
        .unwrap()
}

/// The restricted task Instance of a node uses any model the router offers, with no guard or list of its own. The router
/// sees the node's key only, and the guest sees each chunk as the router sends it.
#[tokio::test]
async fn a_task_instance_streams_from_the_router_with_the_node_key_in_place_of_its_own() {
    let (address, mut requests) = router(200).await;
    let bridge = Bridge::with_router(address).await;
    let own = key(TASK, 'A');
    bridge.sent_by(TASK);
    // Every way a client presents its key, with the header the router reads for that protocol.
    for (path, presented, own_header) in [
        (
            "/v1/messages?beta=true",
            format!("x-api-key: {}\r\n", own.expose()),
            Some("x-api-key"),
        ),
        ("/v1/responses", bearer(&own), None),
        (
            "/v1beta/models/any-model:streamGenerateContent?alt=sse",
            format!("x-goog-api-key: {}\r\n", own.expose()),
            Some("x-goog-api-key"),
        ),
    ] {
        let headers = format!(
            "{presented}anthropic-version: 2023-06-01\r\nCookie: private\r\nContent-Type: application/json\r\n"
        );
        let body = r#"{"model":"any-model","stream":true}"#;
        let mut guest = bridge.open("POST", path, &headers, body).await;
        let received = next(&mut requests).await;
        assert_eq!(received.line, format!("POST /proxy{path}"));
        assert_eq!(received.body, body);
        assert_eq!(
            received.headers["authorization"],
            format!("Bearer {NODE_KEY}")
        );
        assert_eq!(received.headers["anthropic-version"], "2023-06-01");
        for name in ["x-api-key", "x-goog-api-key"] {
            let expected = (own_header == Some(name)).then_some(NODE_KEY);
            let sent = received.headers.get(name).map(|v| v.to_str().unwrap());
            assert_eq!(sent, expected, "{path} {name}");
        }
        assert!(!received.headers.contains_key("cookie"));
        assert!(!received.headers.contains_key(crate::NODE_PROOF));
        assert!(!format!("{:?}", received.headers).contains(own.expose()));

        // The first event arrives while the router still holds the answer open.
        received.answer.send("data: first\n\n").unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("data: first") {
            let mut bytes = [0; 1024];
            let read = tokio::time::timeout(Duration::from_secs(5), guest.read(&mut bytes))
                .await
                .expect("the first event was buffered")
                .unwrap();
            assert_ne!(read, 0);
            seen.extend_from_slice(&bytes[..read]);
        }
        received.answer.send("data: last\n\n").unwrap();
        drop(received);
        let answer = format!(
            "{}{}",
            String::from_utf8(seen).unwrap(),
            finish(guest).await
        );
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("text/event-stream") && answer.contains("upstream-1"));
        assert!(answer.contains("data: last"));
        assert!(!answer.contains(NODE_KEY), "{answer}");
    }

    // Discovery is passed on unfiltered.
    let guest = bridge
        .open(
            "GET",
            "/v1/models?client_version=0.177.1",
            &bearer(&own),
            "",
        )
        .await;
    let received = next(&mut requests).await;
    assert_eq!(received.line, "GET /proxy/v1/models?client_version=0.177.1");
    received
        .answer
        .send(r#"{"models":[{"slug":"any"}]}"#)
        .unwrap();
    drop(received);
    assert!(
        finish(guest)
            .await
            .contains(r#"{"models":[{"slug":"any"}]}"#)
    );
}

#[tokio::test]
async fn a_credential_works_only_from_its_own_containers_address() {
    let (address, mut requests) = router(200).await;
    let bridge = Bridge::with_router(address).await;
    let refused = |status, code: &str| (status, code.to_owned());
    assert_eq!(
        bridge.refusal(SIBLING, &key(TASK, 'A')).await,
        refused(403, "model_key_mismatch")
    );
    *bridge.sender.lock().unwrap() = PeerIdentity::Unknown;
    for (peer, status, code) in [
        (PeerIdentity::Unknown, "403", "model_peer_unknown"),
        (PeerIdentity::Unavailable, "503", "model_peer_unavailable"),
    ] {
        *bridge.sender.lock().unwrap() = peer;
        let guest = bridge
            .open("GET", "/v1/models", &bearer(&key(TASK, 'A')), "")
            .await;
        let answer = finish(guest).await;
        assert!(answer[9..].starts_with(status) && answer.contains(code));
    }
    // Neither a guessed credential nor the seed placeholder of an Instance with a credential admits anything.
    for wrong in [
        key(TASK, 'B'),
        InstanceCredential::new(crate::placeholder("node-seed", "instance-2")),
        InstanceCredential::new("not-a-credential".into()),
    ] {
        assert_eq!(
            bridge.refusal(TASK, &wrong).await,
            refused(401, "invalid_model_key")
        );
    }
    assert!(requests.try_recv().is_err(), "a refusal reached the router");
}

#[tokio::test]
async fn a_destroyed_or_revoked_instance_is_refused_at_once_and_its_siblings_keep_working() {
    let (address, mut requests) = router(200).await;
    let bridge = Bridge::with_router(address).await;
    let mut works = async |id: i64| {
        bridge.sent_by(id);
        let guest = bridge
            .open("GET", "/v1/models", &bearer(&key(id, 'A')), "")
            .await;
        drop(next(&mut requests).await);
        assert!(finish(guest).await.starts_with("HTTP/1.1 200"));
    };
    let invalid = (401, "invalid_model_key".to_owned());
    works(TASK).await;
    works(SIBLING).await;

    // The destroy starts on the node. No message from the Hub is needed.
    bridge.access.evict(TASK);
    assert_eq!(bridge.refusal(TASK, &key(TASK, 'A')).await, invalid);
    // The Hub revokes. No destroy on the node is needed.
    let revoked = Update {
        version: Version {
            hub: HUB,
            revision: 2,
        },
        change: Change::Revoked {
            instance_id: SIBLING,
        },
    };
    assert!(bridge.access.apply(revoked, &open));
    assert_eq!(bridge.refusal(SIBLING, &key(SIBLING, 'A')).await, invalid);
    works(DEFAULT).await;
}

/// The guest cannot act on the node's key, so a router that refuses it never answers as if the guest's key were wrong.
#[tokio::test]
async fn a_router_that_refuses_the_node_answers_unavailable_without_the_key() {
    for status in [401, 403, 302] {
        let (address, mut requests) = router(status).await;
        let bridge = Bridge::with_router(address).await;
        bridge.sent_by(DEFAULT);
        let guest = bridge
            .open("GET", "/v1/models", &bearer(&key(DEFAULT, 'A')), "")
            .await;
        drop(next(&mut requests).await);
        let answer = finish(guest).await;
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
        assert!(answer.contains("model_router_unavailable") && !answer.contains(NODE_KEY));
    }
}

#[tokio::test]
async fn a_node_without_a_router_or_without_state_says_so() {
    let bridge = Bridge::start(Arc::new(Access::default())).await;
    let own = key(DEFAULT, 'A');
    let refused = |status, code: &str| (status, code.to_owned());
    assert_eq!(
        bridge.refusal(DEFAULT, &own).await,
        refused(503, "model_credentials_unavailable")
    );
    bridge.access.replace(snapshot(1, &[&own]), &open);
    assert_eq!(
        bridge.refusal(DEFAULT, &own).await,
        refused(503, "model_router_unavailable")
    );
    let mut off = snapshot(2, &[&own]);
    off.models = false;
    bridge.access.replace(off, &open);
    assert_eq!(
        bridge.refusal(DEFAULT, &own).await,
        refused(404, "model_route_not_found")
    );
}

#[path = "annotation_door_tests.rs"]
mod annotation_door;

#[path = "devices_door_tests.rs"]
mod devices_door;

#[tokio::test]
async fn proxy_identity_refusal_logs_peer_claim_and_reason_without_credential() {
    use tracing_subscriber::fmt::writer::{MakeWriter as _, MakeWriterExt as _};

    // Callsite interest is cached process-wide. Only collect this runtime's events.
    static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let thread = std::thread::current().id();
    let writer = (|| LOG.make_writer()).with_filter(move |_| std::thread::current().id() == thread);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(writer)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let cases = [
        (PeerIdentity::Unavailable, 503, "model_peer_unavailable"),
        (PeerIdentity::Unknown, 403, "model_peer_unknown"),
        (
            PeerIdentity::Container("instance-8".into()),
            403,
            "model_key_mismatch",
        ),
    ];
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        "authorization",
        "Bearer instance-7.synthetic-secret".parse().unwrap(),
    );
    // A parallel test can register the refusal callsite first.
    std::thread::spawn(|| {
        let peer = "10.1.0.5".parse().unwrap();
        assert!(super::bind_peer("instance-8", peer, &PeerIdentity::Unknown).is_some());
    })
    .join()
    .unwrap();
    for (identity, status, _) in &cases {
        let identity = identity.clone();
        let forwarder = Forwarder::new(Arc::new(Access::default()), || Box::pin(async { None }))
            .unwrap()
            .with_peer_identity(move |_| Box::pin(std::future::ready(identity.clone())));
        let refused = forwarder
            .authenticate(&headers, "10.1.0.4".parse().unwrap())
            .await
            .unwrap_err();
        assert_eq!(refused.status(), *status);
    }
    let bytes = LOG.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(log.lines().count(), cases.len());
    for (line, (_, _, reason)) in log.lines().zip(cases) {
        assert!(line.contains("10.1.0.4"));
        assert!(line.contains("instance-7"));
        assert!(line.contains(reason));
    }
    assert!(!log.contains("synthetic-secret"));
}
