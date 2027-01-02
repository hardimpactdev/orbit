//! The device relay over real sockets: signed synthetic tokens through its own listener, in front of loopback stand-ins
//! for the engine and the driver.
use super::{
    super::relay::{Need, Relay},
    *,
};
use crate::macos::host_remote_control;
use ed25519_dalek::{Signer as _, SigningKey};
use futures::{SinkExt as _, StreamExt as _};
use http_body_util::{BodyExt as _, Full, StreamBody, combinators::BoxBody};
use hyper::{
    Request, Response,
    body::{Bytes, Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use orbit_http1_server::{Limits, serve};
use orbit_proto::{
    device_relay::DeviceScope,
    remote_control::{self, DeviceClaims, NODE_VERSION, NodeClaims, Scope},
};
use std::{
    convert::Infallible,
    sync::atomic::{AtomicBool, AtomicUsize},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream as Socket,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{
        Message, client::IntoClientRequest as _, handshake::derive_accept_key, protocol::Role,
    },
};

const SIM: &str = "34CDE1A8-24E0-4BFE-B568-53ADD9E62B96";
const EMU: &str = "emulator-5554";
const PHONE: &str = "R52T10ABCDE";
const HUB: &str = "/api/device-hub/vendor";
const WAIT: Duration = Duration::from_secs(10);

/// The engine and the driver, and what reached them.
struct Tools {
    /// Method, path and query, and headers of every engine request.
    seen: Mutex<Vec<(String, hyper::HeaderMap)>>,
    /// The body of every engine request that had one.
    bodies: Mutex<Vec<String>>,
    /// The running emulators: which virtual device each serial stands for now.
    running: Mutex<BTreeMap<String, &'static str>>,
    /// Whether [`SIM`] was powered off.
    sim_off: AtomicBool,
    /// The virtual device that takes [`EMU`]'s serial during the next capture.
    replaced_by: Mutex<Option<&'static str>>,
    /// The driver's commands, as JSON.
    commands: Mutex<Vec<Value>>,
    /// Frames the engine's sockets got.
    input: Mutex<Vec<Message>>,
    /// Open streams and sockets.
    live: AtomicUsize,
    /// While true, no `press` gets its answer.
    slow: watch::Sender<bool>,
    presses: AtomicUsize,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            seen: Mutex::default(),
            bodies: Mutex::default(),
            running: Mutex::new([(EMU.to_owned(), "Pixel_8")].into()),
            sim_off: AtomicBool::default(),
            replaced_by: Mutex::default(),
            commands: Mutex::default(),
            input: Mutex::default(),
            live: AtomicUsize::new(0),
            slow: watch::Sender::default(),
            presses: AtomicUsize::new(0),
        }
    }
}

/// Counts one stream until the relay lets go of it.
struct Live(Arc<Tools>);

impl Live {
    fn new(tools: &Arc<Tools>) -> Self {
        tools.live.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(tools))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

type Answer = Response<BoxBody<Bytes, Infallible>>;

fn answer(status: u16, kind: &str, body: impl Into<Bytes>) -> Answer {
    Response::builder()
        .status(status)
        .header("content-type", kind)
        .header("set-cookie", "engine=1")
        .body(Full::new(body.into()).boxed())
        .unwrap()
}

fn png() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(1206_u32.to_be_bytes());
    png.extend(2622_u32.to_be_bytes());
    png.extend([8, 6, 0, 0, 0]);
    png
}

impl Tools {
    async fn listen<F, R>(self: &Arc<Self>, handle: F) -> SocketAddrV4
    where
        F: Fn(Arc<Self>, Request<Incoming>) -> R + Clone + Send + 'static,
        R: Future<Output = Answer> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let tools = Arc::clone(self);
        tokio::spawn(serve(
            listener,
            Limits::new(64, WAIT).with_upgrades(),
            |_: &Socket, _: &_| Some(()),
            move |()| {
                let (tools, handle) = (Arc::clone(&tools), handle.clone());
                service_fn(move |request| {
                    let answer = handle(Arc::clone(&tools), request);
                    async move { Ok::<_, Infallible>(answer.await) }
                })
            },
            std::future::pending(),
        ));
        match address {
            std::net::SocketAddr::V4(address) => address,
            std::net::SocketAddr::V6(_) => unreachable!(),
        }
    }

    async fn engine(self: Arc<Self>, mut request: Request<Incoming>) -> Answer {
        let asked = format!("{} {}", request.method(), request.uri());
        let headers = request.headers().clone();
        self.seen
            .lock()
            .unwrap()
            .push((asked.clone(), headers.clone()));
        let path = request.uri().path().to_owned();
        if headers.contains_key("upgrade") {
            let accept = derive_accept_key(headers["sec-websocket-key"].as_bytes());
            let upgraded = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let _live = Live::new(&self);
                let io = TokioIo::new(upgraded.await.unwrap());
                let mut socket = WebSocketStream::from_raw_socket(io, Role::Server, None).await;
                // The engine takes input now.
                let _ = socket.send(Message::binary(vec![0x83])).await;
                while let Some(Ok(message)) = socket.next().await {
                    if !(message.is_binary() || message.is_text()) {
                        continue;
                    }
                    self.input.lock().unwrap().push(message.clone());
                    let _ = socket.send(message).await;
                }
            });
            return Response::builder()
                .status(101)
                .header("upgrade", "websocket")
                .header("connection", "upgrade")
                .header("sec-websocket-accept", accept)
                .body(Full::default().boxed())
                .unwrap();
        }
        let body = request.into_body().collect().await.unwrap().to_bytes();
        if !body.is_empty() {
            let body = String::from_utf8(body.to_vec()).unwrap();
            self.bodies.lock().unwrap().push(body);
        }
        match (asked.split(' ').next().unwrap(), path.as_str()) {
            ("GET", "/api/devices") => {
                let device = |id: &str, name: &str, platform: &str, booted, physical| json!({"id": id, "name": name, "platform": platform, "booted": booted, "physical": physical, "version": "27"});
                let running = self.running.lock().unwrap().clone();
                let mut emulators: Vec<_> = running
                    .iter()
                    .map(|(serial, avd)| device(serial, avd, "android", true, false))
                    .collect();
                if !running.values().any(|avd| *avd == "Pixel_9") {
                    emulators.push(device("Pixel_9", "Pixel_9", "android", false, false));
                }
                emulators.push(device(PHONE, "Phone", "android", true, true));
                let listed = json!({
                    "simulators": [device(SIM, "iPhone", "ios", !self.sim_off.load(Ordering::SeqCst), false)],
                    "emulators": emulators,
                    "errors": [],
                });
                answer(200, "application/json", listed.to_string())
            }
            ("POST", "/api/devices/boot") => {
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["name"], "Pixel_9");
                let serial = "emulator-5556";
                let mut running = self.running.lock().unwrap();
                running.insert(serial.into(), "Pixel_9");
                answer(200, "", json!({"ok": true, "serial": serial}).to_string())
            }
            ("POST", "/api/devices/shutdown") => {
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["platform"], "android");
                let serial = body["id"].as_str().unwrap();
                self.running.lock().unwrap().remove(serial);
                answer(200, "", json!({"ok": true}).to_string())
            }
            ("POST", "/vendor/serve-sim/grid/api/shutdown") => {
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["udid"], SIM);
                let was_on = !self.sim_off.swap(true, Ordering::SeqCst);
                answer(200, "", json!({"ok": was_on}).to_string())
            }
            ("POST", "/vendor/serve-sim/grid/api/start") => {
                answer(200, "", json!({"ok": true}).to_string())
            }
            ("POST", "/vendor/serve-sim/api/screenshot" | "/vendor/serve-emu/api/screenshot") => {
                if let Some(avd) = self.replaced_by.lock().unwrap().take() {
                    self.running.lock().unwrap().insert(EMU.into(), avd);
                }
                answer(200, "image/png", png())
            }
            ("GET", path) if path.contains("stream.") || path.ends_with("/events") => {
                // Never ends by itself, and sends more than any socket buffers.
                let live = Live::new(&self);
                let chunks = futures::stream::unfold(live, |live| async move {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    let chunk = Bytes::from(vec![b'v'; 64 * 1024]);
                    Some((Ok(Frame::data(chunk)), live))
                });
                let body = http_body_util::BodyExt::boxed(StreamBody::new(chunks));
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(body)
                    .unwrap()
            }
            _ => answer(200, "application/json", "{}"),
        }
    }

    async fn driver(self: Arc<Self>, request: Request<Incoming>) -> Answer {
        assert_eq!(request.uri().path(), "/rpc");
        let bearer = request.headers()["authorization"].to_str().unwrap();
        assert_eq!(bearer, format!("Bearer {SECRET}"));
        let body = request.into_body().collect().await.unwrap().to_bytes();
        let call: Value = serde_json::from_slice(&body).unwrap();
        let params = call["params"].clone();
        self.commands.lock().unwrap().push(params.clone());
        if params["command"] == "press" {
            self.presses.fetch_add(1, Ordering::SeqCst);
            let mut slow = self.slow.subscribe();
            slow.wait_for(|slow| !slow).await.unwrap();
        }
        let refused = params["positionals"][0] == "refuse";
        let result = if refused {
            let text = format!("typed refuse with {SECRET}");
            json!({"error": {"message": text, "data": {"code": "COMMAND_FAILED"}}})
        } else {
            json!({"result": {"ok": true, "data": {}}})
        };
        answer(200, "application/json", result.to_string())
    }

    /// The driver's commands so far, without the `close` that surrounds each action.
    fn take_commands(&self) -> Vec<Value> {
        let mut commands = std::mem::take(&mut *self.commands.lock().unwrap());
        for command in &commands {
            let device = command["session"].as_str().unwrap().replace("orbit-", "");
            if command["command"] != "close" {
                let selector = if device == SIM { "udid" } else { "serial" };
                assert_eq!(command["flags"][selector], device, "{command}");
            }
        }
        commands.retain(|command| command["command"] != "close");
        commands
    }

    /// The engine requests since the last call.
    fn take_asked(&self) -> Vec<String> {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.into_iter().map(|(asked, _)| asked).collect()
    }

    async fn until_live(&self, count: usize) {
        eventually(|| self.live.load(Ordering::SeqCst) == count).await;
    }

    fn reached(&self) -> usize {
        self.seen.lock().unwrap().len() + self.commands.lock().unwrap().len()
    }
}

async fn eventually(mut done: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("it never came to that");
}

pub(in crate::macos) struct Rig {
    mac: Arc<Mac>,
    tools: Arc<Tools>,
    ctx: context::MacContext,
    key: SigningKey,
    relay: SocketAddrV4,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn claims(scope: DeviceScope) -> DeviceClaims {
    NodeClaims {
        v: NODE_VERSION,
        target_node: "mini".into(),
        node: "laptop".into(),
        wireguard_ip: "127.0.0.1".into(),
        scope,
        iat: now(),
        exp: now() + remote_control::LIFETIME_SECS,
        jti: uuid::Uuid::new_v4().simple().to_string(),
    }
}

impl Rig {
    /// A Mac with ready tools behind a listening relay.
    async fn start(allow_agents: bool) -> Self {
        Self::start_behind(allow_agents, |_| Ok(())).await
    }

    /// As [`Self::start`], on a tunnel that `admits` speaks for.
    pub(in crate::macos) async fn start_behind(
        allow_agents: bool,
        admits: impl Fn(Ipv4Addr) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        let mac = Mac::new();
        let devices = mac.supervisor();
        let mut ctx = agent(&devices);
        ctx.remote_control = Arc::new(host_remote_control::Supervisor::new(
            mac.dir.path(),
            "mini",
            Arc::default(),
        ));
        let relay = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port().unwrap());
        let served = Relay::at(devices, Arc::clone(&ctx.remote_control), relay.port());
        tokio::spawn(served.run(admits));
        let rig = Self {
            mac,
            tools: Arc::default(),
            ctx,
            key: SigningKey::from_bytes(&[7; 32]),
            relay,
        };
        assert!(Socket::connect(relay).await.is_err(), "no identity yet");
        rig.order(true, allow_agents);
        rig.ctx.devices.supervise();
        let endpoints = Endpoints {
            engine: rig.tools.listen(Tools::engine).await,
            driver: rig.tools.listen(Tools::driver).await,
            driver_token: Zeroizing::new(SECRET.into()),
            processes: [1, 2],
        };
        rig.ctx.devices.endpoints.send_replace(Some(endpoints));
        rig.age(true);
        timeout(WAIT, async {
            while Socket::connect(relay).await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the relay listens");
        rig
    }

    /// The Hub's `devices.converge`.
    fn order(&self, enabled: bool, allow_agents: bool) {
        let mut order = order(enabled);
        order.settings.allow_agents = allow_agents;
        if let Some(identity) = &mut order.identity {
            identity.target.wireguard_ip = Ipv4Addr::LOCALHOST;
            identity.hub_key = self.key.verifying_key().to_bytes();
        }
        let done = orders::dispatch_order(&self.ctx, action::DEVICES_CONVERGE, &json!(order));
        assert!(done.ok, "{:?}", done.error);
    }

    /// Moves the start of the grants a minute back, so that a token issued now is certainly newer. With `all` false only
    /// the agents' grant moves, and what people hold open stays.
    fn age(&self, all: bool) {
        let earlier = |since: &mut SystemTime| *since -= Duration::from_secs(60);
        self.ctx.devices.access.send_modify(|access| {
            let access = access.as_mut().unwrap();
            access.agents_since.as_mut().map(earlier);
            if all {
                earlier(&mut access.since);
            }
        });
    }

    fn sign<S: Serialize>(&self, claims: &NodeClaims<S>) -> String {
        remote_control::encode_node(claims, |body| self.key.sign(body).to_bytes())
    }

    fn token(&self, scope: DeviceScope) -> String {
        self.sign(&claims(scope))
    }

    /// A token to look with, for one use.
    pub(in crate::macos) fn pass(&self) -> String {
        self.token(DeviceScope::Read)
    }

    /// The status that a viewer with `pass` gets, and how many requests reached the tools by then.
    pub(in crate::macos) async fn looks(&self, pass: &str) -> (u16, usize) {
        let (status, _) = self.send("GET", &health(SIM), pass).await;
        (status, self.tools.reached())
    }

    /// Opens the typed connection, as people and agents do. Answers whether the relay let it in.
    pub(in crate::macos) async fn opens_typed(&self) -> bool {
        self.socket("/v1/devices", &self.pass()).await.is_ok()
    }

    /// A video that somebody watches.
    pub(in crate::macos) async fn watches(&self) -> Socket {
        let path = format!("{HUB}/serve-sim/helper/{SIM}/stream.avcc");
        self.stream(&path, DeviceScope::Read).await
    }

    async fn request(&self, method: &str, path: &str, token: &str) -> Socket {
        self.request_with(method, path, token, "").await
    }

    async fn request_with(&self, method: &str, path: &str, token: &str, body: &str) -> Socket {
        let mut socket = Socket::connect(self.relay).await.unwrap();
        let upgrade = if path.contains("ws?") {
            "Upgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
        } else {
            ""
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: mini\r\nAuthorization: Bearer {token}\r\nCookie: a=1\r\nOrigin: http://page.test\r\nDPoP: proof\r\nAccept: x/y\r\nLast-Event-ID: 7\r\nX-Path: /etc\r\n{upgrade}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        socket
    }

    /// The status and the whole answer of a request that ends.
    async fn send(&self, method: &str, path: &str, token: &str) -> (u16, String) {
        self.send_with(method, path, token, "").await
    }

    async fn send_with(&self, method: &str, path: &str, token: &str, body: &str) -> (u16, String) {
        let mut socket = self.request_with(method, path, token, body).await;
        let mut bytes = Vec::new();
        timeout(WAIT, socket.read_to_end(&mut bytes))
            .await
            .expect("an answer")
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains(SECRET) && (token.is_empty() || !text.contains(token)));
        (text[9..12].parse().unwrap(), text)
    }

    /// Opens an endless stream and reads its first bytes.
    async fn stream(&self, path: &str, scope: DeviceScope) -> Socket {
        let mut socket = self.request("GET", path, &self.token(scope)).await;
        let mut head = [0; 512];
        socket.read_exact(&mut head).await.unwrap();
        assert!(head.starts_with(b"HTTP/1.1 200"), "{path}");
        socket
    }

    async fn socket(&self, path: &str, token: &str) -> Result<WebSocketStream<Socket>, u16> {
        let mut request = format!("ws://{}{path}", self.relay)
            .into_client_request()
            .unwrap();
        let bearer = format!("Bearer {token}").parse().unwrap();
        request.headers_mut().insert("authorization", bearer);
        let stream = Socket::connect(self.relay).await.unwrap();
        match client_async(request, stream).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(refused)) => {
                Err(refused.status().as_u16())
            }
            Err(err) => panic!("{err}"),
        }
    }

    async fn typed(&self, scope: DeviceScope) -> Typed {
        Typed(
            self.socket("/v1/devices", &self.token(scope))
                .await
                .unwrap(),
        )
    }

    fn drop_peer(&self) {
        let params = json!({"peer_ip": "127.0.0.1"});
        let done = orders::dispatch_order(&self.ctx, action::REMOTE_CONTROL_DROP_PEER, &params);
        assert!(done.ok, "{:?}", done.error);
    }
}

struct Typed(WebSocketStream<Socket>);

impl Typed {
    async fn say(&mut self, request: Value) {
        self.0
            .send(Message::text(request.to_string()))
            .await
            .unwrap();
    }

    async fn ask(&mut self, request: Value) -> Value {
        self.ask_within(request, WAIT).await
    }

    async fn ask_within(&mut self, request: Value, limit: Duration) -> Value {
        self.say(request).await;
        self.hear(limit).await
    }

    /// The next reply.
    async fn hear(&mut self, limit: Duration) -> Value {
        let reply = async {
            loop {
                match self.0.next().await.unwrap().unwrap() {
                    Message::Text(text) => return text,
                    Message::Ping(_) => {}
                    other => panic!("{other:?}"),
                }
            }
        };
        let text = timeout(limit, reply).await.unwrap();
        assert!(!text.contains(SECRET), "{text}");
        serde_json::from_str(text.as_str()).unwrap()
    }

    async fn session(&mut self, device: &str, start: bool) -> String {
        let opened = self
            .ask(json!({"op": "session", "device_id": device, "start": start}))
            .await;
        assert_eq!(opened["type"], "session", "{opened}");
        assert_eq!(
            (&opened["width"], &opened["height"]),
            (&json!(1206), &json!(2622))
        );
        opened["session_id"].as_str().unwrap().into()
    }

    async fn act(&mut self, session: &str, action: Value) -> Value {
        self.ask(json!({"op": "action", "session_id": session, "action": action}))
            .await
    }

    async fn ended(mut self) {
        let end = timeout(WAIT, self.0.next()).await.expect("it ends");
        assert!(!matches!(end, Some(Ok(_))), "{end:?}");
    }
}

/// Reads a stream until the relay ends it.
async fn ends(mut stream: Socket) {
    let mut buffer = vec![0; 1024 * 1024];
    timeout(WAIT, async {
        while stream.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
    })
    .await
    .expect("it ends");
}

fn failure(error: &str) -> Value {
    json!({"type": "error", "error": error})
}

fn health(device: &str) -> String {
    format!("{HUB}/serve-sim/helper/{device}/health")
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_admission_spends_a_token_on_one_of_many_requests() {
    let rig = Rig::start(false).await;
    let token = rig.token(DeviceScope::Read);
    let path = health(SIM);
    let answers = futures::future::join_all((0..24).map(|_| rig.send("GET", &path, &token))).await;
    let accepted = answers.iter().filter(|(status, _)| *status == 200).count();
    let replays = answers.iter().filter(|(status, _)| *status == 401).count();
    assert_eq!((accepted, replays), (1, 23));
    assert_eq!(rig.tools.reached(), 1);
    // Spent for every kind of connection.
    assert_eq!(rig.socket("/v1/devices", &token).await.err(), Some(401));

    let token = rig.token(DeviceScope::Read);
    let opened = futures::future::join_all((0..8).map(|_| rig.socket("/v1/devices", &token))).await;
    assert_eq!(opened.iter().filter(|socket| socket.is_ok()).count(), 1);
}

/// On one thread, so that its subscriber sees everything the relay logs.
#[tokio::test]
async fn devices_admission_refuses_tokens_not_meant_for_this_connection_and_logs_none() {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let written = log.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || written.clone())
            .finish(),
    );
    // With a single subscriber, a log line that another test's thread reaches first stays off for this one too.
    let _another = tracing::Dispatch::new(tracing_subscriber::registry());
    let rig = Rig::start(true).await;
    let valid = claims(DeviceScope::Operate);
    let changed = |change: fn(&mut DeviceClaims)| {
        let mut claims = claims(DeviceScope::Operate);
        change(&mut claims);
        rig.sign(&claims)
    };
    let other = SigningKey::from_bytes(&[8; 32]);
    let forged = remote_control::encode_node(&valid, |body| other.sign(body).to_bytes());
    let screen = rig.sign(&NodeClaims {
        v: NODE_VERSION,
        target_node: valid.target_node.clone(),
        node: valid.node.clone(),
        wireguard_ip: valid.wireguard_ip.clone(),
        scope: Scope::Control,
        iat: valid.iat,
        exp: valid.exp,
        jti: valid.jti.clone(),
    });
    let vm = remote_control::Claims {
        v: remote_control::VERSION,
        instance_id: 263,
        node: valid.node.clone(),
        wireguard_ip: valid.wireguard_ip.clone(),
        scope: Scope::Control,
        iat: valid.iat,
        exp: valid.exp,
        jti: valid.jti.clone(),
    };
    let refused = [
        ("missing", String::new()),
        ("malformed", "synthetic-garbage".into()),
        ("signed by another key", forged),
        (
            "another Mac's",
            changed(|c| c.target_node = "studio".into()),
        ),
        (
            "another viewer's",
            changed(|c| c.wireguard_ip = "10.44.0.13".into()),
        ),
        (
            "expired",
            changed(|c| c.exp = now() - remote_control::CLOCK_SKEW_SECS - 1),
        ),
        ("older than the grant", changed(|c| c.iat = now() - 90)),
        ("for a screen", screen),
        (
            "for a VM",
            remote_control::encode(&vm, |body| rig.key.sign(body).to_bytes()),
        ),
    ];
    for (which, token) in &refused {
        let (status, text) = rig.send("GET", &health(SIM), token).await;
        assert_eq!(status, 401, "{which}");
        assert!(text.ends_with(r#"{"error":{"code":"devices.token_refused"}}"#));
        assert_eq!(rig.socket("/v1/devices", token).await.err(), Some(401));
    }
    assert_eq!(rig.tools.reached(), 0);

    let valid = rig.sign(&valid);
    assert_eq!(rig.send("GET", &health(SIM), &valid).await.0, 200);
    let mut typed = rig.typed(DeviceScope::Agent).await;
    let session = typed.session(EMU, false).await;
    let refuse = json!({"type": "text", "text": "refuse"});
    assert_eq!(typed.act(&session, refuse).await, failure("failed"));

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("it names another viewer") && log.contains("COMMAND_FAILED"));
    for (which, token) in &refused {
        assert!(token.is_empty() || !log.contains(token), "{which}");
    }
    assert!(!log.contains(&valid) && !log.contains(SECRET));
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_admission_holds_each_scope_to_its_own_requests() {
    let rig = Rig::start(false).await;
    let input = format!("{HUB}/serve-emu/ws?device={EMU}");
    let tuning = format!("{HUB}/serve-emu/api/stream-mode?device={EMU}");
    // Watching gives no input, and the refused token still works for watching.
    let token = rig.token(DeviceScope::Read);
    assert_eq!(rig.socket(&input, &token).await.err(), Some(403));
    assert_eq!(rig.send("PUT", &tuning, &token).await.0, 403);
    assert_eq!(rig.tools.reached(), 0);
    assert_eq!(rig.send("GET", &tuning, &token).await.0, 200);
    let mut reader = rig.typed(DeviceScope::Read).await;
    let session = reader.session(SIM, false).await;
    let tap = json!({"type": "tap", "x": 1, "y": 2});
    assert_eq!(reader.act(&session, tap).await, failure("scope_required"));
    let start = json!({"op": "session", "device_id": "Pixel_9", "start": true});
    assert_eq!(reader.ask(start).await, failure("scope_required"));
    assert!(rig.tools.take_commands().is_empty());

    // Agents are off, then on. Even then they get the typed connection only.
    let agent = rig.token(DeviceScope::Agent);
    assert_eq!(rig.socket("/v1/devices", &agent).await.err(), Some(403));
    rig.order(true, true);
    rig.age(false);
    let agent = rig.token(DeviceScope::Agent);
    assert!(rig.socket("/v1/devices", &agent).await.is_ok());
    let before = rig.tools.reached();
    for path in [&input, &tuning, &health(SIM)] {
        let agent = rig.token(DeviceScope::Agent);
        assert_eq!(rig.send("GET", path, &agent).await.0, 403, "{path}");
    }
    assert_eq!(rig.tools.reached(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_passes_video_events_and_input_of_both_platforms() {
    let rig = Rig::start(false).await;
    for path in [
        format!("{HUB}/serve-sim/helper/{SIM}/stream.mjpeg?wsTicket=synthetic-ticket&hostId=mini"),
        format!("{HUB}/serve-sim/helper/{SIM}/stream.avcc"),
        format!("{HUB}/serve-sim/helper/{SIM}/panel/3/stream.avcc"),
        format!("{HUB}/serve-sim/api/event-log/events?device={SIM}&limit=100"),
    ] {
        drop(rig.stream(&path, DeviceScope::Read).await);
        let (asked, _) = rig.tools.seen.lock().unwrap().last().unwrap().clone();
        let expected = path.replace("/api/device-hub", "");
        let expected = expected.split("?wsTicket").next().unwrap();
        assert_eq!(asked, format!("GET {expected}"));
    }
    // A client that leaves lets go of the engine's stream.
    rig.tools.until_live(0).await;

    for path in [
        format!("{HUB}/serve-sim/helper/ws?device={SIM}"),
        format!("{HUB}/serve-emu/ws?device={EMU}&frame-meta=1"),
    ] {
        let token = rig.token(DeviceScope::Operate);
        let mut socket = rig.socket(&path, &token).await.unwrap();
        let video = socket.next().await.unwrap().unwrap();
        assert_eq!(video, Message::binary(vec![0x83]));
        for input in [
            Message::binary(b"\x04{\"button\":\"home\"}".to_vec()),
            Message::text(r#"{"type":"tap","x":0.5,"y":0.5}"#),
        ] {
            socket.send(input.clone()).await.unwrap();
            assert_eq!(socket.next().await.unwrap().unwrap(), input);
            assert_eq!(rig.tools.input.lock().unwrap().last(), Some(&input));
        }
    }

    let token = rig.token(DeviceScope::Read);
    let path = format!("{HUB}/serve-emu/api/screenshot?device={EMU}");
    let (status, text) = rig.send("POST", &path, &token).await;
    assert_eq!(status, 200);
    assert!(text.contains("cache-control: no-store, no-transform"));
    assert!(!text.contains("set-cookie"));
    for (asked, headers) in rig.tools.seen.lock().unwrap().iter() {
        assert!(!asked.contains("synthetic-ticket") && !asked.contains("hostId"));
        for private in [
            "authorization",
            "cookie",
            "origin",
            "dpop",
            "accept",
            "last-event-id",
            "x-path",
        ] {
            assert!(!headers.contains_key(private), "{private} in {asked}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_refuses_every_other_method_path_and_device() {
    let rig = Rig::start(false).await;
    let sim = format!("device={SIM}");
    let emu = format!("device={EMU}");
    for (status, method, path) in [
        (404, "GET", "/".to_owned()),
        (404, "GET", "/api/devices".into()),
        (404, "POST", format!("/api/devices/boot?{sim}")),
        (404, "GET", format!("{HUB}?{sim}")),
        (404, "GET", format!("{HUB}/serve-sim/exec-ws?{sim}")),
        (404, "POST", format!("{HUB}/serve-sim/exec?{sim}")),
        (404, "POST", format!("{HUB}/serve-sim/grid/api/start?{sim}")),
        (
            404,
            "POST",
            format!("{HUB}/serve-emu/api/apps/install?{emu}"),
        ),
        (404, "POST", format!("{HUB}/serve-emu/webrtc/offer?{emu}")),
        (
            404,
            "GET",
            format!("{HUB}/serve-sim/helper/{SIM}/webrtc/offer"),
        ),
        (404, "GET", format!("{HUB}/serve-sim//api?{sim}")),
        (404, "GET", format!("{HUB}/serve-sim/%61pi?{sim}")),
        (404, "GET", format!("/v1/devices/?{sim}")),
        (405, "POST", format!("{HUB}/serve-sim/helper/{SIM}/ax")),
        (
            405,
            "DELETE",
            format!("{HUB}/serve-sim/api/event-log?{sim}"),
        ),
        (405, "POST", format!("{HUB}/serve-emu/ws?{emu}")),
        (400, "GET", format!("{HUB}/serve-sim/helper/%2e%2e/config")),
        (400, "GET", format!("{HUB}/serve-sim/helper/../config")),
        (
            400,
            "GET",
            format!("{HUB}/serve-sim/helper/{SIM}/config?device=other"),
        ),
        (400, "GET", format!("{HUB}/serve-emu/api")),
        (400, "GET", format!("{HUB}/serve-emu/api?device={PHONE}")),
        (
            400,
            "GET",
            format!("{HUB}/serve-emu/api?{emu}&dev%69ce={PHONE}"),
        ),
        (400, "GET", format!("{HUB}/serve-emu/ws?device={PHONE}")),
        // The typed connection is a WebSocket and nothing else.
        (400, "GET", "/v1/devices".into()),
    ] {
        let token = rig.token(DeviceScope::Operate);
        assert_eq!(
            rig.send(method, &path, &token).await.0,
            status,
            "{method} {path}"
        );
    }
    assert_eq!(rig.tools.reached(), 0);
    // A platform without its SDK serves nothing, and the other one goes on.
    rig.ctx.devices.update(|snapshot| {
        snapshot.platforms.android = Some(Status::AndroidSdkMissing);
    });
    let token = rig.token(DeviceScope::Read);
    let path = format!("{HUB}/serve-emu/health?{emu}");
    assert_eq!(rig.send("GET", &path, &token).await.0, 503);
    let mut typed = rig.typed(DeviceScope::Operate).await;
    let open = json!({"op": "session", "device_id": EMU});
    assert_eq!(typed.ask(open).await, failure("platform_unavailable"));
    typed.session(SIM, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_runs_typed_operations_on_the_selected_device() {
    let rig = Rig::start(true).await;
    let mut agent = rig.typed(DeviceScope::Agent).await;
    let listed = agent.ask(json!({"op": "inventory"})).await;
    let device = |id: &str, name: &str, platform: &str, running: bool| json!({"id": id, "name": name, "platform": platform, "running": running});
    // The phone on a cable is not offered.
    let expected = json!([
        device(SIM, "iPhone", "ios", true),
        device(EMU, "Pixel_8", "android", true),
        device("Pixel_9", "Pixel_9", "android", false)
    ]);
    assert_eq!(listed, json!({"type": "inventory", "devices": expected}));
    for (request, error) in [
        (
            json!({"op": "session", "device_id": PHONE}),
            "device_not_found",
        ),
        (
            json!({"op": "session", "device_id": "Pixel_9"}),
            "device_stopped",
        ),
        (json!({"op": "exec", "cmd": "id"}), "invalid"),
    ] {
        assert_eq!(agent.ask(request).await, failure(error));
    }

    let ios = agent.session(SIM, false).await;
    let prepared = rig.tools.take_commands();
    assert_eq!(prepared[1]["positionals"], json!(["ios-runner"]));
    let android = agent.session("Pixel_9", true).await;
    let done = json!({"type": "done"});
    // What each action becomes, after the `open` that selects the device.
    let shown = |commands: Vec<Value>| -> Vec<Value> {
        assert_eq!(commands[0]["command"], "open");
        let show = |c: &Value| json!([c["command"], c["positionals"], c["input"]]);
        commands[1..].iter().map(show).collect()
    };
    let swipe = json!({"type": "swipe", "from_x": 300, "from_y": 900, "to_x": 300, "to_y": 600, "duration_ms": 250});
    let pan = |x: f64, y: f64, dy: f64| json!({"kind": "pan", "origin": {"x": x, "y": y}, "delta": {"x": 0.0, "y": dy}, "durationMs": 250});
    let tap = json!({"type": "tap", "x": 300, "y": 600});
    for (session, action, commands) in [
        // Pixels become points on iOS and stay pixels on Android.
        (&ios, tap.clone(), json!([["press", ["100", "200"], null]])),
        (&android, tap, json!([["press", ["300", "600"], null]])),
        (
            &ios,
            swipe.clone(),
            json!([["gesture", [], pan(100.0, 300.0, -100.0)]]),
        ),
        (
            &android,
            swipe,
            json!([["gesture", [], pan(300.0, 900.0, -300.0)]]),
        ),
        (
            &ios,
            json!({"type": "text", "text": "@e1 héllo"}),
            json!([["type", ["@"], null], ["type", ["e1 héllo"], null]]),
        ),
        (
            &ios,
            json!({"type": "button", "button": "home"}),
            json!([["home", [], null]]),
        ),
        (
            &android,
            json!({"type": "button", "button": "back"}),
            json!([["back", [], null]]),
        ),
        (
            &android,
            json!({"type": "button", "button": "lock"}),
            json!([["hardware-button", ["power"], null]]),
        ),
    ] {
        assert_eq!(agent.act(session, action).await, done);
        assert_eq!(json!(shown(rig.tools.take_commands())), commands);
    }
    let launch = |app: &str| json!({"type": "launch", "app_id": app});
    assert_eq!(agent.act(&ios, launch("com.example.App-1")).await, done);
    let opened = rig.tools.take_commands();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0]["positionals"], json!(["com.example.App-1"]));
    for app in [
        "https://example.com",
        "example.com/a",
        "../x.app",
        "Settings",
        "-a.b",
        "a..b",
    ] {
        assert_eq!(
            agent.act(&ios, launch(app)).await,
            failure("invalid"),
            "{app}"
        );
    }
    // The driver cannot lock a simulator, so the press goes to the engine's input socket of this one.
    let button = |button: &str| json!({"type": "button", "button": button});
    assert_eq!(agent.act(&ios, button("lock")).await, done);
    let pressed = std::mem::take(&mut *rig.tools.input.lock().unwrap());
    let expected = Message::binary(b"\x04{\"button\":\"lock\"}".to_vec());
    assert_eq!(pressed, [expected]);
    let (asked, _) = rig.tools.seen.lock().unwrap().last().unwrap().clone();
    let socket = format!("GET /vendor/serve-sim/helper/ws?device={SIM}");
    assert_eq!(asked, socket);
    // Back is Android's alone.
    assert_eq!(agent.act(&ios, button("back")).await, failure("failed"));
    assert!(rig.tools.take_commands().is_empty());

    for (_, headers) in rig.tools.seen.lock().unwrap().iter() {
        assert!(!headers.contains_key("authorization"));
    }
    rig.tools.take_asked();
    let shot = agent
        .ask(json!({"op": "screenshot", "session_id": android}))
        .await;
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png());
    assert_eq!(shot, json!({"type": "screenshot", "png": encoded}));
    // One picture, of the selected device, between two looks at which one has its serial.
    let listed = "GET /api/devices";
    let shown = "POST /vendor/serve-emu/api/screenshot?device=emulator-5556";
    assert_eq!(rig.tools.take_asked(), [listed, shown, listed]);

    // Another connection cannot use this one's sessions, whoever holds it.
    let before = rig.tools.reached();
    for scope in [DeviceScope::Agent, DeviceScope::Operate] {
        let mut other = rig.typed(scope).await;
        for request in [
            json!({"op": "action", "session_id": ios, "action": launch("a.b")}),
            json!({"op": "screenshot", "session_id": ios}),
            json!({"op": "close", "session_id": ios}),
        ] {
            assert_eq!(other.ask(request).await, failure("session_not_found"));
        }
    }
    assert_eq!(rig.tools.reached(), before);
    let close = json!({"op": "close", "session_id": ios});
    assert_eq!(agent.ask(close.clone()).await, done);
    assert_eq!(agent.ask(close).await, failure("session_not_found"));
    // The driver's bearer went to the driver alone.
    for (_, headers) in rig.tools.seen.lock().unwrap().iter() {
        assert!(!headers.contains_key("authorization"));
    }
}

/// The Hub's clock may run ahead by the whole allowance, and its times are whole seconds.
#[tokio::test(flavor = "multi_thread")]
async fn devices_admission_refuses_every_token_that_may_predate_its_grant() {
    let rig = Rig::start(true).await;
    let issued = |scope, iat: i64| {
        let mut claims = claims(scope);
        (claims.iat, claims.exp) = (iat, iat + remote_control::LIFETIME_SECS);
        rig.sign(&claims)
    };
    // Issued before agents go off, by a Hub that is ahead, and used after they are on again.
    let ahead = [0, 1, 3, remote_control::CLOCK_SKEW_SECS]
        .map(|ahead| issued(DeviceScope::Agent, now() + ahead));
    rig.order(true, false);
    rig.order(true, true);
    for token in &ahead {
        assert_eq!(rig.socket("/v1/devices", token).await.err(), Some(401));
    }
    let since = |devices: &Supervisor| {
        let access = devices.access.borrow().clone().unwrap();
        let unix = |since: SystemTime| since.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        [access.since, access.agents_since.unwrap()].map(|since| unix(since).as_secs() as i64)
    };
    let [_, agents] = since(&rig.ctx.devices);
    let last = agents + remote_control::CLOCK_SKEW_SECS;
    let token = issued(DeviceScope::Agent, last);
    assert_eq!(rig.socket("/v1/devices", &token).await.err(), Some(401));
    let token = issued(DeviceScope::Agent, last + 1);
    assert!(rig.socket("/v1/devices", &token).await.is_ok());

    // A new Agent process does not know which tokens the last one accepted.
    let spent = issued(DeviceScope::Read, now() + remote_control::CLOCK_SKEW_SECS);
    assert_eq!(rig.send("GET", &health(SIM), &spent).await.0, 200);
    let devices = rig.mac.supervisor();
    devices.settle(&mut devices.progress(), None).unwrap();
    devices
        .endpoints
        .send_replace(rig.ctx.devices.endpoints.borrow().clone());
    let relay = Relay::at(
        Arc::clone(&devices),
        Arc::clone(&rig.ctx.remote_control),
        free_port().unwrap(),
    );
    let read = |token: &str| {
        relay
            .admit(Some(token), Ipv4Addr::LOCALHOST, Need::Watch)
            .is_ok()
    };
    assert!(!read(&spent));
    let [people, _] = since(&devices);
    let last = people + remote_control::CLOCK_SKEW_SECS;
    assert!(!read(&issued(DeviceScope::Read, last)));
    assert!(read(&issued(DeviceScope::Read, last + 1)));
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_writes_the_engines_requests_from_known_fields_alone() {
    let rig = Rig::start(false).await;
    let extra = "access_token=synthetic-secret&url=http://page.test&path=/etc/passwd&output=x";
    let junk = r#"{"automation":true,"path":"/etc/passwd","access_token":"synthetic-secret"}"#;
    let mode = r#"{"mode":"grpc-screenshot","encoder":"hardware","inputSource":"grpc","url":"http://page.test","access_token":"synthetic-secret"}"#;
    let settings = r#"{"h264Fps":30,"maxDimension":720,"path":"/etc/passwd"}"#;
    let fold = r#"{"hingeAngle":90.5,"cmd":"synthetic-secret"}"#;
    for (method, path, body, expected, known) in [
        (
            "POST",
            format!("serve-sim/api/screenshot?{extra}&device={SIM}"),
            junk,
            format!("serve-sim/api/screenshot?device={SIM}"),
            None,
        ),
        (
            "GET",
            format!("serve-sim/helper/{SIM}/config?{extra}"),
            junk,
            format!("serve-sim/helper/{SIM}/config"),
            None,
        ),
        (
            "GET",
            format!("serve-sim/api/event-log?{extra}&limit=5&since=2&device={SIM}"),
            "",
            format!("serve-sim/api/event-log?device={SIM}&limit=5&since=2"),
            None,
        ),
        (
            "POST",
            format!("serve-emu/api/screenshot?device={EMU}&{extra}&limit=5"),
            junk,
            format!("serve-emu/api/screenshot?device={EMU}"),
            None,
        ),
        (
            "PUT",
            format!("serve-emu/api/stream-mode?device={EMU}&{extra}"),
            mode,
            format!("serve-emu/api/stream-mode?device={EMU}"),
            Some(r#"{"mode":"grpc-screenshot","encoder":"hardware","inputSource":"grpc"}"#),
        ),
        (
            "PATCH",
            format!("serve-emu/api/stream-settings?device={EMU}"),
            settings,
            format!("serve-emu/api/stream-settings?device={EMU}"),
            Some(r#"{"maxDimension":720,"h264Fps":30}"#),
        ),
        (
            "POST",
            format!("serve-emu/api/fold?device={EMU}"),
            fold,
            format!("serve-emu/api/fold?device={EMU}"),
            Some(r#"{"hingeAngle":90.5}"#),
        ),
    ] {
        let token = rig.token(DeviceScope::Operate);
        let path = format!("{HUB}/{path}");
        assert_eq!(rig.send_with(method, &path, &token, body).await.0, 200);
        let (asked, headers) = rig.tools.seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(asked, format!("{method} /vendor/{expected}"));
        let sent = std::mem::take(&mut *rig.tools.bodies.lock().unwrap());
        assert_eq!(sent, known.into_iter().collect::<Vec<_>>(), "{asked}");
        let names = headers.keys().map(hyper::header::HeaderName::as_str);
        let allowed = ["host", "content-type", "content-length"];
        assert!(names.into_iter().all(|name| allowed.contains(&name)));
    }
    // A value or a body that is not what the engine takes goes nowhere.
    let reached = rig.tools.reached();
    for (method, path, body) in [
        (
            "GET",
            format!("serve-sim/api/event-log?device={SIM}&limit=/etc"),
            "",
        ),
        (
            "PUT",
            format!("serve-emu/api/stream-mode?device={EMU}"),
            r#"{"mode":"/bin/sh"}"#,
        ),
        (
            "POST",
            format!("serve-emu/api/fold?device={EMU}"),
            "hingeAngle",
        ),
    ] {
        let token = rig.token(DeviceScope::Operate);
        let path = format!("{HUB}/{path}");
        assert_eq!(
            rig.send_with(method, &path, &token, body).await.0,
            400,
            "{path}"
        );
    }
    assert_eq!(rig.tools.reached(), reached);
}

fn tap(session: &str) -> Value {
    json!({"op": "action", "session_id": session, "action": {"type": "tap", "x": 1, "y": 2}})
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_drops_waiting_input_when_its_client_leaves() {
    let rig = Rig::start(true).await;
    let done = json!({"type": "done"});
    let mut busy = rig.typed(DeviceScope::Operate).await;
    let session = busy.session(EMU, false).await;
    rig.tools.slow.send_replace(true);
    busy.say(tap(&session)).await;
    eventually(|| rig.tools.presses.load(Ordering::SeqCst) == 1).await;
    // One client says goodbye, as the Linux door does, and one is just gone.
    for polite in [true, false] {
        let mut leaving = rig.typed(DeviceScope::Agent).await;
        let waiting = leaving.session(EMU, false).await;
        leaving.say(tap(&waiting)).await;
        if polite {
            leaving.0.close(None).await.unwrap();
            leaving.ended().await;
        }
    }
    // Actions take turns in order: once this one, behind both, is done, theirs would have run.
    let mut after = rig.typed(DeviceScope::Operate).await;
    let behind = after.session(EMU, false).await;
    after.say(json!({"op": "action", "session_id": behind, "action": {"type": "button", "button": "home"}})).await;
    rig.tools.slow.send_replace(false);
    assert_eq!(busy.hear(WAIT).await, done);
    assert_eq!(after.hear(WAIT).await, done);
    assert_eq!(rig.tools.presses.load(Ordering::SeqCst), 1);

    // A client that leaves during its own action ends that too, and the device is free again.
    rig.tools.slow.send_replace(true);
    busy.say(tap(&session)).await;
    eventually(|| rig.tools.presses.load(Ordering::SeqCst) == 2).await;
    drop(busy);
    let home = json!({"type": "button", "button": "home"});
    assert_eq!(after.act(&behind, home).await, done);
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_never_uses_another_emulator_on_a_reused_serial() {
    let rig = Rig::start(false).await;
    let mut typed = rig.typed(DeviceScope::Operate).await;
    let session = typed.session(EMU, false).await;
    let shot = |session: &str| json!({"op": "screenshot", "session_id": session});
    assert_eq!(typed.ask(shot(&session)).await["type"], "screenshot");
    // One action waits behind another while the emulator is replaced.
    let mut busy = rig.typed(DeviceScope::Operate).await;
    let first = busy.session(EMU, false).await;
    rig.tools.slow.send_replace(true);
    busy.say(tap(&first)).await;
    eventually(|| rig.tools.presses.load(Ordering::SeqCst) == 1).await;
    typed.say(tap(&session)).await;
    let start = |avd: &'static str| rig.tools.running.lock().unwrap().insert(EMU.into(), avd);
    start("Pixel_7");
    rig.tools.slow.send_replace(false);
    assert_eq!(busy.hear(WAIT).await, json!({"type": "done"}));
    let stopped = failure("device_stopped");
    assert_eq!(typed.hear(WAIT).await, stopped);
    assert_eq!(rig.tools.presses.load(Ordering::SeqCst), 1);
    rig.tools.take_commands();
    // Neither a capture nor any other action of the old session reaches the new emulator.
    rig.tools.take_asked();
    assert_eq!(typed.ask(shot(&session)).await, stopped);
    assert_eq!(rig.tools.take_asked(), ["GET /api/devices"]);
    let launch = json!({"type": "launch", "app_id": "com.example.app"});
    assert_eq!(typed.act(&session, launch.clone()).await, stopped);
    assert!(rig.tools.take_commands().is_empty());
    let chosen = typed.session(EMU, false).await;
    let done = json!({"type": "done"});
    assert_eq!(typed.act(&chosen, launch).await, done);
    // One that takes the serial during a capture stays out of the reply.
    *rig.tools.replaced_by.lock().unwrap() = Some("Pixel_8");
    assert_eq!(typed.ask(shot(&chosen)).await, stopped);
    // A serial without a name identifies nothing.
    rig.tools.running.lock().unwrap().insert(EMU.into(), EMU);
    let open = json!({"op": "session", "device_id": EMU});
    assert_eq!(typed.ask(open).await, failure("failed"));
}

/// Powers off exactly the running device a person means, and answers once it stopped.
#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_powers_off_the_named_device_for_people_only() {
    let rig = Rig::start(true).await;
    let off = |id: &str, name: &str| json!({"op": "shutdown", "device_id": id, "name": name});
    for scope in [DeviceScope::Read, DeviceScope::Agent] {
        let refused = rig.typed(scope).await.ask(off(SIM, "iPhone")).await;
        assert_eq!(refused, failure("scope_required"));
    }
    assert_eq!(rig.tools.reached(), 0, "nothing was asked of the engine");

    let mut typed = rig.typed(DeviceScope::Operate).await;
    // Another virtual device has the serial by now, an unread name stands for none, and a phone is not Orbit's.
    for (id, name) in [(EMU, "Pixel_9"), (PHONE, "Phone"), (SIM, "iPad")] {
        assert_eq!(typed.ask(off(id, name)).await, failure("device_not_found"));
    }
    rig.tools.running.lock().unwrap().insert(EMU.into(), EMU);
    assert_eq!(typed.ask(off(EMU, EMU)).await, failure("failed"));
    rig.tools
        .running
        .lock()
        .unwrap()
        .insert(EMU.into(), "Pixel_8");
    rig.tools.take_asked();

    let done = json!({"type": "done"});
    assert_eq!(typed.ask(off(EMU, "Pixel_8")).await, done);
    assert!(!rig.tools.running.lock().unwrap().contains_key(EMU));
    assert_eq!(typed.ask(off(SIM, "iPhone")).await, done);
    let asked = rig.tools.take_asked();
    let shutdowns: Vec<_> = asked
        .iter()
        .filter(|asked| asked.contains("shutdown"))
        .collect();
    assert_eq!(
        shutdowns,
        [
            "POST /api/devices/shutdown",
            "POST /vendor/serve-sim/grid/api/shutdown"
        ]
    );
    assert_eq!(
        typed.ask(off(SIM, "iPhone")).await,
        failure("device_stopped")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_ends_sessions_when_launchd_restarts_the_engine_on_its_port() {
    let rig = Rig::start(false).await;
    let pass = || {
        let (mac, devices) = (Arc::clone(&rig.mac), Arc::clone(&rig.ctx.devices));
        async move {
            tokio::task::spawn_blocking(move || mac.pass(&devices, 5))
                .await
                .unwrap();
        }
    };
    // The supervisor's own probe names the services from here on.
    pass().await;
    let before = endpoints(&rig.ctx.devices).unwrap();
    let mut typed = rig.typed(DeviceScope::Operate).await;
    pass().await;
    assert_eq!(
        typed.ask(json!({"op": "nothing"})).await,
        failure("invalid")
    );
    rig.mac.state().services.get_mut(job::ENGINE).unwrap().0 = 4242;
    pass().await;
    let after = endpoints(&rig.ctx.devices).unwrap();
    assert_eq!((before.engine, before.driver), (after.engine, after.driver));
    typed.ended().await;
    assert!(
        rig.typed(DeviceScope::Operate)
            .await
            .0
            .close(None)
            .await
            .is_ok()
    );
}

/// Every kind of open connection, each of which must end.
struct Open {
    video: Socket,
    /// A viewer that stopped reading.
    stalled: Socket,
    input: WebSocketStream<Socket>,
    typed: Typed,
}

impl Open {
    async fn on(rig: &Rig) -> Self {
        let video = format!("{HUB}/serve-sim/helper/{SIM}/stream.mjpeg");
        let input = format!("{HUB}/serve-emu/ws?device={EMU}");
        let open = Self {
            video: rig.stream(&video, DeviceScope::Read).await,
            stalled: rig.stream(&video, DeviceScope::Read).await,
            input: rig
                .socket(&input, &rig.token(DeviceScope::Operate))
                .await
                .unwrap(),
            typed: rig.typed(DeviceScope::Operate).await,
        };
        rig.tools.until_live(3).await;
        open
    }

    async fn end(mut self, rig: &Rig) {
        // The engine loses all three, also the one nobody reads.
        rig.tools.until_live(0).await;
        ends(self.video).await;
        self.typed.ended().await;
        while let Some(Ok(_)) = timeout(WAIT, self.input.next()).await.expect("it ends") {}
        drop(self.stalled);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_ends_agents_alone_then_everyone_with_simulators_off() {
    let rig = Rig::start(true).await;
    let screen = (
        rig.ctx.remote_control.digest(),
        rig.ctx.remote_control.status(),
    );
    let mut open = Open::on(&rig).await;
    let mut agent = rig.typed(DeviceScope::Agent).await;
    let session = agent.session(EMU, false).await;
    let unspent = rig.token(DeviceScope::Agent);
    // An action the driver has not answered, and one behind it.
    rig.tools.slow.send_replace(true);
    agent.say(tap(&session)).await;
    eventually(|| rig.tools.presses.load(Ordering::SeqCst) == 1).await;
    let mut second = rig.typed(DeviceScope::Agent).await;
    let other = second.session(EMU, false).await;
    second.say(tap(&other)).await;

    rig.order(true, false);
    agent.ended().await;
    second.ended().await;
    assert_eq!(rig.socket("/v1/devices", &unspent).await.err(), Some(403));
    // The device is free again for a person, and the waiting action never ran.
    rig.tools.slow.send_replace(false);
    let session = open.typed.session(EMU, false).await;
    let done = open
        .typed
        .act(&session, json!({"type": "button", "button": "home"}))
        .await;
    assert_eq!(done, json!({"type": "done"}));
    assert_eq!(rig.tools.presses.load(Ordering::SeqCst), 1);
    let last = rig.tools.commands.lock().unwrap().last().unwrap().clone();
    assert_eq!(last["command"], "close");
    let input = Message::text(r#"{"type":"home"}"#);
    open.input.next().await.unwrap().unwrap();
    open.input.send(input.clone()).await.unwrap();
    assert_eq!(open.input.next().await.unwrap().unwrap(), input);
    assert_eq!(rig.tools.live.load(Ordering::SeqCst), 3);

    rig.order(false, false);
    open.end(&rig).await;
    timeout(WAIT, async {
        while Socket::connect(rig.relay).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing listens with Simulators off");
    let now = (
        rig.ctx.remote_control.digest(),
        rig.ctx.remote_control.status(),
    );
    assert_eq!(now, screen, "Screen is another service");
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_ends_a_dropped_viewer_and_refuses_it() {
    let rig = Rig::start(false).await;
    let open = Open::on(&rig).await;
    let unspent = rig.token(DeviceScope::Operate);
    rig.drop_peer();
    open.end(&rig).await;
    // Also with a token the Hub would sign after the drop, and after this Agent restarts.
    for token in [unspent, rig.token(DeviceScope::Operate)] {
        assert_eq!(rig.send("GET", &health(SIM), &token).await.0, 401);
    }
    let restarted =
        host_remote_control::Supervisor::new(rig.mac.dir.path(), "mini", Arc::default());
    let refusals = restarted.refusals().unwrap();
    assert!(refusals.borrow().contains_key(&Ipv4Addr::LOCALHOST));
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_relay_ends_streams_at_logout() {
    let rig = Rig::start(false).await;
    let open = Open::on(&rig).await;
    rig.mac.state().console = LOGIN_WINDOW;
    let (mac, devices) = (Arc::clone(&rig.mac), Arc::clone(&rig.ctx.devices));
    tokio::task::spawn_blocking(move || mac.pass(&devices, 5))
        .await
        .unwrap();
    open.end(&rig).await;
    let token = rig.token(DeviceScope::Read);
    assert_eq!(rig.send("GET", &health(SIM), &token).await.0, 503);
}

/// The pinned tools behind the relay. Needs both running for this user, with a booted simulator: its UDID in
/// `ORBIT_TEST_DEVICE_SIMULATOR`, the engine's port in `ORBIT_TEST_DEVICE_ENGINE` and the driver's `daemon.json` in
/// `ORBIT_TEST_DEVICE_DRIVER`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the pinned device tools and a booted simulator"]
async fn live_devices_relay_serves_a_simulator() {
    let setting = |name: &str| std::env::var(name).unwrap();
    let sim = setting("ORBIT_TEST_DEVICE_SIMULATOR");
    let daemon = fs::read(setting("ORBIT_TEST_DEVICE_DRIVER")).unwrap();
    let daemon: job::Daemon = serde_json::from_slice(&daemon).unwrap();
    let loopback = |port| SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let rig = Rig::start(true).await;
    rig.ctx.devices.endpoints.send_replace(Some(Endpoints {
        engine: loopback(setting("ORBIT_TEST_DEVICE_ENGINE").parse().unwrap()),
        driver: loopback(daemon.http_port),
        driver_token: daemon.token,
        processes: [1, daemon.pid],
    }));
    let mut typed = rig.typed(DeviceScope::Agent).await;
    let done = json!({"type": "done"});
    let open = json!({"op": "session", "device_id": sim});
    let opened = typed.ask_within(open, Duration::from_secs(240)).await;
    let session = opened["session_id"].as_str().expect("a session").to_owned();
    let middle = [&opened["width"], &opened["height"]].map(|side| side.as_u64().unwrap() / 2);
    for action in [
        json!({"type": "launch", "app_id": "com.apple.Preferences"}),
        json!({"type": "swipe", "from_x": middle[0], "from_y": middle[1], "to_x": middle[0], "to_y": middle[1] / 2, "duration_ms": 300}),
        json!({"type": "tap", "x": middle[0], "y": middle[1]}),
        json!({"type": "button", "button": "home"}),
        json!({"type": "button", "button": "lock"}),
    ] {
        let act = json!({"op": "action", "session_id": session, "action": action});
        assert_eq!(typed.ask_within(act, WAIT * 6).await, done, "{action}");
    }
    let shot = json!({"op": "screenshot", "session_id": session});
    assert_eq!(typed.ask_within(shot, WAIT * 3).await["type"], "screenshot");

    let video = format!("{HUB}/serve-sim/helper/{sim}/stream.mjpeg");
    let events = format!("{HUB}/serve-sim/api/event-log/events?device={sim}");
    let video = rig.stream(&video, DeviceScope::Read).await;
    let mut events = rig
        .request("GET", &events, &rig.token(DeviceScope::Read))
        .await;
    let mut head = [0; 15];
    events.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200 OK");
    let input = format!("{HUB}/serve-sim/helper/ws?device={sim}");
    let mut input = rig
        .socket(&input, &rig.token(DeviceScope::Operate))
        .await
        .unwrap();
    // Until the engine takes input.
    timeout(WAIT, async {
        while input.next().await.unwrap().unwrap().into_data().first() != Some(&0x83) {}
    })
    .await
    .expect("input is admitted");
    let home = Message::binary(b"\x04{\"button\":\"home\"}".to_vec());
    input.send(home).await.unwrap();

    rig.drop_peer();
    ends(video).await;
    ends(events).await;
    typed.ended().await;
    while let Some(Ok(_)) = timeout(WAIT, input.next()).await.expect("it ends") {}
}
