//! `/api/screen/*` against a fake helper on a Unix socket that speaks the UDS protocol.

use super::*;
use crate::{
    auth,
    auth::AuthStore,
    http::router,
    screen_config::{Scratch, ScreenConfig},
    table::MethodTable,
};
use conn_ws::screen::{
    KeyPhase, MouseButton, PointerKind, ScreenCodec, ScreenDisplayMode, ScreenTccStatus,
    decode_uds_frame, encode_uds_frame,
};
use std::net::SocketAddr;
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

type Socket = tokio_tungstenite::WebSocketStream<TcpStream>;

/// A test server with a hub whose config and socket live in `scratch`.
struct Server {
    addr: SocketAddr,
    auth: Arc<AuthStore>,
    hub: Arc<ScreenHub>,
    scratch: Scratch,
}

impl Server {
    fn config_path(&self) -> PathBuf {
        self.scratch.path().join("screen.json")
    }

    fn socket_path(&self) -> PathBuf {
        self.scratch.path().join("s.sock")
    }

    fn enable(&self) {
        screen_config::save(
            &self.config_path(),
            &ScreenConfig {
                enabled: true,
                socket_path: None,
            },
        )
        .unwrap();
    }

    fn session(&self, scopes: &[&str]) -> String {
        self.auth
            .issue_session(auth::SessionRequest {
                scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                label: None,
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token
    }
}

async fn serve(hub: Option<bool>) -> Server {
    let scratch = Scratch::new();
    let paths = ScreenPaths {
        config: Some(scratch.path().join("screen.json")),
        default_socket: Some(scratch.path().join("s.sock")),
    };
    // `Some(available)`: a hub that may serve here though this is not macOS.
    let screen = hub.map(|available| ScreenHub::new(paths, available));
    let auth = AuthStore::in_memory();
    let state = AppState {
        table: Arc::new(MethodTable::new()),
        auth: auth.clone(),
        descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
            "env-test", "Test", false, None,
        )),
        engine: None,
        deps: crate::methods::Deps {
            screen: screen.clone(),
            ..Default::default()
        },
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    let hub = screen.unwrap_or_else(|| {
        ScreenHub::new(
            ScreenPaths {
                config: None,
                default_socket: None,
            },
            false,
        )
    });
    Server {
        addr,
        auth,
        hub,
        scratch,
    }
}

/// The helper's side of one connection.
struct FakeHelper {
    to_server: mpsc::UnboundedSender<Vec<u8>>,
    from_server: mpsc::UnboundedReceiver<ScreenClientMessage>,
}

impl FakeHelper {
    /// Listens at `path`; the first connection gets `hello`, `config`, `avcC` and an IDR.
    fn listen(path: &std::path::Path) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        let (to_server, mut outgoing) = mpsc::unbounded_channel::<Vec<u8>>();
        let (incoming, from_server) = mpsc::unbounded_channel();
        for frame in [
            json_frame(&hello()),
            json_frame(&config(1)),
            video_frame(ScreenTag::AvcConfig, b"avcc-1"),
            video_frame(ScreenTag::KeyFrame, b"idr-1"),
        ] {
            to_server.send(frame).unwrap();
        }
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut reader, mut writer) = stream.into_split();
            let write = async {
                while let Some(frame) = outgoing.recv().await {
                    if writer.write_all(&frame).await.is_err() {
                        break;
                    }
                }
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
                        assert_eq!(frame.tag, ScreenTag::Json, "the server sends JSON only");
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
        });
        Self {
            to_server,
            from_server,
        }
    }

    fn send(&self, frame: Vec<u8>) {
        self.to_server.send(frame).unwrap();
    }

    async fn recv(&mut self) -> ScreenClientMessage {
        tokio::time::timeout(Duration::from_secs(5), self.from_server.recv())
            .await
            .expect("the helper hears from the server")
            .expect("the server stays connected")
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
    }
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
    }
}

async fn open(
    server: &Server,
    query: &str,
    token: Option<&str>,
) -> Result<Socket, tungstenite::Error> {
    let mut request = format!("ws://{}/api/screen/ws{query}", server.addr)
        .into_client_request()
        .unwrap();
    if let Some(token) = token {
        request.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
    }
    let stream = TcpStream::connect(server.addr).await.unwrap();
    tokio_tungstenite::client_async(request, stream)
        .await
        .map(|(socket, _)| socket)
}

fn status_of(result: Result<Socket, tungstenite::Error>) -> u16 {
    match result {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(error) => panic!("unexpected error: {error}"),
        Ok(_) => 101,
    }
}

async fn next(socket: &mut Socket) -> tungstenite::Message {
    tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("the server sends")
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

/// hello, config, avcC, IDR: what a client sees first.
async fn expect_start(socket: &mut Socket) -> bool {
    let control = granted(&next_json(socket).await);
    assert_eq!(next_json(socket).await, config(1));
    assert_eq!(next_binary(socket).await, b"\x01avcc-1");
    assert_eq!(next_binary(socket).await, b"\x02idr-1");
    control
}

async fn get_json(server: &Server, path: &str, token: Option<&str>) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: test\r\n{auth}Connection: close\r\n\r\n")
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

#[tokio::test(flavor = "current_thread")]
async fn the_screen_view_is_off_by_default() {
    let server = serve(Some(true)).await;
    let _helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    // No screen.json: off.
    assert_eq!(status_of(open(&server, "", Some(&token)).await), 403);
    let (code, body) = get_json(&server, "/api/screen/status", Some(&token)).await;
    assert_eq!(code, 200);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["socketPresent"], true);
    // A server without the hub, or off macOS: unavailable, 404.
    let bare = serve(None).await;
    let token = bare.session(&["terminal:operate"]);
    assert_eq!(status_of(open(&bare, "", Some(&token)).await), 404);
    let unavailable = serve(Some(false)).await;
    unavailable.enable();
    let token = unavailable.session(&["terminal:operate"]);
    assert_eq!(status_of(open(&unavailable, "", Some(&token)).await), 404);
    let (_, body) = get_json(&unavailable, "/api/screen/status", Some(&token)).await;
    assert_eq!(
        body,
        json!({"available": false, "enabled": false, "socketPresent": false, "protocolVersion": 1})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn status_needs_terminal_read_and_reports_the_socket() {
    let server = serve(Some(true)).await;
    server.enable();
    let read = server.session(&["terminal:read"]);
    let other = server.session(&["orchestration:read"]);
    assert_eq!(get_json(&server, "/api/screen/status", None).await.0, 401);
    assert_eq!(
        get_json(&server, "/api/screen/status", Some(&other))
            .await
            .0,
        403
    );
    let (code, body) = get_json(&server, "/api/screen/status", Some(&read)).await;
    assert_eq!(code, 200);
    assert_eq!(
        body,
        json!({"available": true, "enabled": true, "socketPresent": false, "protocolVersion": 1})
    );
    // Enabled with no helper: the upgrade fails instead of opening a dead socket.
    assert_eq!(status_of(open(&server, "", Some(&read)).await), 502);
    let _helper = FakeHelper::listen(&server.socket_path());
    let (_, body) = get_json(&server, "/api/screen/status", Some(&read)).await;
    assert_eq!(body["socketPresent"], true);
    assert_eq!(status_of(open(&server, "", None).await), 401);
    assert_eq!(status_of(open(&server, "", Some(&other)).await), 403);
}

#[tokio::test(flavor = "current_thread")]
async fn a_media_ticket_opens_the_stream() {
    let server = serve(Some(true)).await;
    server.enable();
    let _helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:read"]);
    let (ticket, _) = server
        .auth
        .issue_ticket(&token, Some("media"))
        .unwrap()
        .unwrap();
    let (rpc_ticket, _) = server
        .auth
        .issue_ticket(&token, Some("rpc"))
        .unwrap()
        .unwrap();
    assert_eq!(
        status_of(open(&server, &format!("?wsTicket={rpc_ticket}"), None).await),
        401,
        "an rpc ticket does not open media"
    );
    let mut socket = open(&server, &format!("?wsTicket={ticket}"), None)
        .await
        .unwrap();
    assert!(!expect_start(&mut socket).await, "a viewer gets no control");
}

#[tokio::test(flavor = "current_thread")]
async fn a_viewer_watches_but_its_input_never_reaches_the_helper() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:read"]);
    let mut socket = open(&server, "", Some(&token)).await.unwrap();
    assert!(!expect_start(&mut socket).await);
    for message in [
        pointer(1),
        ScreenClientMessage::Key {
            epoch: 1,
            phase: KeyPhase::Down,
            key: "a".into(),
            mods: 0,
        },
        ScreenClientMessage::Text {
            epoch: 1,
            text: "secret".into(),
        },
        ScreenClientMessage::SetClipboard { text: "x".into() },
        ScreenClientMessage::GetClipboard,
        ScreenClientMessage::ClaimControl,
        ScreenClientMessage::ReleaseAll,
        ScreenClientMessage::RequestKeyframe,
    ] {
        send(&mut socket, &message).await;
    }
    // Messages arrive in order, so the keyframe request is the first the helper hears.
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    send(&mut socket, &ScreenClientMessage::Ping { ts: Some(7) }).await;
    assert_eq!(
        next_json(&mut socket).await,
        ScreenServerMessage::Pong { ts: Some(7) },
        "the server answers pings itself"
    );
    // The helper's clipboard answer is not the viewer's to read.
    helper.send(json_frame(&ScreenServerMessage::Clipboard {
        text: "private".into(),
    }));
    helper.send(video_frame(ScreenTag::DeltaFrame, b"p"));
    assert_eq!(next_binary(&mut socket).await, b"\x03p");
}

/// `configure` fields that would change the Mac's display, from a client without the lease.
fn display_changes() -> [ScreenClientMessage; 3] {
    let configure = |mode, logical_width, logical_height| ScreenClientMessage::Configure {
        max_width: Some(1840),
        max_height: Some(2200),
        fps: Some(60),
        mode,
        logical_width,
        logical_height,
        codecs: None,
    };
    [
        configure(Some(ScreenDisplayMode::Dynamic), Some(920), Some(1100)),
        configure(Some(ScreenDisplayMode::Fixed), None, None),
        configure(None, Some(920), Some(1100)),
    ]
}

fn encoding_only() -> ScreenClientMessage {
    ScreenClientMessage::Configure {
        max_width: Some(1280),
        max_height: Some(800),
        fps: Some(30),
        mode: None,
        logical_width: None,
        logical_height: None,
        codecs: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_viewer_cannot_change_the_display_but_may_bound_the_encoding() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:read"]);
    let mut socket = open(&server, "", Some(&token)).await.unwrap();
    assert!(!expect_start(&mut socket).await, "a viewer gets no control");
    for message in display_changes() {
        send(&mut socket, &message).await;
    }
    send(&mut socket, &encoding_only()).await;
    // Messages arrive in order, so the encoding-only configure is the first the helper hears.
    assert_eq!(
        helper.recv().await,
        encoding_only(),
        "no display change from a viewer reaches the helper"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_operator_without_the_lease_cannot_change_the_display() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    let mut first = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(expect_start(&mut first).await);
    let mut second = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    assert!(granted(&next_json(&mut second).await));
    assert!(
        !granted(&next_json(&mut first).await),
        "the first lost the lease"
    );
    for message in display_changes() {
        send(&mut first, &message).await;
        assert!(matches!(
            next_json(&mut first).await,
            ScreenServerMessage::Error { code, .. } if code == "control_not_held"
        ));
    }
    // The controller's own display change still goes through, and is the first the helper hears.
    let [dynamic, ..] = display_changes();
    send(&mut second, &dynamic).await;
    assert_eq!(helper.recv().await, dynamic);
}

#[tokio::test(flavor = "current_thread")]
async fn an_operator_controls_input_clipboard_and_video() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    let mut socket = open(&server, "", Some(&token)).await.unwrap();
    // Taking the lease releases whatever an earlier controller held.
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(
        expect_start(&mut socket).await,
        "the operator holds the lease"
    );

    send(&mut socket, &pointer(1)).await;
    assert_eq!(helper.recv().await, pointer(1));
    let text = ScreenClientMessage::Text {
        epoch: 1,
        text: "héllo".into(),
    };
    send(&mut socket, &text).await;
    assert_eq!(helper.recv().await, text);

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

    // A reconfigure, here to a view-sized display: the mode and size reach the helper as
    // sent, then config, avcC and IDR of the new epoch, then deltas.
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
}

#[tokio::test(flavor = "current_thread")]
async fn the_newest_operator_takes_control_and_the_helper_releases_input() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    let mut first = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(expect_start(&mut first).await);

    let mut second = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    // The late joiner gets the cached state and a fresh IDR.
    assert!(
        granted(&next_json(&mut second).await),
        "the newest operator controls"
    );
    assert_eq!(next_json(&mut second).await, config(1));
    assert_eq!(next_binary(&mut second).await, b"\x01avcc-1");
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    assert!(
        !granted(&next_json(&mut first).await),
        "the first lost the lease"
    );

    send(&mut first, &pointer(1)).await;
    assert!(matches!(
        next_json(&mut first).await,
        ScreenServerMessage::Error { code, .. } if code == "control_not_held"
    ));
    send(&mut first, &ScreenClientMessage::ClaimControl).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(
        granted(&next_json(&mut first).await),
        "claiming takes it back"
    );
    assert!(!granted(&next_json(&mut second).await));
    send(&mut first, &pointer(1)).await;
    assert_eq!(helper.recv().await, pointer(1));

    // The controller leaving releases its input.
    first.close(None).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
}

#[tokio::test(flavor = "current_thread")]
async fn a_full_queue_drops_deltas_until_the_next_keyframe() {
    let queue = ClientQueue::default();
    let frame = |tag: ScreenTag| Bytes::from(vec![tag.byte(); 16]);
    assert_eq!(
        queue.push_video(ScreenTag::AvcConfig, frame(ScreenTag::AvcConfig)),
        Pushed::Queued
    );
    assert_eq!(
        queue.push_video(ScreenTag::KeyFrame, frame(ScreenTag::KeyFrame)),
        Pushed::Queued
    );
    for _ in 2..MAX_QUEUED_VIDEO_FRAMES {
        assert_eq!(
            queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
            Pushed::Queued
        );
    }
    assert_eq!(
        queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
        Pushed::NeedKeyframe,
        "the first drop asks for a keyframe"
    );
    // Draining makes room, but deltas stay useless until an IDR.
    for _ in 0..MAX_QUEUED_VIDEO_FRAMES {
        queue.next().await.unwrap();
    }
    assert_eq!(
        queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
        Pushed::Dropped,
        "later deltas drop without asking again"
    );
    queue.push_text("{}".into());
    assert_eq!(
        queue.push_video(ScreenTag::KeyFrame, frame(ScreenTag::KeyFrame)),
        Pushed::Queued
    );
    assert_eq!(
        queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
        Pushed::Queued
    );
    assert_eq!(
        queue.next().await.unwrap(),
        Outbound::Text("{}".into()),
        "control keeps its place"
    );
    assert!(matches!(
        queue.next().await.unwrap(),
        Outbound::Video {
            tag: ScreenTag::KeyFrame,
            ..
        }
    ));
    // A client that never reads its control messages is closed.
    for _ in 0..=MAX_QUEUED_CONTROL {
        queue.push_text("{}".into());
    }
    assert_eq!(queue.next().await, Err((CLOSE_TOO_SLOW, "client too slow")));
}

#[tokio::test(flavor = "current_thread")]
async fn a_client_that_falls_behind_makes_the_hub_ask_for_a_keyframe() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    // A client that never reads its queue.
    let handle = server.hub.join(false, server.socket_path()).await.unwrap();
    for _ in 0..MAX_QUEUED_VIDEO_FRAMES {
        helper.send(video_frame(ScreenTag::DeltaFrame, b"d"));
    }
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    let state = crate::lock(&handle.queue.state);
    assert!(state.awaiting_keyframe, "deltas drop until the next IDR");
    assert!(
        state.video_frames <= MAX_QUEUED_VIDEO_FRAMES,
        "the queue stays bounded"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_revoked_session_closes_with_4401() {
    let server = serve(Some(true)).await;
    server.enable();
    let _helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    let session_id = server
        .auth
        .authenticate_bearer(&token)
        .unwrap()
        .unwrap()
        .session_id;
    let mut socket = open(&server, "", Some(&token)).await.unwrap();
    expect_start(&mut socket).await;
    server
        .auth
        .revoke_session(None, &session_id)
        .unwrap()
        .unwrap();
    match next(&mut socket).await {
        tungstenite::Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), CLOSE_REVOKED);
        }
        other => panic!("expected a close frame, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_helper_link_closes_after_the_last_viewer() {
    let server = serve(Some(true)).await;
    server.enable();
    let _helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:read"]);
    let mut socket = open(&server, "", Some(&token)).await.unwrap();
    expect_start(&mut socket).await;
    assert!(server.hub.lock().link.is_some(), "a viewer keeps the link");
    socket.close(None).await.unwrap();
    for _ in 0..100 {
        if server.hub.lock().link.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the link outlived its last viewer");
}

#[tokio::test(flavor = "current_thread")]
async fn a_full_queue_keeps_the_newest_avcc_ahead_of_the_recovery_idr() {
    let queue = ClientQueue::default();
    let frame = |tag: ScreenTag| Bytes::from(vec![tag.byte(); 16]);
    queue.push_video(ScreenTag::AvcConfig, Bytes::from_static(b"\x01new"));
    queue.push_video(ScreenTag::KeyFrame, frame(ScreenTag::KeyFrame));
    while queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)) == Pushed::Queued {}
    // The recovery IDR finds the queue full: stale video goes, the avcC it needs stays.
    assert_eq!(
        queue.push_video(ScreenTag::KeyFrame, Bytes::from_static(b"\x02idr")),
        Pushed::Queued
    );
    assert_eq!(
        queue.next().await.unwrap(),
        Outbound::Video {
            tag: ScreenTag::AvcConfig,
            frame: Bytes::from_static(b"\x01new")
        },
        "the avcC survives the purge"
    );
    assert_eq!(
        queue.next().await.unwrap(),
        Outbound::Video {
            tag: ScreenTag::KeyFrame,
            frame: Bytes::from_static(b"\x02idr")
        },
        "then the IDR it configures"
    );
    let state = crate::lock(&queue.state);
    assert_eq!(
        (state.video_frames, state.video_bytes),
        (0, 0),
        "counts follow"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_viewer_spamming_keyframe_requests_cannot_break_the_link() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:read"]);
    let mut spammer = open(&server, "", Some(&token)).await.unwrap();
    expect_start(&mut spammer).await;
    let mut other = open(&server, "", Some(&token)).await.unwrap();
    for _ in 0..(HELPER_QUEUE * 4) {
        send(&mut spammer, &ScreenClientMessage::RequestKeyframe).await;
    }
    send(&mut spammer, &ScreenClientMessage::Ping { ts: Some(1) }).await;
    // The other viewer's own join asks once; the spam adds nothing while that is unanswered.
    assert_eq!(helper.recv().await, ScreenClientMessage::RequestKeyframe);
    while !matches!(next(&mut spammer).await, tungstenite::Message::Text(t) if t.contains("pong")) {
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), helper.from_server.recv())
            .await
            .is_err(),
        "coalesced: the helper hears one request"
    );
    let link = server.hub.lock();
    let link = link.link.as_ref().expect("the link survives");
    assert!(!link.broken, "never marked broken");
    assert_eq!(link.clients.len(), 2, "no viewer was dropped");
    drop(other.close(None));
}

#[tokio::test(flavor = "current_thread")]
async fn a_clipboard_reply_goes_only_to_the_controller_that_asked() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    let mut first = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(expect_start(&mut first).await);
    send(&mut first, &ScreenClientMessage::GetClipboard).await;
    assert_eq!(helper.recv().await, ScreenClientMessage::GetClipboard);

    // The second takes the lease before the helper answers the first.
    let mut second = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    assert!(granted(&next_json(&mut second).await));
    assert!(!granted(&next_json(&mut first).await));
    helper.send(json_frame(&ScreenServerMessage::Clipboard {
        text: "first's secret".into(),
    }));
    // The second's own request is answered; the stale reply went to no one.
    send(&mut second, &ScreenClientMessage::GetClipboard).await;
    helper.recv().await; // the late joiner's keyframe request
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
    loop {
        match next(&mut first).await {
            tungstenite::Message::Binary(bytes) if bytes.as_ref() == b"\x02k" => break,
            tungstenite::Message::Text(text) => assert!(
                !text.contains("clipboard"),
                "the first never sees clipboard text: {text}"
            ),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn turning_the_screen_view_off_closes_live_viewers() {
    let server = serve(Some(true)).await;
    server.enable();
    let mut helper = FakeHelper::listen(&server.socket_path());
    let token = server.session(&["terminal:operate"]);
    let mut socket = open(&server, "", Some(&token)).await.unwrap();
    assert_eq!(helper.recv().await, ScreenClientMessage::ReleaseAll);
    expect_start(&mut socket).await;
    screen_config::save(&server.config_path(), &ScreenConfig::default()).unwrap();
    let started = Instant::now();
    loop {
        match next(&mut socket).await {
            tungstenite::Message::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), CLOSE_SCREEN_DISABLED);
                break;
            }
            tungstenite::Message::Close(None) => panic!("closed without a code"),
            _ => {}
        }
    }
    assert!(
        started.elapsed() < CONFIG_POLL * 3,
        "promptly: {:?}",
        started.elapsed()
    );
    // No `release_all` follows: the helper releases input itself when the socket closes.
    assert!(
        tokio::time::timeout(Duration::from_secs(2), helper.from_server.recv())
            .await
            .expect("the helper sees the hang-up")
            .is_none(),
        "the helper link closes with nothing more written"
    );
    assert!(server.hub.lock().link.is_none(), "no link stays");
}

#[tokio::test(flavor = "current_thread")]
async fn two_first_viewers_share_one_helper_connection() {
    let server = serve(Some(true)).await;
    server.enable();
    let listener = UnixListener::bind(server.socket_path()).unwrap();
    let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = accepts.clone();
    tokio::spawn(async move {
        let mut streams = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            streams.push(stream);
        }
    });
    let (a, b) = tokio::join!(
        server.hub.join(false, server.socket_path()),
        server.hub.join(false, server.socket_path()),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        accepts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one dial"
    );
    let state = server.hub.lock();
    assert_eq!(state.link.as_ref().map(|l| l.clients.len()), Some(2));
    drop(state);
    drop((a, b));
}
