//! The service end to end: a real listener, the real watcher on a temporary home, and a fake
//! helper on a Unix socket that speaks the helper protocol. Viewer-session tests follow Conn Server's
//! `screen_tests.rs` where they still apply to one viewer.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use ed25519_dalek::SigningKey;
use screen_transport::{
    CLOSE_REPLACED, CLOSE_SCREEN_DISABLED, KeyPhase, MAX_SCREEN_CLIPBOARD_BYTES, MomentumPhase,
    MouseButton, PointerKind, RawKeyPhase, SCREEN_PROTOCOL_VERSION, ScreenClientMessage,
    ScreenCodec, ScreenDisplayMode, ScreenServerMessage, ScreenTag, ScreenTccStatus, ScrollPhase,
    decode_uds_frame, encode_uds_frame, encode_uds_json, mods,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
    sync::mpsc,
};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest as _};

use super::*;
use crate::{
    auth::tests::{INSTANCE, key, token},
    config::Paths,
    hub::{HELPER_QUEUE, MAX_QUEUED_VIDEO_FRAMES},
    watch::{
        WatchGuard,
        tests::{replace_atomically, until},
    },
};

type Socket = tokio_tungstenite::WebSocketStream<TcpStream>;

/// A running service on 127.0.0.1 with its files in a temporary home.
struct Harness {
    addr: SocketAddr,
    paths: Paths,
    key: SigningKey,
    service: Arc<Service>,
    jti: AtomicUsize,
    _home: tempfile::TempDir,
    _watching: WatchGuard,
}

/// Which files the home starts with.
#[derive(Clone, Copy)]
struct Setup {
    trusted: bool,
    enabled: bool,
    peer: &'static str,
}

const READY: Setup = Setup {
    trusted: true,
    enabled: true,
    peer: "127.0.0.1",
};

fn key_text(key: &SigningKey) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes())
}

fn now_secs() -> i64 {
    now_ms() / 1000
}

async fn start(setup: Setup) -> Harness {
    start_in_mode(setup, false).await
}

/// TCP and UDP on one free port. The system picks it free for TCP only: another test's UDP socket
/// may hold the same number, and the server would then offer no UDP.
async fn bind_both() -> (TcpListener, tokio::net::UdpSocket) {
    for _ in 0..100 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        match tokio::net::UdpSocket::bind(listener.local_addr().unwrap()).await {
            Ok(udp) => return (listener, udp),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(error) => panic!("UDP bind: {error}"),
        }
    }
    panic!("no port is free for both TCP and UDP");
}

async fn start_in_mode(setup: Setup, host: bool) -> Harness {
    let home = tempfile::tempdir().unwrap();
    let paths = if host {
        Paths::host(home.path())
    } else {
        Paths::under(home.path())
    };
    start_with(setup, home, paths).await
}

async fn start_with(setup: Setup, home: tempfile::TempDir, paths: Paths) -> Harness {
    let host = paths.node.is_some();
    let key = key(7);
    crate::config::create_private_dir(paths.default_socket.parent().unwrap()).unwrap();
    crate::config::create_private_dir(paths.hub_key.parent().unwrap()).unwrap();
    if setup.trusted {
        std::fs::write(&paths.hub_key, key_text(&key)).unwrap();
        if let Some(node) = &paths.node {
            std::fs::write(
                node,
                br#"{"node":"mini","wireguard_ip":"10.44.0.9","wireguard_network":"10.44.0.0/24"}"#,
            )
            .unwrap();
        } else {
            std::fs::write(&paths.instance, format!(r#"{{"instance_id": {INSTANCE}}}"#)).unwrap();
        }
    }
    if setup.enabled {
        std::fs::write(&paths.screen, r#"{"enabled": true}"#).unwrap();
    }
    let (snapshot, watching) = crate::watch::spawn(paths.clone()).unwrap();
    let service = Arc::new(Service {
        hub: Hub::new(snapshot.clone()),
        host: host.then(Default::default),
        // Started two seconds ago, so tokens issued now are after the start.
        gate: Gate::new((now_secs() - 2) * 1000),
        snapshot,
    });
    let (listener, udp) = bind_both().await;
    let addr = listener.local_addr().unwrap();
    let filter = PeerFilter::Only(setup.peer.parse().unwrap());
    tokio::spawn(serve_bound(listener, filter, service.clone(), Some(udp)));
    Harness {
        addr,
        paths,
        key,
        service,
        jti: AtomicUsize::new(0),
        _home: home,
        _watching: watching,
    }
}

impl Harness {
    /// A fresh valid token.
    fn token(&self) -> String {
        let jti = self.jti.fetch_add(1, Ordering::SeqCst);
        if self.service.host.is_some() {
            self.node_token("mini", READY.peer, jti)
        } else {
            token(&self.key, INSTANCE, now_secs(), &format!("jti-{jti}"))
        }
    }

    fn node_token(&self, target: &str, peer: &str, jti: usize) -> String {
        use ed25519_dalek::Signer as _;
        use orbit_proto::remote_control::{NODE_VERSION, NodeClaims, Scope, encode_node};
        let now = now_secs();
        encode_node(
            &NodeClaims {
                v: NODE_VERSION,
                target_node: target.into(),
                node: "viewer".into(),
                wireguard_ip: peer.into(),
                scope: Scope::Control,
                iat: now,
                exp: now + 60,
                jti: format!("host-{jti}"),
            },
            |body| self.key.sign(body).to_bytes(),
        )
    }

    fn socket_path(&self) -> PathBuf {
        self.paths.default_socket.clone()
    }

    fn hub(&self) -> &Arc<Hub> {
        &self.service.hub
    }

    async fn open(&self, token: Option<&str>) -> Result<Socket, tungstenite::Error> {
        let mut request = format!("ws://{}/screen/ws", self.addr)
            .into_client_request()
            .unwrap();
        if let Some(token) = token {
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
        }
        let stream = TcpStream::connect(self.addr).await.unwrap();
        tokio_tungstenite::client_async(request, stream)
            .await
            .map(|(socket, _)| socket)
    }

    /// Opens with a fresh token.
    async fn viewer(&self) -> Socket {
        self.open(Some(&self.token())).await.unwrap()
    }

    async fn get(&self, path: &str) -> (u16, serde_json::Value) {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let text = String::from_utf8(response).unwrap();
        let code = text[9..12].parse().unwrap();
        let body = text.split("\r\n\r\n").nth(1).unwrap_or_default();
        (
            code,
            serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        )
    }
}

/// The status and `error` code of a refused upgrade, or 101.
async fn refusal(result: Result<Socket, tungstenite::Error>) -> (u16, String) {
    match result {
        Err(tungstenite::Error::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            (
                response.status().as_u16(),
                value["error"].as_str().unwrap_or_default().to_owned(),
            )
        }
        Err(error) => panic!("unexpected error: {error}"),
        Ok(_) => (101, String::new()),
    }
}

/// The helper's side of its connections. `send` writes to the newest.
struct FakeHelper {
    to_server: Arc<Mutex<mpsc::UnboundedSender<Vec<u8>>>>,
    from_server: mpsc::UnboundedReceiver<ScreenClientMessage>,
    accepts: Arc<AtomicUsize>,
    /// Connections the service hung up.
    hangups: Arc<AtomicUsize>,
    /// The `hello` later connections start with.
    hello: Arc<Mutex<ScreenServerMessage>>,
}

impl FakeHelper {
    /// Listens at `path`; each connection gets `hello`, `config`, the decoder record and a
    /// keyframe.
    fn listen(path: &Path) -> Self {
        Self::serve(UnixListener::bind(path).unwrap())
    }

    fn serve(listener: UnixListener) -> Self {
        let (incoming, from_server) = mpsc::unbounded_channel();
        let (first, waiting) = Self::greeting(&hello());
        let helper = Self {
            to_server: Arc::new(Mutex::new(first)),
            from_server,
            accepts: Arc::default(),
            hangups: Arc::default(),
            hello: Arc::new(Mutex::new(hello())),
        };
        let (newest, accepts, hangups, hello) = (
            helper.to_server.clone(),
            helper.accepts.clone(),
            helper.hangups.clone(),
            helper.hello.clone(),
        );
        tokio::spawn(async move {
            // What the test sent before the first connection waits for it.
            let mut waiting = Some(waiting);
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, Ordering::SeqCst);
                let outgoing = waiting.take().unwrap_or_else(|| {
                    let (to_server, outgoing) = Self::greeting(&hello.lock().unwrap());
                    *newest.lock().unwrap() = to_server;
                    outgoing
                });
                let (incoming, hangups) = (incoming.clone(), hangups.clone());
                tokio::spawn(async move {
                    Self::connection(stream, outgoing, incoming).await;
                    hangups.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        helper
    }

    /// A connection's outgoing frames, starting with what every session starts with.
    fn greeting(
        hello: &ScreenServerMessage,
    ) -> (
        mpsc::UnboundedSender<Vec<u8>>,
        mpsc::UnboundedReceiver<Vec<u8>>,
    ) {
        let (to_server, outgoing) = mpsc::unbounded_channel();
        for frame in [
            json_frame(hello),
            json_frame(&config(1)),
            video_frame(ScreenTag::AvcConfig, b"avcc-1"),
            video_frame(ScreenTag::KeyFrame, b"idr-1"),
        ] {
            to_server.send(frame).unwrap();
        }
        (to_server, outgoing)
    }

    /// Serves one connection until the service hangs up.
    async fn connection(
        stream: tokio::net::UnixStream,
        mut outgoing: mpsc::UnboundedReceiver<Vec<u8>>,
        incoming: mpsc::UnboundedSender<ScreenClientMessage>,
    ) {
        let (mut reader, mut writer) = stream.into_split();
        let write = async {
            while let Some(frame) = outgoing.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
            std::future::pending::<()>().await;
        };
        let read = async {
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(read) = reader.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                while let Some(frame) = decode_uds_frame(&buffer).unwrap() {
                    assert_eq!(frame.tag, ScreenTag::Json, "the service sends JSON only");
                    let message = serde_json::from_slice(frame.payload).unwrap();
                    let used = frame.consumed;
                    if incoming.send(message).is_err() {
                        return;
                    }
                    buffer.drain(..used);
                }
            }
        };
        tokio::select! {
            () = write => {}
            () = read => {}
        }
    }

    /// Waits until the service hung up `count` connections.
    async fn hung_up(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.hangups.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the helper sees the hang-up");
    }

    fn send(&self, frame: Vec<u8>) {
        self.to_server.lock().unwrap().send(frame).unwrap();
    }

    async fn recv(&mut self) -> ScreenClientMessage {
        tokio::time::timeout(Duration::from_secs(5), self.from_server.recv())
            .await
            .expect("the helper hears from the service")
            .expect("the service stays connected")
    }

    /// Nothing more arrives for a while.
    async fn quiet(&mut self) -> bool {
        tokio::time::timeout(Duration::from_millis(200), self.from_server.recv())
            .await
            .is_err()
    }
}

fn hello() -> ScreenServerMessage {
    ScreenServerMessage::Hello {
        protocol_version: SCREEN_PROTOCOL_VERSION,
        tcc: ScreenTccStatus {
            screen_capture: true,
            accessibility: true,
            post_events: true,
        },
        screen_locked: false,
        secure_input: false,
        control_granted: false,
        display: None,
        raw_input: false,
        pause: false,
    }
}

/// The `hello` of a helper that honours `pause` and `resume`.
fn pausable_hello() -> ScreenServerMessage {
    let mut hello = hello();
    if let ScreenServerMessage::Hello { pause, .. } = &mut hello {
        *pause = true;
    }
    hello
}

fn config(epoch: u64) -> ScreenServerMessage {
    ScreenServerMessage::Config {
        epoch,
        display_id: 1,
        logical_width: 1440,
        logical_height: 900,
        encoded_width: 1440,
        encoded_height: 900,
        scale: 2.0,
        mode: None,
        codec: None,
    }
}

fn json_frame(message: &ScreenServerMessage) -> Vec<u8> {
    encode_uds_json(message).unwrap()
}

fn video_frame(tag: ScreenTag, payload: &[u8]) -> Vec<u8> {
    encode_uds_frame(tag, payload).unwrap()
}

fn pointer(epoch: u64) -> ScreenClientMessage {
    ScreenClientMessage::Pointer {
        epoch,
        kind: PointerKind::Down,
        x: 0.5,
        y: 0.25,
        button: Some(MouseButton::Left),
        click_count: Some(1),
        dx: None,
        dy: None,
        precise: None,
        mods: 0,
        fixed_dx: None,
        fixed_dy: None,
        is_continuous: None,
        scroll_phase: None,
        momentum_phase: None,
    }
}

async fn next(socket: &mut Socket) -> tungstenite::Message {
    tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("the service sends")
        .expect("the socket stays open")
        .expect("a readable message")
}

async fn next_json(socket: &mut Socket) -> ScreenServerMessage {
    match next(socket).await {
        tungstenite::Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        other => panic!("expected JSON, got {other:?}"),
    }
}

async fn next_binary(socket: &mut Socket) -> Vec<u8> {
    match next(socket).await {
        tungstenite::Message::Binary(bytes) => bytes.to_vec(),
        other => panic!("expected video, got {other:?}"),
    }
}

/// The close code the socket ends with, skipping anything before it.
async fn close_code(socket: &mut Socket) -> u16 {
    loop {
        match next(socket).await {
            tungstenite::Message::Close(Some(frame)) => return u16::from(frame.code),
            tungstenite::Message::Close(None) => panic!("closed without a code"),
            _ => {}
        }
    }
}

async fn send(socket: &mut Socket, message: &ScreenClientMessage) {
    socket
        .send(tungstenite::Message::Text(
            serde_json::to_string(message).unwrap().into(),
        ))
        .await
        .unwrap();
}

fn granted(message: &ScreenServerMessage) -> bool {
    match message {
        ScreenServerMessage::Hello {
            control_granted, ..
        } => *control_granted,
        other => panic!("expected hello, got {other:?}"),
    }
}

/// hello, config, decoder record, keyframe: what a first viewer sees.
async fn expect_start(socket: &mut Socket) {
    assert!(granted(&next_json(socket).await), "the viewer controls");
    assert_eq!(next_json(socket).await, config(1));
    assert_eq!(next_binary(socket).await, b"\x01avcc-1");
    assert_eq!(next_binary(socket).await, b"\x02idr-1");
}

// ----- The descriptor and the gateway -----

#[tokio::test(flavor = "current_thread")]
async fn the_descriptor_names_the_instance() {
    let server = start(READY).await;
    assert_eq!(
        server.get("/.well-known/remote-control").await,
        (200, json!({"instance_id": INSTANCE, "version": 1}))
    );
    let bare = start(Setup {
        trusted: false,
        ..READY
    })
    .await;
    assert_eq!(
        bare.get("/.well-known/remote-control").await,
        (503, json!({"error": "not_configured"}))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn connections_not_from_the_hub_are_closed_unanswered() {
    let server = start(Setup {
        peer: "192.168.64.1",
        ..READY
    })
    .await;
    let _helper = FakeHelper::listen(&server.socket_path());
    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    // The write may or may not land before the close; either way nothing comes back.
    let _ = stream
        .write_all(b"GET /.well-known/remote-control HTTP/1.1\r\nHost: t\r\n\r\n")
        .await;
    let mut response = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("the service hangs up");
    assert!(
        response.is_empty(),
        "no answer: {:?}",
        String::from_utf8_lossy(&response)
    );
    assert!(
        server.open(Some(&server.token())).await.is_err(),
        "no WebSocket either"
    );
    assert!(!server.hub().linked(), "the helper was never dialed");
}

#[tokio::test]
async fn viewer_streams_during_startup_link_backoff_before_the_first_connection() {
    use crate::link;
    use orbit_proto::vm_link::{self, Message};
    use tokio::time;

    let server = start(READY).await;
    let listener = UnixListener::bind(server.socket_path()).unwrap();
    let (attempts, mut attempts_rx) = mpsc::unbounded_channel();
    let (online, mut online_rx) = mpsc::channel(1);
    tokio::spawn(link::serve(server.service.clone(), async move || {
        attempts.send(time::Instant::now()).unwrap();
        online_rx
            .try_recv()
            .map_err(|_| std::io::ErrorKind::ConnectionRefused.into())
    }));

    // Consume the startup readiness connection, which sends no viewer input.
    let (mut probe, _) = listener.accept().await.unwrap();
    assert_eq!(probe.read(&mut [0]).await.unwrap(), 0);
    let helper = FakeHelper::serve(listener);
    let first = attempts_rx.recv().await.unwrap();
    time::pause();
    let second = attempts_rx.recv().await.unwrap();
    assert!(second.duration_since(first) >= Duration::from_secs(1));
    time::resume();
    let mut viewer = server.viewer().await;
    expect_start(&mut viewer).await;

    let (guest, mut host) = tokio::io::duplex(1024);
    online.send(guest).await.unwrap();
    time::pause();
    assert!(matches!(
        vm_link::read(&mut host).await.unwrap(),
        Message::Hello {
            instance_id: INSTANCE,
            ..
        }
    ));
    assert!(matches!(
        vm_link::read(&mut host).await.unwrap(),
        Message::Status {
            remote_control_ready: true,
            ..
        }
    ));
    assert_eq!(
        helper.accepts.load(Ordering::SeqCst),
        1,
        "readiness must not replace the viewer"
    );
}

// ----- Tokens -----

#[tokio::test(flavor = "current_thread")]
async fn a_valid_token_opens_the_stream() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;
}

#[tokio::test(flavor = "current_thread")]
async fn bad_tokens_are_refused_with_401() {
    let server = start(READY).await;
    let _helper = FakeHelper::listen(&server.socket_path());
    let now = now_secs();
    let cases = [
        (None, "missing_token"),
        (Some("not-a-token".to_owned()), "malformed_token"),
        (Some(token(&key(8), INSTANCE, now, "a")), "bad_signature"),
        (
            Some(token(&server.key, INSTANCE + 1, now, "b")),
            "wrong_instance",
        ),
        (
            Some(token(&server.key, INSTANCE, now - 600, "c")),
            "expired",
        ),
        // Issued before the service started (two seconds ago), and in its very second.
        (
            Some(token(&server.key, INSTANCE, now - 3, "d")),
            "issued_before_start",
        ),
        (
            Some(token(&server.key, INSTANCE, now - 2, "e")),
            "issued_before_start",
        ),
    ];
    for (token, code) in cases {
        assert_eq!(
            refusal(server.open(token.as_deref()).await).await,
            (401, code.to_owned()),
            "{code}"
        );
    }
    assert!(
        !server.hub().linked(),
        "no refused viewer dialed the helper"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_opens_one_socket_even_when_raced() {
    let server = start(READY).await;
    let _helper = FakeHelper::listen(&server.socket_path());
    let token = server.token();
    let opens: Vec<_> = (0..8).map(|_| server.open(Some(&token))).collect();
    let mut opened = 0;
    let mut replayed = 0;
    let mut sockets = Vec::new();
    for result in futures_util::future::join_all(opens).await {
        match refusal_or_socket(result) {
            Ok(socket) => {
                opened += 1;
                sockets.push(socket);
            }
            Err((401, code)) if code == "replayed" => replayed += 1,
            Err(other) => panic!("unexpected refusal {other:?}"),
        }
    }
    assert_eq!(
        (opened, replayed),
        (1, 7),
        "exactly one connect consumes the token"
    );
    // And it stays spent.
    assert_eq!(
        refusal(server.open(Some(&token)).await).await,
        (401, "replayed".to_owned())
    );
}

fn refusal_or_socket(result: Result<Socket, tungstenite::Error>) -> Result<Socket, (u16, String)> {
    match result {
        Ok(socket) => Ok(socket),
        Err(tungstenite::Error::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            Err((
                response.status().as_u16(),
                value["error"].as_str().unwrap_or_default().to_owned(),
            ))
        }
        Err(error) => panic!("unexpected error: {error}"),
    }
}

async fn refused(server: &Harness) -> (u16, String) {
    refusal(server.open(Some(&server.token())).await).await
}

#[tokio::test(flavor = "current_thread")]
async fn missing_or_invalid_key_and_instance_files_refuse_everyone() {
    let server = start(Setup {
        trusted: false,
        ..READY
    })
    .await;
    let _helper = FakeHelper::listen(&server.socket_path());
    let paths = server.paths.clone();
    assert_eq!(
        refused(&server).await,
        (401, "not_configured".to_owned()),
        "no files"
    );

    // Only the key.
    std::fs::write(&paths.hub_key, key_text(&server.key)).unwrap();
    let mut rx = server.service.snapshot.clone();
    until(&mut rx, "the key", |s| s.hub_key.is_ok()).await;
    assert_eq!(
        refused(&server).await,
        (401, "not_configured".to_owned()),
        "no instance"
    );

    // An invalid instance file.
    std::fs::write(&paths.instance, r#"{"instance_id": "x"}"#).unwrap();
    until(&mut rx, "the bad instance", |s| s.instance.is_err()).await;
    assert_eq!(
        refused(&server).await,
        (401, "not_configured".to_owned()),
        "invalid instance"
    );

    // A valid instance and an invalid key.
    std::fs::write(&paths.instance, format!(r#"{{"instance_id": {INSTANCE}}}"#)).unwrap();
    std::fs::write(&paths.hub_key, "garbage").unwrap();
    until(&mut rx, "the bad key", |s| {
        s.instance.is_ok() && s.hub_key.is_err()
    })
    .await;
    assert_eq!(
        refused(&server).await,
        (401, "not_configured".to_owned()),
        "invalid key"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn files_written_by_atomic_replacement_take_effect_without_a_restart() {
    let server = start(Setup {
        trusted: false,
        ..READY
    })
    .await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    assert_eq!(
        refusal(server.open(Some(&server.token())).await).await.0,
        401
    );
    replace_atomically(&server.paths.hub_key, key_text(&server.key).as_bytes());
    replace_atomically(
        &server.paths.instance,
        format!(r#"{{"instance_id": {INSTANCE}}}"#).as_bytes(),
    );
    let mut rx = server.service.snapshot.clone();
    until(&mut rx, "trust", |s| s.trust().is_some()).await;
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;
    assert_eq!(
        server.get("/.well-known/remote-control").await.1["instance_id"],
        INSTANCE
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_hub_key_closes_the_viewer_it_did_not_admit() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;
    // Rewriting the same key changes nothing.
    replace_atomically(&server.paths.hub_key, key_text(&server.key).as_bytes());
    send(&mut socket, &ScreenClientMessage::Ping { ts: Some(1) }).await;
    assert_eq!(
        next_json(&mut socket).await,
        ScreenServerMessage::Pong { ts: Some(1) }
    );
    replace_atomically(&server.paths.hub_key, key_text(&key(9)).as_bytes());
    assert_eq!(close_code(&mut socket).await, CLOSE_REVOKED);
}

// ----- The screen switch and the helper -----

#[tokio::test(flavor = "current_thread")]
async fn the_screen_view_is_off_without_screen_json() {
    let server = start(Setup {
        enabled: false,
        ..READY
    })
    .await;
    let _helper = FakeHelper::listen(&server.socket_path());
    assert_eq!(
        refusal(server.open(Some(&server.token())).await).await,
        (403, "screen_disabled".to_owned())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn no_helper_fails_the_upgrade() {
    let server = start(READY).await;
    assert_eq!(
        refusal(server.open(Some(&server.token())).await).await,
        (502, "helper_unavailable".to_owned())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn turning_the_screen_view_off_closes_the_viewer() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;
    let started = Instant::now();
    replace_atomically(&server.paths.screen, br#"{"enabled": false}"#);
    assert_eq!(close_code(&mut socket).await, CLOSE_SCREEN_DISABLED);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "promptly: {:?}",
        started.elapsed()
    );
    // No `release_all` follows: the helper releases input itself when the socket closes.
    helper.hung_up(1).await;
    assert!(
        helper.from_server.try_recv().is_err(),
        "the helper link closes with nothing more written"
    );
    assert!(!server.hub().linked(), "no link stays");
}

#[tokio::test(flavor = "current_thread")]
async fn the_helper_link_closes_after_the_viewer_leaves() {
    let server = start(READY).await;
    let _helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    expect_start(&mut socket).await;
    assert!(server.hub().linked(), "a viewer keeps the link");
    socket.close(None).await.unwrap();
    for _ in 0..100 {
        if !server.hub().linked() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the link outlived its viewer");
}

// ----- The viewer session -----

#[tokio::test(flavor = "current_thread")]
async fn the_viewer_controls_input_clipboard_and_video() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    // A new viewer releases whatever an earlier one held.
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;

    send(&mut socket, &pointer(1)).await;
    assert_eq!(helper.recv().await, pointer(1));
    let key_down = ScreenClientMessage::Key {
        epoch: 1,
        phase: KeyPhase::Down,
        key: "a".into(),
        mods: 0,
    };
    send(&mut socket, &key_down).await;
    assert_eq!(helper.recv().await, key_down);
    let text = ScreenClientMessage::Text {
        epoch: 1,
        text: "héllo".into(),
    };
    send(&mut socket, &text).await;
    assert_eq!(helper.recv().await, text);
    // `claim_control` changes nothing: the one viewer already controls.
    send(&mut socket, &ScreenClientMessage::ClaimControl).await;

    let set = ScreenClientMessage::SetClipboard {
        text: "copy".into(),
    };
    send(&mut socket, &set).await;
    assert_eq!(helper.recv().await, set);
    helper.send(json_frame(&ScreenServerMessage::ClipboardAck));
    assert_eq!(
        next_json(&mut socket).await,
        ScreenServerMessage::ClipboardAck
    );
    send(&mut socket, &ScreenClientMessage::GetClipboard).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::GetClipboard);
    helper.send(json_frame(&ScreenServerMessage::Clipboard {
        text: "paste".into(),
    }));
    assert_eq!(
        next_json(&mut socket).await,
        ScreenServerMessage::Clipboard {
            text: "paste".into()
        }
    );
    let big = ScreenClientMessage::SetClipboard {
        text: "x".repeat(MAX_SCREEN_CLIPBOARD_BYTES + 1),
    };
    send(&mut socket, &big).await;
    assert!(matches!(
        next_json(&mut socket).await,
        ScreenServerMessage::Error { code, .. } if code == "clipboard_too_large"
    ));
    send(&mut socket, &ScreenClientMessage::Ping { ts: Some(7) }).await;
    assert_eq!(
        next_json(&mut socket).await,
        ScreenServerMessage::Pong { ts: Some(7) },
        "the service answers pings itself"
    );

    // A reconfigure to a view-sized display with HEVC: the request reaches the helper as sent,
    // then config, hvcC and keyframe of the new epoch, then deltas.
    let configure = ScreenClientMessage::Configure {
        max_width: Some(1840),
        max_height: Some(2200),
        fps: Some(60),
        mode: Some(ScreenDisplayMode::Dynamic),
        logical_width: Some(920),
        logical_height: Some(1100),
        codecs: Some(vec![ScreenCodec::Hevc, ScreenCodec::H264]),
    };
    send(&mut socket, &configure).await;
    assert_eq!(helper.recv().await, configure);
    let hevc_config = ScreenServerMessage::Config {
        epoch: 2,
        display_id: 1,
        logical_width: 920,
        logical_height: 1100,
        encoded_width: 1840,
        encoded_height: 2200,
        scale: 2.0,
        mode: Some(ScreenDisplayMode::Dynamic),
        codec: Some(ScreenCodec::Hevc),
    };
    helper.send(json_frame(&hevc_config));
    helper.send(video_frame(ScreenTag::AvcConfig, b"hvcc-2"));
    helper.send(video_frame(ScreenTag::KeyFrame, b"idr-2"));
    helper.send(video_frame(ScreenTag::DeltaFrame, b"d"));
    assert_eq!(next_json(&mut socket).await, hevc_config);
    assert_eq!(next_binary(&mut socket).await, b"\x01hvcc-2");
    assert_eq!(next_binary(&mut socket).await, b"\x02idr-2");
    assert_eq!(next_binary(&mut socket).await, b"\x03d");

    // Binary and unreadable messages get an error, not a hang-up.
    socket
        .send(tungstenite::Message::Binary(vec![1, 2].into()))
        .await
        .unwrap();
    assert!(matches!(
        next_json(&mut socket).await,
        ScreenServerMessage::Error { code, .. } if code == "invalid_message"
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn raw_keys_complete_scrolls_and_back_forward_buttons_reach_the_helper_unchanged() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;

    // A helper that replays raw input says so, and the viewer hears it.
    helper.send(
        encode_uds_frame(
            ScreenTag::Json,
            br#"{"type":"hello","protocol_version":1,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"screen_locked":false,"secure_input":false,"control_granted":false,"display":null,"raw_input":true}"#,
        )
        .unwrap(),
    );
    assert!(
        matches!(
            next_json(&mut socket).await,
            ScreenServerMessage::Hello {
                raw_input: true,
                control_granted: true,
                ..
            }
        ),
        "raw_input survives the relay"
    );

    let scroll = |scroll_phase, momentum_phase, dy: f32, fixed_dy| ScreenClientMessage::Pointer {
        epoch: 1,
        kind: PointerKind::Scroll,
        x: 0.5,
        y: 0.5,
        button: None,
        click_count: None,
        dx: Some(0.0),
        dy: Some(dy),
        precise: None,
        mods: mods::SHIFT,
        fixed_dx: Some(0.0),
        fixed_dy,
        is_continuous: Some(true),
        scroll_phase,
        momentum_phase,
    };
    let button = |kind, button| ScreenClientMessage::Pointer {
        epoch: 1,
        kind,
        x: 0.25,
        y: 0.75,
        button: Some(button),
        click_count: Some(1),
        dx: None,
        dy: None,
        precise: None,
        mods: 0,
        fixed_dx: None,
        fixed_dy: None,
        is_continuous: None,
        scroll_phase: None,
        momentum_phase: None,
    };
    let sent = [
        ScreenClientMessage::RawKey {
            epoch: 1,
            phase: RawKeyPhase::Flags,
            keycode: 0x37,
            mods: mods::COMMAND,
        },
        ScreenClientMessage::RawKey {
            epoch: 1,
            phase: RawKeyPhase::Down,
            keycode: 0x31,
            mods: mods::COMMAND,
        },
        ScreenClientMessage::RawKey {
            epoch: 1,
            phase: RawKeyPhase::Up,
            keycode: 0x31,
            mods: mods::COMMAND | mods::CAPS_LOCK,
        },
        scroll(
            Some(ScrollPhase::Began),
            Some(MomentumPhase::None),
            0.0,
            Some(0.0),
        ),
        // A slow movement: no whole point, a fraction of one.
        scroll(Some(ScrollPhase::Changed), None, 0.0, Some(-0.371_093_75)),
        scroll(Some(ScrollPhase::Changed), None, -4.0, Some(-4.25)),
        scroll(Some(ScrollPhase::Ended), None, 0.0, None),
        scroll(
            Some(ScrollPhase::None),
            Some(MomentumPhase::Begin),
            -12.0,
            Some(-12.5),
        ),
        scroll(
            Some(ScrollPhase::None),
            Some(MomentumPhase::End),
            0.0,
            Some(0.0),
        ),
        button(PointerKind::Down, MouseButton::Back),
        button(PointerKind::Up, MouseButton::Back),
        button(PointerKind::Down, MouseButton::Forward),
        button(PointerKind::Up, MouseButton::Forward),
    ];
    for message in &sent {
        send(&mut socket, message).await;
        assert_eq!(
            &helper.recv().await,
            message,
            "every field arrives unchanged"
        );
    }

    // The JSON a viewer writes by hand keeps every field, too.
    let raw = r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":0.0,"dy":0.0,"precise":null,"mods":0,"fixed_dx":0.125,"fixed_dy":-0.0625,"is_continuous":true,"scroll_phase":128,"momentum_phase":0}"#;
    socket
        .send(tungstenite::Message::Text(raw.into()))
        .await
        .unwrap();
    let relayed = serde_json::to_value(helper.recv().await).unwrap();
    assert_eq!(
        relayed,
        serde_json::from_str::<serde_json::Value>(raw).unwrap(),
        "the relay re-encodes a complete scroll byte for byte in meaning"
    );

    // An old scroll without the new fields keeps today's meaning and wire form.
    let old = r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":2.0,"dy":-3.0,"precise":true,"mods":0}"#;
    socket
        .send(tungstenite::Message::Text(old.into()))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_string(&helper.recv().await).unwrap(),
        old,
        "an old scroll reaches the helper as it was sent"
    );

    // An unknown phase is refused, and the socket stays open.
    for refused in [
        r#"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":0,"dy":0,"precise":null,"mods":0,"scroll_phase":3}"#,
        r#"{"type":"raw_key","epoch":1,"phase":"hold","keycode":0,"mods":0}"#,
    ] {
        socket
            .send(tungstenite::Message::Text(refused.into()))
            .await
            .unwrap();
        assert!(
            matches!(
                next_json(&mut socket).await,
                ScreenServerMessage::Error { code, .. } if code == "invalid_message"
            ),
            "{refused} is refused"
        );
    }
    assert!(helper.quiet().await, "nothing refused reaches the helper");
    let release = ScreenClientMessage::ReleaseAll;
    send(&mut socket, &release).await;
    assert_eq!(helper.recv().await, release, "the socket still relays");
}

#[tokio::test(flavor = "current_thread")]
async fn a_hello_without_raw_input_reaches_the_viewer_as_false() {
    let server = start(READY).await;
    let helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    expect_start(&mut socket).await;
    helper.send(
        encode_uds_frame(
            ScreenTag::Json,
            br#"{"type":"hello","protocol_version":1,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"screen_locked":true,"secure_input":false,"control_granted":false,"display":null}"#,
        )
        .unwrap(),
    );
    match next(&mut socket).await {
        tungstenite::Message::Text(text) => {
            let hello: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(hello["screen_locked"], true, "the new hello");
            assert_eq!(
                hello["raw_input"], false,
                "an older helper has no raw input"
            );
        }
        other => panic!("expected hello, got {other:?}"),
    }
}

/// Each viewer has a helper session of its own: the helper ends the replaced one, with the input
/// and the awake display it held, and starts the next as for any viewer.
#[tokio::test(flavor = "current_thread")]
async fn a_second_viewer_replaces_the_first_on_a_helper_session_of_its_own() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut first = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut first).await;

    let mut second = server.viewer().await;
    // The first closes cleanly with a code that says why.
    assert_eq!(close_code(&mut first).await, CLOSE_REPLACED);
    helper.hung_up(1).await;
    // The second is announced and starts from the beginning.
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut second).await;
    send(&mut second, &pointer(1)).await;
    assert_eq!(helper.recv().await, pointer(1));

    // The first reconnects and takes over again.
    let mut third = server.viewer().await;
    assert_eq!(close_code(&mut second).await, CLOSE_REPLACED);
    helper.hung_up(2).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut third).await;
    assert_eq!(helper.accepts.load(Ordering::SeqCst), 3);
    drop(first);
    drop(second);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        server.hub().linked(),
        "the replaced viewers leaving keeps the link"
    );
    assert_eq!(helper.hangups.load(Ordering::SeqCst), 2);
}

/// The helper says `hello` again on each lock and unlock, and the viewer hears it amid the video.
/// A viewer that takes over, here from a parked one, hears only what the helper says to it, never
/// an earlier state: from a helper that predates the updates, too.
#[tokio::test(flavor = "current_thread")]
async fn lock_changes_reach_the_viewer_and_a_takeover_hears_the_current_state() {
    let locked_hello = |locked: bool| {
        let mut hello = pausable_hello();
        if let ScreenServerMessage::Hello { screen_locked, .. } = &mut hello {
            *screen_locked = locked;
        }
        hello
    };
    let locked = |message: ScreenServerMessage| match message {
        ScreenServerMessage::Hello {
            screen_locked,
            control_granted: true,
            ..
        } => screen_locked,
        other => panic!("expected a hello that grants control, got {other:?}"),
    };
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut first = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut first).await;

    helper.send(json_frame(&locked_hello(true)));
    helper.send(video_frame(ScreenTag::DeltaFrame, b"d"));
    assert!(locked(next_json(&mut first).await), "locked mid-session");
    assert_eq!(next_binary(&mut first).await, b"\x03d", "video goes on");
    helper.send(json_frame(&locked_hello(false)));
    assert!(!locked(next_json(&mut first).await), "unlocked");
    assert!(helper.quiet().await, "the helper is asked for nothing");

    // The Mac locks while the first viewer is parked, which the helper does not report.
    send(&mut first, &ScreenClientMessage::Pause).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::Pause);
    *helper.hello.lock().unwrap() = locked_hello(true);
    let mut second = server.viewer().await;
    assert_eq!(close_code(&mut first).await, CLOSE_REPLACED);
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(
        locked(next_json(&mut second).await),
        "the first thing it hears is the current state"
    );
    assert_eq!(next_json(&mut second).await, config(1));
    assert_eq!(next_binary(&mut second).await, b"\x01avcc-1");
    assert_eq!(next_binary(&mut second).await, b"\x02idr-1");
    assert!(helper.quiet().await, "a new session needs no resume");
}

/// `count` pings 15 s apart, which is all an idle or parked viewer sends. The clock is paused only
/// while time passes: a paused clock jumps ahead whenever the runtime waits for a socket.
async fn only_ping(socket: &mut Socket, count: u64) {
    for ts in 0..count {
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(15)).await;
        tokio::time::resume();
        send(socket, &ScreenClientMessage::Ping { ts: Some(ts) }).await;
        let pong = ScreenServerMessage::Pong { ts: Some(ts) };
        assert_eq!(next_json(socket).await, pong);
    }
}

/// A viewer that drops off the network neither closes its socket nor sends anything. On a still
/// desktop nothing else would end it, so silence does; one that only pings stays.
#[tokio::test(flavor = "current_thread")]
async fn a_viewer_that_goes_quiet_lets_the_helper_go() {
    let server = start(READY).await;
    let helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    expect_start(&mut socket).await;
    only_ping(&mut socket, 5).await;
    assert!(server.hub().linked(), "an idle viewer that pings stays");

    // The socket stays open, unread, for the rest of the test.
    tokio::time::pause();
    tokio::time::sleep(VIEWER_SILENCE + Duration::from_secs(1)).await;
    tokio::time::resume();
    helper.hung_up(1).await;
    assert!(!server.hub().linked());
    assert_eq!(close_code(&mut socket).await, CLOSE_TOO_SLOW);
}

/// `pause` and `resume` reach only a helper whose `hello` reports `pause`; while paused the
/// hub asks it for no keyframe.
#[tokio::test(flavor = "current_thread")]
async fn pause_and_resume_reach_only_a_helper_that_pauses() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;

    // An older helper: the viewer hears why, the helper hears nothing.
    for message in [ScreenClientMessage::Pause, ScreenClientMessage::Resume] {
        send(&mut socket, &message).await;
        assert!(
            matches!(
                next_json(&mut socket).await,
                ScreenServerMessage::Error { code, .. } if code == "pause_unsupported"
            ),
            "{message:?} is refused"
        );
    }
    assert!(helper.quiet().await, "an older helper never sees pause");

    helper.send(json_frame(&pausable_hello()));
    assert!(
        matches!(
            next_json(&mut socket).await,
            ScreenServerMessage::Hello { pause: true, .. }
        ),
        "the viewer hears the capability"
    );
    send(&mut socket, &ScreenClientMessage::Pause).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::Pause);
    send(&mut socket, &ScreenClientMessage::RequestKeyframe).await;
    assert!(
        helper.quiet().await,
        "a paused helper is asked for no keyframe"
    );
    send(&mut socket, &ScreenClientMessage::Resume).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::Resume);
    // Resumed, keyframe requests go through again.
    send(&mut socket, &ScreenClientMessage::RequestKeyframe).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
}

#[tokio::test(flavor = "current_thread")]
async fn two_viewers_at_once_dial_in_turn_and_the_later_one_stays() {
    let server = start(READY).await;
    let helper = FakeHelper::listen(&server.socket_path());
    let socket = server.socket_path();
    let (a, b) = tokio::join!(server.hub().join(&socket), server.hub().join(&socket));
    let (a, b) = (a.unwrap(), b.unwrap());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(helper.accepts.load(Ordering::SeqCst), 2, "one dial each");
    assert_eq!(helper.hangups.load(Ordering::SeqCst), 1, "one stays");
    let closed = [&a, &b]
        .iter()
        .filter(|h| matches!(lock_closed(h), Some((CLOSE_REPLACED, _))))
        .count();
    assert_eq!(closed, 1, "one of them was replaced by the other");
    drop((a, b));
}

fn lock_closed(handle: &crate::hub::ViewerHandle) -> Option<(u16, &'static str)> {
    let queue = handle.queue();
    let closed = futures_util::FutureExt::now_or_never(queue.next());
    match closed {
        Some(Err(close)) => Some(close),
        _ => None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_clipboard_reply_goes_only_to_the_viewer_that_asked() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut first = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut first).await;
    send(&mut first, &ScreenClientMessage::GetClipboard).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::GetClipboard);

    // The second takes over before the helper answers the first: an answer it did not ask for
    // is dropped.
    let mut second = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut second).await;
    helper.send(json_frame(&ScreenServerMessage::Clipboard {
        text: "first's secret".into(),
    }));
    // Read by the service before the second asks.
    helper.send(json_frame(&ScreenServerMessage::ClipboardAck));
    assert_eq!(
        next_json(&mut second).await,
        ScreenServerMessage::ClipboardAck
    );
    send(&mut second, &ScreenClientMessage::GetClipboard).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::GetClipboard);
    helper.send(json_frame(&ScreenServerMessage::Clipboard {
        text: "second's".into(),
    }));
    helper.send(video_frame(ScreenTag::KeyFrame, b"k"));
    let mut seen = Vec::new();
    loop {
        match next(&mut second).await {
            tungstenite::Message::Binary(bytes) if bytes.as_ref() == b"\x02k" => break,
            tungstenite::Message::Text(text) => {
                seen.push(serde_json::from_str::<ScreenServerMessage>(text.as_str()).unwrap());
            }
            _ => {}
        }
    }
    assert_eq!(
        seen.iter()
            .filter(|m| matches!(m, ScreenServerMessage::Clipboard { .. }))
            .collect::<Vec<_>>(),
        vec![&ScreenServerMessage::Clipboard {
            text: "second's".into()
        }],
        "only its own reply: {seen:?}"
    );
    assert_eq!(
        close_code(&mut first).await,
        CLOSE_REPLACED,
        "the first saw no clipboard text"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_viewer_that_falls_behind_makes_the_hub_ask_for_a_keyframe() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    // A viewer that never reads its queue.
    let handle = server.hub().join(&server.socket_path()).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    for _ in 0..MAX_QUEUED_VIDEO_FRAMES {
        helper.send(video_frame(ScreenTag::DeltaFrame, b"d"));
    }
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    let state = handle.queue().state.lock().unwrap();
    assert!(
        state.awaiting_keyframe,
        "deltas drop until the next keyframe"
    );
    assert!(
        state.video_frames <= MAX_QUEUED_VIDEO_FRAMES,
        "the queue stays bounded"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn keyframe_request_spam_is_coalesced_and_cannot_break_the_link() {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut socket = server.viewer().await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;
    for _ in 0..(HELPER_QUEUE * 4) {
        send(&mut socket, &ScreenClientMessage::RequestKeyframe).await;
    }
    send(&mut socket, &ScreenClientMessage::Ping { ts: Some(1) }).await;
    while !matches!(next(&mut socket).await, tungstenite::Message::Text(t) if t.contains("pong")) {}
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    assert!(
        helper.quiet().await,
        "coalesced: the helper hears one request"
    );
    assert!(server.hub().linked(), "the link survives");
    assert!(!server.hub().broken(), "never marked broken");
}

// ----- The optional UDP carrier, with an authenticated WebSocket -----

use screen_transport::{Barrier, Feedback, MAX_PACKET, Offer, PAYLOAD, Packet};
use tokio::{
    net::UdpSocket,
    time::{sleep, timeout},
};

struct UdpViewer {
    ws: Socket,
    socket: UdpSocket,
    offer: Offer,
}

impl UdpViewer {
    async fn open(server: &Harness) -> Self {
        let mut ws = server.viewer().await;
        let hello = next(&mut ws).await.into_data();
        let offer = Offer::parse_hello(&hello).expect("extended hello");
        assert!(granted(&serde_json::from_slice(&hello).unwrap()));
        assert_eq!(next_json(&mut ws).await, config(1));
        assert_eq!(next_binary(&mut ws).await, b"\x01avcc-1");
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(server.addr).await.unwrap();
        Self { ws, socket, offer }
    }

    async fn bind(&mut self) {
        self.socket.send(&self.offer.bind()).await.unwrap();
        assert_eq!(
            self.barrier().await,
            Barrier::UdpReady { epoch: 1, first: 1 }
        );
    }

    async fn barrier(&mut self) -> Barrier {
        serde_json::from_slice(&next(&mut self.ws).await.into_data()).unwrap()
    }

    async fn packet(&self) -> Vec<u8> {
        let mut data = vec![0; MAX_PACKET + 1];
        let n = timeout(Duration::from_secs(1), self.socket.recv(&mut data))
            .await
            .unwrap()
            .unwrap();
        data.truncate(n);
        assert_eq!(
            Packet::parse(&data).unwrap().frame.session,
            self.offer.session
        );
        data
    }

    async fn feedback(&mut self, message: Feedback) {
        self.ws
            .send(tungstenite::Message::text(
                serde_json::to_string(&message).unwrap(),
            ))
            .await
            .unwrap();
    }

    async fn nack(&mut self, frame: u64, missing: Option<[u16; 2]>) {
        self.feedback(Feedback::UdpNack {
            session: self.offer.session,
            frame,
            missing,
        })
        .await;
    }

    async fn report(&mut self, frame: u64) {
        self.feedback(Feedback::UdpReport {
            session: self.offer.session,
            frame,
        })
        .await;
    }
}

async fn udp_setup() -> (Harness, FakeHelper, UdpViewer) {
    let server = start(READY).await;
    let mut helper = FakeHelper::listen(&server.socket_path());
    let mut viewer = UdpViewer::open(&server).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert_eq!(next_binary(&mut viewer.ws).await, b"\x02idr-1");
    (server, helper, viewer)
}

async fn expect_no_packets(socket: &UdpSocket) {
    assert!(
        timeout(Duration::from_millis(55), socket.recv(&mut [0; MAX_PACKET]))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn udp_nack_one_fragment_and_a_whole_frame_without_requesting_keyframes() {
    let (_server, mut helper, mut viewer) = udp_setup().await;
    viewer.bind().await;
    let mut payload = vec![7; PAYLOAD * 2];
    payload[PAYLOAD] = 9;
    helper.send(video_frame(ScreenTag::DeltaFrame, &payload));
    let mut assembled = Vec::new();
    for index in 0..3 {
        let data = viewer.packet().await;
        let p = Packet::parse(&data).unwrap();
        assert_eq!(
            (p.index, p.count, p.frame.id, p.resent),
            (index, 3, 1, false)
        );
        if index != 1 {
            assembled.extend_from_slice(p.data);
        }
    }
    viewer.nack(1, Some([1, 1])).await;
    let data = viewer.packet().await;
    let repair = Packet::parse(&data).unwrap();
    assert!(repair.resent);
    assembled.splice(PAYLOAD..PAYLOAD, repair.data.iter().copied());
    assert_eq!(&assembled[1..], payload);
    helper.send(video_frame(ScreenTag::DeltaFrame, b"lost"));
    helper.send(video_frame(ScreenTag::DeltaFrame, b"later"));
    drop(viewer.packet().await);
    assert_eq!(Packet::parse(&viewer.packet().await).unwrap().frame.id, 3);
    viewer.nack(2, None).await;
    let data = viewer.packet().await;
    let p = Packet::parse(&data).unwrap();
    assert!(p.resent);
    assert_eq!(p.data, b"\x03lost");
    viewer.report(3).await;
    viewer.nack(3, None).await;
    expect_no_packets(&viewer.socket).await;
    assert!(helper.quiet().await);
}

#[tokio::test]
async fn udp_unrecoverable_burst_coalesces_keyframe_and_keeps_decoder_record_on_ws() {
    let (_server, mut helper, mut viewer) = udp_setup().await;
    viewer.bind().await;
    viewer.nack(99, None).await;
    expect_no_packets(&viewer.socket).await;
    for _ in 0..3 {
        send(&mut viewer.ws, &ScreenClientMessage::RequestKeyframe).await;
    }
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    assert!(helper.quiet().await);
    helper.send(json_frame(&config(2)));
    helper.send(video_frame(ScreenTag::AvcConfig, b"hvcc"));
    helper.send(video_frame(ScreenTag::KeyFrame, b"new"));
    assert_eq!(next_json(&mut viewer.ws).await, config(2));
    assert_eq!(next_binary(&mut viewer.ws).await, b"\x01hvcc");
    assert_eq!(
        viewer.barrier().await,
        Barrier::UdpReady { epoch: 2, first: 1 }
    );
    let data = viewer.packet().await;
    let p = Packet::parse(&data).unwrap();
    assert_eq!(p.frame.epoch, 2);
    assert_eq!(p.data, b"\x02new");
}

#[tokio::test]
async fn udp_wrong_token_and_blocked_bind_leave_video_on_ws() {
    let (_server, helper, mut viewer) = udp_setup().await;
    let mut wrong = viewer.offer.bind();
    wrong[27] ^= 1;
    viewer.socket.send(&wrong).await.unwrap();
    sleep(Duration::from_millis(350)).await;
    viewer.socket.send(&viewer.offer.bind()).await.unwrap();
    helper.send(video_frame(ScreenTag::DeltaFrame, b"on ws"));
    assert_eq!(next_binary(&mut viewer.ws).await, b"\x03on ws");
    expect_no_packets(&viewer.socket).await;
}

#[tokio::test]
async fn udp_filter_rejects_even_a_valid_bind_from_a_non_hub() {
    let endpoint = Endpoint {
        socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        filter: Arc::new(PeerFilter::Only("192.0.2.1".parse().unwrap())),
    };
    let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let offer = Offer::new([173; 24]);
    other
        .send_to(&offer.bind(), endpoint.socket.local_addr().unwrap())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), endpoint.bind(&offer, None))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn udp_idle_then_one_way_blackhole_returns_a_ws_keyframe_in_time() {
    let (_server, mut helper, mut viewer) = udp_setup().await;
    viewer.bind().await;
    helper.send(video_frame(ScreenTag::DeltaFrame, b"last"));
    let _ = viewer.packet().await;
    viewer.report(1).await;
    // Confirm the report passed through the feedback queue before advancing
    // idle time. The acknowledged frame is no longer available for repair.
    viewer.nack(1, None).await;
    expect_no_packets(&viewer.socket).await;
    tokio::time::pause();
    sleep(Duration::from_secs(3)).await;
    tokio::time::resume();
    let start = tokio::time::Instant::now();
    helper.send(video_frame(ScreenTag::DeltaFrame, b"blackhole"));
    let _ = viewer.packet().await;
    // Neither a duplicate nor a report for an unsent frame buys more time.
    viewer.report(1).await;
    viewer.report(3).await;
    // Simulate the silent interval on the sender's clock. Resume before
    // expiry so the helper and both WebSocket writes use real loopback time.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(480)).await;
    tokio::time::resume();
    assert_eq!(viewer.barrier().await, Barrier::UdpStop);
    assert!(
        start.elapsed() >= Duration::from_millis(500),
        "premature fallback at {:?}",
        start.elapsed()
    );
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    helper.send(video_frame(ScreenTag::DeltaFrame, b"dependent"));
    helper.send(video_frame(ScreenTag::KeyFrame, b"recovered"));
    assert_eq!(next_binary(&mut viewer.ws).await, b"\x02recovered");
    assert!(
        start.elapsed() < Duration::from_millis(700),
        "keyframe arrived at {:?}",
        start.elapsed()
    );
    viewer.nack(2, None).await;
    expect_no_packets(&viewer.socket).await;
}

/// A paused viewer may never report its last frames: a lost last delta shows as a gap only once
/// a later frame arrives. Across a five-minute pause neither it nor a frame the helper sent
/// before it paused ends UDP; the resumed epoch streams on the same binding, and its frames,
/// left unreported, still fall back after 500 ms.
#[tokio::test]
async fn udp_a_pause_retires_unreported_frames_until_the_resumed_epoch() {
    let (_server, mut helper, mut viewer) = udp_setup().await;
    viewer.bind().await;
    helper.send(json_frame(&pausable_hello()));
    assert!(matches!(
        next_json(&mut viewer.ws).await,
        ScreenServerMessage::Hello { pause: true, .. }
    ));
    helper.send(video_frame(ScreenTag::DeltaFrame, b"last"));
    let _ = viewer.packet().await;
    // The viewer withholds its report: it pauses as the frame arrives.
    send(&mut viewer.ws, &ScreenClientMessage::Pause).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::Pause);
    // The helper had one more frame in flight when it paused.
    helper.send(video_frame(ScreenTag::DeltaFrame, b"trailing"));
    let _ = viewer.packet().await;

    // A parked viewer still pings.
    only_ping(&mut viewer.ws, 20).await;
    // The keepalive the viewer sends while paused changes nothing.
    viewer.socket.send(&viewer.offer.bind()).await.unwrap();

    send(&mut viewer.ws, &ScreenClientMessage::Resume).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::Resume);
    helper.send(json_frame(&config(2)));
    helper.send(video_frame(ScreenTag::AvcConfig, b"avcc-2"));
    helper.send(video_frame(ScreenTag::KeyFrame, b"idr-2"));
    // No udp_stop came first: the resumed epoch is on UDP, with the same binding.
    assert_eq!(next_json(&mut viewer.ws).await, config(2));
    assert_eq!(next_binary(&mut viewer.ws).await, b"\x01avcc-2");
    assert!(matches!(
        viewer.barrier().await,
        Barrier::UdpReady { epoch: 2, .. }
    ));
    let data = viewer.packet().await;
    assert_eq!(Packet::parse(&data).unwrap().frame.epoch, 2);

    // The resumed stream is awaited again: an unreported keyframe ends UDP.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(600)).await;
    tokio::time::resume();
    assert_eq!(viewer.barrier().await, Barrier::UdpStop);
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
}

#[tokio::test]
async fn udp_replay_repeated_hello_and_replacement_are_session_scoped() {
    let (server, mut helper, mut old) = udp_setup().await;
    old.bind().await;
    let replay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    replay
        .send_to(&old.offer.bind(), server.addr)
        .await
        .unwrap();
    helper.send(json_frame(&hello()));
    assert!(granted(&next_json(&mut old.ws).await));
    helper.send(video_frame(ScreenTag::DeltaFrame, b"old"));
    let _ = old.packet().await;
    expect_no_packets(&replay).await;
    let mut new = UdpViewer::open(&server).await;
    assert_ne!(old.offer, new.offer);
    assert_eq!(close_code(&mut old.ws).await, CLOSE_REPLACED);
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert_eq!(next_binary(&mut new.ws).await, b"\x02idr-1");
    old.socket.send(&old.offer.bind()).await.unwrap();
    new.bind().await;
    helper.send(video_frame(ScreenTag::KeyFrame, b"new"));
    let bytes = new.packet().await;
    assert_eq!(Packet::parse(&bytes).unwrap().data, b"\x02new");
    new.feedback(Feedback::UdpNack {
        session: old.offer.session,
        frame: 1,
        missing: None,
    })
    .await;
    new.feedback(Feedback::UdpReport {
        session: old.offer.session,
        frame: 1,
    })
    .await;
    expect_no_packets(&old.socket).await;
    expect_no_packets(&new.socket).await;
    assert_eq!(new.barrier().await, Barrier::UdpStop);
}

#[tokio::test]
async fn udp_close_revoke_and_disable_cancel_video_and_resends() {
    for code in [None, Some(CLOSE_REVOKED), Some(CLOSE_SCREEN_DISABLED)] {
        let (server, helper, mut viewer) = udp_setup().await;
        viewer.bind().await;
        helper.send(video_frame(ScreenTag::DeltaFrame, b"live"));
        let _ = viewer.packet().await;
        match code {
            Some(CLOSE_REVOKED) => {
                replace_atomically(&server.paths.hub_key, key_text(&key(9)).as_bytes())
            }
            Some(_) => replace_atomically(&server.paths.screen, br#"{"enabled":false}"#),
            None => viewer.ws.close(None).await.unwrap(),
        }
        if let Some(code) = code {
            assert_eq!(close_code(&mut viewer.ws).await, code);
        }
        timeout(Duration::from_secs(2), async {
            while server.hub().linked() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let _ = helper
            .to_server
            .lock()
            .unwrap()
            .send(video_frame(ScreenTag::KeyFrame, b"late"));
        viewer.socket.send(&viewer.offer.bind()).await.unwrap();
        let nack = Feedback::UdpNack {
            session: viewer.offer.session,
            frame: 1,
            missing: None,
        };
        let _ = viewer
            .ws
            .send(tungstenite::Message::text(
                serde_json::to_string(&nack).unwrap(),
            ))
            .await;
        expect_no_packets(&viewer.socket).await;
    }
}

use orbit_proto::host_link::{self, Command};
use tokio::net::UnixStream;

fn agent_listener(server: &Harness) -> UnixListener {
    let path = server.socket_path().with_file_name("tech.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let service = server.service.clone();
    let node = service.snapshot.borrow().identity().unwrap().target;
    tokio::spawn(async move {
        service
            .host
            .as_ref()
            .unwrap()
            .follow(&node, service.snapshot.clone(), || {
                UnixStream::connect(path.clone())
            })
            .await;
    });
    listener
}

async fn agent(server: &Harness) -> (UnixStream, UnixListener) {
    let listener = agent_listener(server);
    (activate(server, &listener).await, listener)
}

async fn activate(server: &Harness, listener: &UnixListener) -> UnixStream {
    let (agent, _) = listener.accept().await.unwrap();
    send_activation(server, agent).await
}

async fn send_activation(server: &Harness, mut agent: UnixStream) -> UnixStream {
    let identity = server.service.snapshot.borrow().identity().unwrap();
    host_link::write(&mut agent, &Command::Activate { identity })
        .await
        .unwrap();
    let _: host_link::Report = host_link::read(&mut agent).await.unwrap();
    agent
}

#[tokio::test]
async fn host_report_viewer_connect_and_disconnect_push_immediately() {
    let host = start_in_mode(READY, true).await;
    let (mut link, _listener) = agent(&host).await;
    let _helper = FakeHelper::listen(&host.socket_path());
    let mut viewer = host.viewer().await;
    for expected in [Some("viewer"), None] {
        if expected.is_none() {
            viewer.close(None).await.unwrap();
        }
        let report = timeout(
            Duration::from_secs(2),
            host_link::read::<host_link::Report>(&mut link),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(report.viewer.as_deref(), expected);
        assert!(report.enabled);
    }
}

#[tokio::test]
async fn host_report_pause_closes_the_stream_and_refuses_reconnects() {
    let host = start_in_mode(READY, true).await;
    let (mut link, _listener) = agent(&host).await;
    let _helper = FakeHelper::listen(&host.socket_path());
    let mut viewer = host.viewer().await;
    let next = async |link: &mut UnixStream| {
        timeout(
            Duration::from_secs(5),
            host_link::read::<host_link::Report>(link),
        )
        .await
        .unwrap()
        .unwrap()
    };
    assert!(next(&mut link).await.viewer.is_some());
    replace_atomically(&host.paths.screen, br#"{"enabled":false}"#);
    assert_eq!(close_code(&mut viewer).await, CLOSE_SCREEN_DISABLED);
    // The file watcher and the stream teardown can publish separately.
    let mut paused = next(&mut link).await;
    if paused.viewer.is_some() {
        paused = next(&mut link).await;
    }
    assert_eq!(paused.viewer, None);
    assert!(!paused.enabled);
    assert_eq!(
        paused.status,
        orbit_proto::state::NodeRemoteControlStatus::NotRunning
    );
    assert_eq!(refusal(host.open(Some(&host.token())).await).await.0, 403);
    replace_atomically(&host.paths.screen, br#"{"enabled":true}"#);
    assert!(next(&mut link).await.enabled);
    let _resumed = host.viewer().await;
    assert!(next(&mut link).await.viewer.is_some());
}

/// Orbit.app saves its switch to the file the installed LaunchAgent names (`RemoteControlTests.swift`,
/// `switchFollowsTheInstalledServicesConfigPath`). An update without the variable changes neither.
#[tokio::test]
async fn host_installed_with_a_config_path_obeys_the_switch_saved_there() {
    use crate::install::tests::install_host;
    let root = tempfile::tempdir().unwrap();
    let custom = root.path().join("custom/remote.json");
    install_host(root.path(), Some(&custom)).unwrap();
    let paths = install_host(root.path(), None).unwrap();
    assert_eq!(paths.screen, custom);
    // The install turned the switch on.
    let setup = Setup {
        enabled: false,
        ..READY
    };
    let host = start_with(setup, root, paths).await;
    let (_link, _listener) = agent(&host).await;
    let _helper = FakeHelper::listen(&host.socket_path());
    let mut viewer = host.viewer().await;
    replace_atomically(&custom, br#"{"enabled":false}"#);
    assert_eq!(close_code(&mut viewer).await, CLOSE_SCREEN_DISABLED);
    assert_eq!(
        refusal(host.open(Some(&host.token())).await).await,
        (403, "screen_disabled".into())
    );
}

#[tokio::test]
async fn host_and_vm_reject_each_others_tokens_and_host_checks_the_signed_source() {
    let vm = start(READY).await;
    let host = start_in_mode(READY, true).await;
    let valid = host.token();
    assert_eq!(refusal(vm.open(Some(&valid)).await).await.0, 401);
    assert_eq!(refusal(host.open(Some(&valid)).await).await.0, 401);
    let (_link, _listener) = agent(&host).await;
    assert_eq!(
        host.get("/.well-known/remote-control").await,
        (200, json!({"version":1,"node":"mini"}))
    );
    for bad in [
        vm.token(),
        host.node_token("other", READY.peer, 22),
        host.node_token("mini", "10.44.0.13", 23),
    ] {
        assert_eq!(refusal(host.open(Some(&bad)).await).await.0, 401);
    }
    let _helper = FakeHelper::listen(&host.socket_path());
    let mut viewer = host.open(Some(&valid)).await.unwrap();
    assert_eq!(
        refusal(host.open(Some(&valid)).await).await,
        (401, "replayed".into())
    );
    let mut replacement = host.viewer().await;
    assert_eq!(close_code(&mut viewer).await, CLOSE_REPLACED);
    std::fs::remove_file(host.paths.node.as_ref().unwrap()).unwrap();
    assert_eq!(refusal(host.open(Some(&host.token())).await).await.0, 401);
    assert_eq!(close_code(&mut replacement).await, CLOSE_REVOKED);
    assert_eq!(refusal(host.open(Some(&host.token())).await).await.0, 401);
}

#[tokio::test]
async fn host_first_activation_honors_an_offline_revocation_before_an_unused_token() {
    let host = start_in_mode(READY, true).await;
    let _helper = FakeHelper::listen(&host.socket_path());
    let unused = host.token();
    let listener = agent_listener(&host);
    let (mut link, _) = listener.accept().await.unwrap();
    host_link::write(
        &mut link,
        &Command::DropPeer {
            peer_ip: READY.peer.parse().unwrap(),
            remaining_ms: 60_000,
        },
    )
    .await
    .unwrap();
    let _link = send_activation(&host, link).await;
    assert_eq!(
        refusal(host.open(Some(&unused)).await).await,
        (401, "wrong_peer".into())
    );
}

#[tokio::test]
async fn host_drop_peer_and_link_loss_cancel_tcp_and_udp_and_recover() {
    for revoke in [true, false] {
        let host = start_in_mode(READY, true).await;
        let (mut link, listener) = agent(&host).await;
        let helper = FakeHelper::listen(&host.socket_path());
        let mut viewer = UdpViewer::open(&host).await;
        assert_eq!(next_binary(&mut viewer.ws).await, b"\x02idr-1");
        viewer.bind().await;
        helper.send(video_frame(ScreenTag::DeltaFrame, b"live"));
        viewer.packet().await;
        if revoke {
            host_link::write(
                &mut link,
                &Command::DropPeer {
                    peer_ip: READY.peer.parse().unwrap(),
                    remaining_ms: 70_000,
                },
            )
            .await
            .unwrap();
        } else {
            drop(link);
        }
        assert_eq!(close_code(&mut viewer.ws).await, CLOSE_REVOKED);
        let _ = helper
            .to_server
            .lock()
            .unwrap()
            .send(video_frame(ScreenTag::DeltaFrame, b"late"));
        expect_no_packets(&viewer.socket).await;
        assert_eq!(refusal(host.open(Some(&host.token())).await).await.0, 401);
        if revoke {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(69)).await;
            assert_eq!(refusal(host.open(Some(&host.token())).await).await.0, 401);
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::time::resume();
            host.viewer().await;
        } else {
            let stale = host.token();
            timeout(Duration::from_secs(2), async {
                let _link = activate(&host, &listener).await;
                assert_eq!(
                    refusal(host.open(Some(&stale)).await).await,
                    (401, "issued_before_start".into())
                );
                // The Hub issues tokens at whole-second precision.
                tokio::time::sleep(Duration::from_millis(1001 - now_ms() as u64 % 1000)).await;
                host.viewer().await;
            })
            .await
            .expect("host did not recover after Orbit Agent restart");
        }
    }
}

#[tokio::test]
async fn host_udp_bind_ignores_another_address_even_with_correct_offer() {
    let endpoint = Endpoint {
        socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        filter: Arc::new(PeerFilter::Only(READY.peer.parse().unwrap())),
    };
    let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let offer = Offer::new([173; 24]);
    other
        .send_to(&offer.bind(), endpoint.socket.local_addr().unwrap())
        .await
        .unwrap();
    assert!(
        timeout(
            Duration::from_millis(50),
            endpoint.bind(&offer, Some("10.44.0.8".parse().unwrap()))
        )
        .await
        .is_err()
    );
}
