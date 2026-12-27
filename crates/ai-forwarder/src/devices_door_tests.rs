//! The device routes over real sockets: a guest's HTTP request through the door to a loopback Hub that signs synthetic
//! tokens, and a loopback Mac relay that spends each once and reads the real [`device_relay`] frames.
use std::{collections::HashSet, sync::atomic::Ordering};

use futures::SinkExt as _;
use http_body_util::Full;
use hyper::{Request, body::Incoming};
use orbit_hub_operations::device_relay::{Reply, Request as Frame};
use serde_json::{Value, json};
use tokio::{sync::watch, task::JoinHandle};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request as Handshake, Response as Accepted},
};

use super::*;
use crate::devices::Devices;

const NODES: &str = "/api/v1/devices/nodes";
const MINI: &str = "/api/v1/devices/nodes/mini";
const PROOF: &str = "synthetic-proof";

/// The Hub's side: what it was asked, and what it answers a token request with instead of a token.
#[derive(Default)]
struct Policy {
    seen: Mutex<Vec<(String, hyper::HeaderMap)>>,
    refusal: Mutex<Option<(u16, &'static str)>>,
    url: Mutex<String>,
}

/// The Mac's side: the frames it ran, and the tokens it spent.
#[derive(Default)]
struct Mac {
    frames: Mutex<Vec<Frame>>,
    spent: Mutex<HashSet<String>>,
    connections: std::sync::atomic::AtomicUsize,
    /// While true, no screenshot gets its answer.
    slow: watch::Sender<bool>,
    /// Answers any frame with `done`, whatever it asked.
    confused: std::sync::atomic::AtomicBool,
}

async fn hub(policy: Arc<Policy>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(orbit_http1_server::serve(
        listener,
        orbit_http1_server::Limits::new(64, Duration::from_secs(5)),
        |_: &TcpStream, _: &_| Some(()),
        move |()| {
            let policy = Arc::clone(&policy);
            service_fn(move |request: Request<Incoming>| {
                let policy = Arc::clone(&policy);
                async move {
                    let (parts, body) = request.into_parts();
                    assert!(body.collect().await.unwrap().to_bytes().is_empty());
                    let asked = format!("{} {}", parts.method, parts.uri);
                    let count = {
                        let mut seen = policy.seen.lock().unwrap();
                        seen.push((asked.clone(), parts.headers));
                        seen.len()
                    };
                    let (status, body) = if asked == format!("GET {NODES}") {
                        // A field this door does not know never reaches the guest.
                        let mini = json!({"name": "mini", "platforms": {"ios": "ready"}, "wireguard_ip": "10.44.0.9"});
                        (200, json!({"data": {"nodes": [mini]}}))
                    } else if let Some((status, code)) = *policy.refusal.lock().unwrap() {
                        let error = json!({"code": code, "message": "m", "details": {"node": "private-node"}});
                        (status, json!({"error": error}))
                    } else {
                        assert_eq!(asked, "POST /api/v1/nodes/mini/devices/token?scope=agent");
                        let url = policy.url.lock().unwrap().clone();
                        let token = format!("synthetic-token-{count}");
                        (
                            200,
                            json!({"data": {"token": token, "expires_at": 1, "url": url}}),
                        )
                    };
                    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
                    *response.status_mut() = status.try_into().unwrap();
                    Ok::<_, std::convert::Infallible>(response)
                }
            })
        },
        std::future::pending(),
    ));
    address
}

impl Mac {
    /// Every connection names its first session `s1`, as separate connections may.
    fn answer(&self, frame: &Frame) -> Reply {
        if self.confused.load(Ordering::Relaxed) {
            return Reply::Done {};
        }
        let reply = match frame {
            Frame::Inventory {} => {
                json!({"type": "inventory", "devices": [{"id": "sim-1", "name": "iPhone", "platform": "ios", "running": false}]})
            }
            Frame::Session { device_id, .. } if device_id == "missing" => {
                json!({"type": "error", "error": "device_not_found"})
            }
            Frame::Session { .. } => {
                json!({"type": "session", "session_id": "s1", "width": 390, "height": 844})
            }
            Frame::Screenshot { .. } => json!({"type": "screenshot", "png": "iVBORw0KGgo="}),
            Frame::Action { .. } | Frame::Close { .. } => json!({"type": "done"}),
            Frame::Shutdown { .. } => panic!("an agent powered a device off"),
        };
        serde_json::from_value(reply).unwrap()
    }

    async fn connection(self: Arc<Self>, stream: TcpStream) {
        let mac = Arc::clone(&self);
        let admit = move |request: &Handshake, accepted: Accepted| {
            assert_eq!(request.uri().path(), "/v1/devices");
            let bearer = request.headers()["authorization"].to_str().unwrap();
            assert!(bearer.starts_with("Bearer synthetic-token-"));
            assert!(!request.headers().contains_key("x-orbit-instance"));
            if mac.spent.lock().unwrap().insert(bearer.to_owned()) {
                Ok(accepted)
            } else {
                Err(ErrorResponse::new(None))
            }
        };
        let mut socket = tokio_tungstenite::accept_hdr_async(stream, admit)
            .await
            .unwrap();
        self.connections.fetch_add(1, Ordering::Relaxed);
        while let Some(Ok(message)) = socket.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let frame: Frame = serde_json::from_str(text.as_str()).unwrap();
            let reply = serde_json::to_string(&self.answer(&frame)).unwrap();
            let screenshot = matches!(frame, Frame::Screenshot { .. });
            self.frames.lock().unwrap().push(frame);
            if screenshot {
                let mut slow = self.slow.subscribe();
                slow.wait_for(|slow| !slow).await.unwrap();
            }
            // The door answers pings between operations and never mistakes one for a reply.
            let ping = socket.send(Message::Ping(Bytes::new())).await;
            if ping.is_err() || socket.send(Message::text(reply)).await.is_err() {
                break;
            }
        }
        self.connections.fetch_sub(1, Ordering::Relaxed);
    }

    /// Waits until the door holds `count` connections.
    async fn holds(&self, count: usize) {
        for _ in 0..500 {
            if self.connections.load(Ordering::Relaxed) == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the door never came to hold {count} connections");
    }
}

struct Fleet {
    access: Arc<Access>,
    policy: Arc<Policy>,
    mac: Arc<Mac>,
    sender: Arc<Mutex<String>>,
    door: SocketAddr,
    key: String,
}

impl Fleet {
    /// The Linux door with model forwarding off, for [`TASK`].
    async fn start() -> Self {
        let access = Arc::new(Access::default());
        let mut state = snapshot(1, &[&key(TASK, 'A'), &key(SIBLING, 'A')]);
        state.models = false;
        access.replace(state, &open);
        let (policy, mac) = (Arc::new(Policy::default()), Arc::new(Mac::default()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = listener.local_addr().unwrap();
        *policy.url.lock().unwrap() = format!("http://{relay}");
        let served = Arc::clone(&mac);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(Arc::clone(&served).connection(stream));
            }
        });
        let origin = hub(Arc::clone(&policy)).await;
        let sender = Arc::new(Mutex::new(format!("instance-{TASK}")));
        let owner = Arc::clone(&sender);
        let mut forwarder = Forwarder::new(Arc::clone(&access), move || {
            Box::pin(std::future::ready(Some(BridgeState {
                models: false,
                router: None,
                origin: Some(origin),
                proof: PROOF.into(),
            })))
        })
        .unwrap()
        .with_peer_identity(move |_| {
            let owner = owner.lock().unwrap().clone();
            Box::pin(async move { PeerIdentity::Container(owner) })
        });
        forwarder.devices = Some(Devices::for_relay(relay.port()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let door = listener.local_addr().unwrap();
        tokio::spawn(forwarder.serve(listener, |_| true));
        Self {
            access,
            policy,
            mac,
            sender,
            door,
            key: key(TASK, 'A').expose().to_owned(),
        }
    }

    /// The Hub's next change to the node's credentials.
    fn change(&self, revision: u64, change: Change) {
        let version = Version { hub: HUB, revision };
        assert!(self.access.apply(Update { version, change }, &open));
    }

    /// The status and body the guest gets. No answer may hold a token, the proof, an address or a node it never named.
    async fn send(&self, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
        let mut guest = TcpStream::connect(self.door).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            self.key,
            body.len()
        );
        guest.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(10), guest.read_to_string(&mut answer))
            .await
            .expect("answer")
            .unwrap();
        for private in [
            "synthetic-token",
            PROOF,
            "127.0.0.1",
            "10.44.0.9",
            "private-node",
            &self.key,
        ] {
            assert!(!answer.contains(private), "{private} in {answer}");
        }
        let status = answer[9..12].parse().unwrap();
        (status, answer.split_once("\r\n\r\n").unwrap().1.to_owned())
    }

    async fn operate(&self, frame: Value) -> (u16, Value) {
        let (status, body) = self.send("POST", MINI, "", &frame.to_string()).await;
        (status, serde_json::from_str(&body).unwrap())
    }

    async fn open(&self) -> String {
        let (status, opened) = self
            .operate(json!({"op": "session", "device_id": "sim-1", "start": true}))
            .await;
        assert_eq!((status, &opened["type"]), (200, &json!("session")));
        opened["session_id"].as_str().unwrap().to_owned()
    }

    fn refuse(&self, refusal: Option<(u16, &'static str)>) {
        *self.policy.refusal.lock().unwrap() = refusal;
    }

    fn asked(&self) -> usize {
        self.policy.seen.lock().unwrap().len()
    }
}

/// A session with a screenshot the Mac has not answered yet and a tap waiting behind it.
struct Busy {
    fleet: Arc<Fleet>,
    session: String,
    screenshot: JoinHandle<(u16, Value)>,
    tap: JoinHandle<(u16, Value)>,
}

impl Busy {
    async fn start(fleet: &Arc<Fleet>) -> Self {
        let session = fleet.open().await;
        fleet.mac.slow.send_replace(true);
        let sent = fleet.mac.frames.lock().unwrap().len();
        let operate = |frame: Value| {
            let fleet = Arc::clone(fleet);
            tokio::spawn(async move { fleet.operate(frame).await })
        };
        let screenshot = operate(json!({"op": "screenshot", "session_id": session}));
        while fleet.mac.frames.lock().unwrap().len() == sent {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let asked = fleet.asked();
        let tap = operate(tap(&session));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fleet.asked(), asked, "a waiting tap holds no permission");
        Self {
            fleet: Arc::clone(fleet),
            session,
            screenshot,
            tap,
        }
    }

    fn answer_screenshot(&self) {
        self.fleet.mac.slow.send_replace(false);
    }

    fn no_input_ran(&self) {
        let frames = self.fleet.mac.frames.lock().unwrap();
        assert!(!frames.iter().any(|f| matches!(f, Frame::Action { .. })));
    }
}

fn tap(session: &str) -> Value {
    json!({"op": "action", "session_id": session, "action": {"type": "tap", "x": 1, "y": 2}})
}

fn missing_session() -> (u16, Value) {
    (200, json!({"type": "error", "error": "session_not_found"}))
}

fn error(code: &str) -> Value {
    json!({"error": {"code": code}})
}

#[tokio::test]
async fn devices_forwarder_runs_the_whole_operation_set_with_models_off() {
    let f = Fleet::start().await;
    let (status, nodes) = f.send("GET", NODES, "", "").await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&nodes).unwrap(),
        json!({"data": {"nodes": [{"name": "mini", "platforms": {"ios": "ready"}}]}})
    );
    let (status, listed) = f.operate(json!({"op": "inventory"})).await;
    assert_eq!(
        (status, &listed["devices"][0]["id"]),
        (200, &json!("sim-1"))
    );

    let first = f.open().await;
    let second = f.open().await;
    // Both are `s1` on their own connection. The Instance holds the door's names.
    assert!(first != second && first.len() == 32);
    f.mac.holds(2).await;
    assert_eq!(f.operate(tap(&first)).await, (200, json!({"type": "done"})));
    let shot = json!({"op": "screenshot", "session_id": first});
    let (status, shown) = f.operate(shot).await;
    assert_eq!((status, &shown["png"]), (200, &json!("iVBORw0KGgo=")));
    let close = json!({"op": "close", "session_id": first});
    assert_eq!(f.operate(close).await, (200, json!({"type": "done"})));
    f.mac.holds(1).await;
    assert_eq!(f.operate(tap(&first)).await, missing_session());
    assert_eq!(
        f.operate(tap(&second)).await,
        (200, json!({"type": "done"}))
    );
    // The relay's own name for a session is nobody's.
    assert_eq!(f.operate(tap("s1")).await, missing_session());

    // The Hub decided every operation, each asked for the authenticated Instance. A token opened each connection only.
    let seen = f.policy.seen.lock().unwrap();
    assert_eq!(seen.len(), 10);
    for (_, headers) in seen.iter() {
        assert_eq!(headers["x-orbit-instance"], "2");
        assert_eq!(headers[crate::NODE_PROOF], PROOF);
        assert!(!headers.contains_key("authorization"));
    }
    assert_eq!(f.mac.spent.lock().unwrap().len(), 3);
    assert_eq!(f.mac.frames.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn devices_forwarder_refuses_a_wrong_credential_peer_or_route_before_the_hub() {
    let mut f = Fleet::start().await;
    let inventory = r#"{"op":"inventory"}"#;
    for (method, path) in [
        ("POST", "/api/v1/nodes/mini/devices/token?scope=operate"),
        ("GET", "/api/v1/nodes"),
        ("POST", "/api/v1/devices/nodes/mini?scope=operate"),
        ("POST", "/api/v1/devices/nodes/10.44.0.9:3790"),
        ("POST", "http://10.44.0.9:3790/api/v1/devices/nodes/mini"),
        ("GET", "/v1/devices"),
    ] {
        let (status, body) = f.send(method, path, "", inventory).await;
        assert_eq!(status, 404, "{path}");
        assert!(body.contains("model_route_not_found"), "{body}");
    }
    // Another container presents this Instance's credential.
    *f.sender.lock().unwrap() = format!("instance-{SIBLING}");
    let (status, body) = f.send("POST", MINI, "", inventory).await;
    assert_eq!(status, 403);
    assert!(body.contains("model_key_mismatch"), "{body}");
    *f.sender.lock().unwrap() = format!("instance-{TASK}");

    let good = std::mem::replace(&mut f.key, format!("instance-{TASK}.synthetic-wrong"));
    let (status, body) = f.send("GET", NODES, "", "").await;
    assert_eq!(status, 401);
    assert!(body.contains("invalid_model_key"), "{body}");
    f.key = good;
    f.change(2, Change::Revoked { instance_id: TASK });
    let (status, body) = f.send("POST", MINI, "", inventory).await;
    assert_eq!(status, 401);
    assert!(body.contains("invalid_model_key"), "{body}");
    assert_eq!(f.asked(), 0, "the Hub saw none of them");

    // Forged identity never travels: the Hub hears of the authenticated Instance alone.
    let digest = key(TASK, 'B').digest();
    f.change(
        3,
        Change::Issued {
            instance_id: TASK,
            digest,
        },
    );
    f.key = key(TASK, 'B').expose().to_owned();
    let forged = concat!(
        "X-Orbit-Instance: 99\r\nX-Orbit-Model-Forwarder: forged\r\n",
        "X-Forwarded-For: 10.44.0.1\r\nForwarded: for=10.44.0.1\r\nCookie: private\r\n"
    );
    assert_eq!(f.send("POST", MINI, forged, inventory).await.0, 200);
    let seen = f.policy.seen.lock().unwrap();
    let (_, headers) = &seen[0];
    let mut names: Vec<_> = headers
        .keys()
        .map(hyper::header::HeaderName::as_str)
        .collect();
    names.sort_unstable();
    names.retain(|name| *name != "content-length");
    assert_eq!(names, ["host", "x-orbit-instance", crate::NODE_PROOF]);
    assert_eq!(headers["x-orbit-instance"], "2");
    assert_eq!(headers[crate::NODE_PROOF], PROOF);
}

#[tokio::test]
async fn devices_forwarder_ends_sessions_once_the_hub_refuses() {
    let f = Fleet::start().await;
    for (status, code) in [
        (403, "devices.agents_not_allowed"),
        (403, "node_access.required"),
        (403, "instance_caller.refused"),
        (409, "devices.unavailable"),
        (409, "node.offline"),
    ] {
        let session = f.open().await;
        f.mac.holds(1).await;
        let ran = f.mac.frames.lock().unwrap().len();
        f.refuse(Some((status, code)));
        assert_eq!(f.operate(tap(&session)).await, (status, error(code)));
        f.mac.holds(0).await;
        assert_eq!(f.mac.frames.lock().unwrap().len(), ran, "{code}: no input");
        f.refuse(None);
        assert_eq!(f.operate(tap(&session)).await, missing_session(), "{code}");
    }
    // An answer the operation does not document decides nothing: the operation fails and the session stays.
    let session = f.open().await;
    f.refuse(Some((500, "internal")));
    let failed = f.operate(tap(&session)).await;
    assert_eq!(failed, (502, error("devices.hub_unavailable")));
    f.refuse(None);
    assert_eq!(f.operate(tap(&session)).await.1, json!({"type": "done"}));
}

#[tokio::test]
async fn devices_forwarder_keeps_a_session_with_its_instance_and_bounds_them() {
    let mut f = Fleet::start().await;
    let session = f.open().await;
    let owner = std::mem::replace(&mut f.key, key(SIBLING, 'A').expose().to_owned());
    *f.sender.lock().unwrap() = format!("instance-{SIBLING}");
    assert_eq!(f.operate(tap(&session)).await, missing_session());
    // The sibling's refusal ends none of the owner's sessions.
    f.refuse(Some((403, "devices.agents_not_allowed")));
    assert_eq!(f.operate(tap(&session)).await.0, 403);
    f.refuse(None);
    f.key = owner;
    *f.sender.lock().unwrap() = format!("instance-{TASK}");
    assert_eq!(f.operate(tap(&session)).await.1, json!({"type": "done"}));

    // A device the Mac refuses takes no place.
    let missing = json!({"op": "session", "device_id": "missing"});
    assert_eq!(f.operate(missing).await.1["error"], "device_not_found");
    for _ in 1..8 {
        f.open().await;
    }
    let ninth = json!({"op": "session", "device_id": "sim-1"});
    let refused = f.operate(ninth).await;
    assert_eq!(refused, (429, error("devices.session_limit")));
    f.mac.holds(8).await;
}

#[tokio::test]
async fn devices_forwarder_passes_typed_frames_to_the_approved_relay_only() {
    let f = Fleet::start().await;
    let long = format!(r#"{{"op":"inventory","x":"{}"}}"#, "a".repeat(64 * 1024));
    for body in [
        r#"{"op":"proxy","path":"/"}"#,
        r#"{"op":"inventory","url":"http://127.0.0.1"}"#,
        r#"{"op":"session","device_id":"a","scope":"operate"}"#,
        r#"{"op":"shutdown","device_id":"a","name":"A"}"#,
        "",
        &long,
    ] {
        let (status, answer) = f.send("POST", MINI, "", body).await;
        assert_eq!(status, 400);
        assert!(answer.contains("devices.request_invalid"), "{answer}");
    }
    assert_eq!(f.asked(), 0);

    f.mac.confused.store(true, Ordering::Relaxed);
    let answer = f.operate(json!({"op": "inventory"})).await;
    assert_eq!(answer, (502, error("devices.relay_unavailable")));
    let answer = f.operate(json!({"op": "session", "device_id": "a"})).await;
    assert_eq!(answer, (502, error("devices.relay_unavailable")));
    f.mac.holds(0).await;

    // Even the Hub's answer names no endpoint but a relay's.
    *f.policy.url.lock().unwrap() = "http://127.0.0.1:1".into();
    let ran = f.mac.frames.lock().unwrap().len();
    let answer = f.operate(json!({"op": "inventory"})).await;
    assert_eq!(answer, (502, error("devices.hub_unavailable")));
    assert_eq!(f.mac.frames.lock().unwrap().len(), ran);
}

/// Input behind a slow operation is permitted when its turn comes, not when it was sent.
#[tokio::test]
async fn devices_forwarder_permits_waiting_input_only_when_its_turn_comes() {
    // The Instance went to sleep or is being removed, then the same with its credential revoked.
    for revoked in [false, true] {
        let f = Arc::new(Fleet::start().await);
        let busy = Busy::start(&f).await;
        let expected = if revoked {
            f.change(2, Change::Revoked { instance_id: TASK });
            (401, error("invalid_model_key"))
        } else {
            f.refuse(Some((403, "instance_caller.refused")));
            (403, error("instance_caller.refused"))
        };
        busy.answer_screenshot();
        busy.no_input_ran();
        assert_eq!(busy.tap.await.unwrap(), expected);
        assert_eq!(busy.screenshot.await.unwrap().1["type"], "screenshot");
        let frames = f.mac.frames.lock().unwrap();
        assert!(!frames.iter().any(|f| matches!(f, Frame::Action { .. })));
    }

    // With access unchanged the same tap runs, after the screenshot.
    let f = Arc::new(Fleet::start().await);
    let busy = Busy::start(&f).await;
    busy.answer_screenshot();
    assert_eq!(busy.tap.await.unwrap(), (200, json!({"type": "done"})));
    let frames = f.mac.frames.lock().unwrap();
    assert!(matches!(
        frames.as_slice(),
        [
            Frame::Session { .. },
            Frame::Screenshot { .. },
            Frame::Action { .. }
        ]
    ));
}

/// A refusal ends the session under a running operation, and what waits for it never runs, also once access is back.
#[tokio::test]
async fn devices_forwarder_cancels_waiting_input_on_a_refusal() {
    let f = Arc::new(Fleet::start().await);
    let busy = Busy::start(&f).await;
    f.refuse(Some((403, "devices.agents_not_allowed")));
    let refused = f.operate(json!({"op": "inventory"})).await;
    assert_eq!(refused, (403, error("devices.agents_not_allowed")));
    f.refuse(None);
    busy.no_input_ran();
    // Neither waits for the Mac, which has still not answered.
    let session = busy.session.clone();
    assert_eq!(busy.screenshot.await.unwrap(), missing_session());
    let tapped = busy.tap.await.unwrap();
    assert!(tapped == missing_session() || tapped.0 == 403, "{tapped:?}");
    assert_eq!(f.operate(tap(&session)).await, missing_session());
    f.mac.slow.send_replace(false);
    f.mac.holds(0).await;
    let frames = f.mac.frames.lock().unwrap();
    assert!(!frames.iter().any(|f| matches!(f, Frame::Action { .. })));
}

/// An Instance that stops waiting for an operation does not free its session early.
#[tokio::test]
async fn devices_forwarder_keeps_the_turn_of_an_abandoned_operation() {
    let f = Arc::new(Fleet::start().await);
    let busy = Busy::start(&f).await;
    busy.screenshot.abort();
    let asked = f.asked();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.asked(), asked, "the tap still waits for its turn");
    f.refuse(Some((403, "instance_caller.refused")));
    busy.answer_screenshot();
    busy.no_input_ran();
    let refused = (403, error("instance_caller.refused"));
    assert_eq!(busy.tap.await.unwrap(), refused);
    let frames = f.mac.frames.lock().unwrap();
    assert!(!frames.iter().any(|f| matches!(f, Frame::Action { .. })));
}
