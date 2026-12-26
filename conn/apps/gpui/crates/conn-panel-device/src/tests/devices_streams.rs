//! A device's connections, against a local relay that takes each token once, as a Mac's does.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_client::device_hub::{DeviceInputCommand, DevicePlatform, TouchPhase, relay_http_client};
use conn_orbit::hub::BoxFuture;
use conn_orbit::{HubError, HubRequest, HubResponse, HubTransport, OrbitFleetClient};
use futures::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::DeviceFleet;
use crate::stream::{
    DeviceKey, DeviceSource, StreamStatus, StreamUiEvent, start_event_log_stream,
    start_stream_session,
};

/// The Hub and the Mac's relay behind it.
#[derive(Default)]
struct Mac {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    issued: usize,
    /// Tokens nobody used yet, with their scope.
    live: Vec<(String, String)>,
    /// The Hub's answer to a token request instead of a token.
    denies: Option<(u16, &'static str)>,
    /// The relay refuses input sockets whatever their token.
    refuses_input: bool,
    /// Video ends after its first picture.
    drops_video: bool,
    /// The emulator that starts under a new ID.
    pixel_runs: bool,
    /// Each admitted connection: its scope and its path with query.
    served: Vec<(String, String)>,
    refused: usize,
    input: Vec<Vec<u8>>,
    other_calls: Vec<String>,
}

impl HubTransport for Mac {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let mut state = self.state.lock().unwrap();
        let (status, body) = if request.path == "/nodes/mini/devices/token" {
            if let Some((status, code)) = state.denies {
                (status, json!({"error": {"code": code, "message": ""}}))
            } else {
                state.issued += 1;
                let token = format!("synthetic-token-{}", state.issued);
                let scope = request.query["scope"].clone();
                state.live.push((token.clone(), scope));
                let url = "http://10.44.0.9:3790";
                (
                    200,
                    json!({"data": {"token": token, "url": url, "expires_at": 2_000_000_000}}),
                )
            }
        } else {
            state.other_calls.push(request.path);
            (503, json!({}))
        };
        Box::pin(async move {
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

fn jpeg() -> Vec<u8> {
    let picture = image::RgbImage::from_pixel(8, 16, image::Rgb([200, 40, 40]));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut out)
        .encode_image(&picture)
        .unwrap();
    out
}

impl Mac {
    /// Starts the relay and answers how to reach the Mac through it.
    async fn start() -> (Arc<Self>, DeviceSource) {
        let mac = Arc::new(Self::default());
        let relay = mac.clone().relay().await;
        let source = DeviceSource {
            node: "mini".to_owned(),
            hub: OrbitFleetClient::new(mac.clone()),
            http: relay_http_client().unwrap(),
            relay: Some(relay),
        };
        (mac, source)
    }

    async fn relay(self: Arc<Self>) -> url::Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(self.clone().serve(tcp));
            }
        });
        url::Url::parse(&url).unwrap()
    }

    /// Spends the token of the request in `head`. `None` refuses the connection.
    fn admit(&self, head: &str) -> Result<String, u16> {
        let mut state = self.state.lock().unwrap();
        let target = head.split(' ').nth(1).unwrap().to_owned();
        let token = head.lines().find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("authorization")
                .then(|| value.trim().strip_prefix("Bearer "))?
        });
        let held = token.and_then(|token| state.live.iter().position(|(live, _)| live == token));
        let Some(held) = held else {
            state.refused += 1;
            return Err(401);
        };
        let input = target.contains("/helper/ws") || target.contains("/serve-emu/ws");
        if input && (state.refuses_input || state.live[held].1 != "operate") {
            state.refused += 1;
            return Err(403);
        }
        let (_, scope) = state.live.remove(held);
        state.served.push((scope, target.clone()));
        Ok(target)
    }

    async fn serve(self: Arc<Self>, mut tcp: TcpStream) {
        let mut head = vec![0; 8192];
        let length = tcp.peek(&mut head).await.unwrap_or(0);
        let head = String::from_utf8_lossy(&head[..length]).into_owned();
        if length == 0 {
            return;
        }
        let target = match self.admit(&head) {
            Ok(target) => target,
            Err(status) => {
                let answer = format!(
                    "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = tcp.read(&mut [0; 8192]).await;
                let _ = tcp.write_all(answer.as_bytes()).await;
                return;
            }
        };
        if target.starts_with("/v1/devices") || target.contains("/ws") {
            let socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            return if target.starts_with("/v1/devices") {
                self.typed(socket).await;
            } else {
                self.input(socket, &target).await;
            };
        }
        let _ = tcp.read(&mut [0; 8192]).await;
        let (kind, body) = if target.contains("stream.avcc") {
            let picture = jpeg();
            let mut envelope = u32::try_from(picture.len() + 1)
                .unwrap()
                .to_be_bytes()
                .to_vec();
            envelope.push(4);
            envelope.extend(picture);
            ("application/octet-stream", envelope)
        } else if target.contains("/appstate") {
            (
                "text/event-stream",
                b"data: {\"bundleId\":\"dev.example\"}\n\n".to_vec(),
            )
        } else if target.contains("/event-log/events") {
            let entry = r#"{"event":{"id":1,"timestamp":"2026-12-26T09:00:00Z","kind":"tap","summary":"tap"}}"#;
            (
                "text/event-stream",
                format!("data: {entry}\n\n").into_bytes(),
            )
        } else {
            ("text/plain", Vec::new())
        };
        let answer =
            format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nConnection: close\r\n\r\n");
        let _ = tcp.write_all(answer.as_bytes()).await;
        let _ = tcp.write_all(&body).await;
        if !(target.contains("stream.avcc") && self.state.lock().unwrap().drops_video) {
            // The stream stays open until the client leaves.
            let _ = tcp.read(&mut [0; 16]).await;
        }
    }

    async fn typed(&self, mut socket: tokio_tungstenite::WebSocketStream<TcpStream>) {
        while let Some(Ok(message)) = socket.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            let reply = match request["op"].as_str().unwrap() {
                "inventory" => {
                    let runs = self.state.lock().unwrap().pixel_runs;
                    let pixel = if runs { "emulator-5554" } else { "Pixel_9" };
                    json!({"type": "inventory", "devices": [
                        {"id": "UDID-1", "name": "iPhone 16", "platform": "ios", "running": true},
                        {"id": pixel, "name": "Pixel 9", "platform": "android", "running": runs}
                    ]})
                }
                "session" => {
                    self.state.lock().unwrap().pixel_runs |= request["start"] == true;
                    json!({"type": "session", "session_id": "s1", "width": 8, "height": 16})
                }
                _ => json!({"type": "done"}),
            };
            let _ = socket.send(Message::text(reply.to_string())).await;
        }
    }

    async fn input(&self, mut socket: tokio_tungstenite::WebSocketStream<TcpStream>, target: &str) {
        if target.contains("serve-sim") {
            let _ = socket
                .send(Message::Binary(
                    vec![conn_client::device_hub::IOS_TAG_INPUT_ADMITTED].into(),
                ))
                .await;
        }
        while let Some(Ok(message)) = socket.next().await {
            if message.is_binary() || message.is_text() {
                let data = message.into_data().to_vec();
                self.state.lock().unwrap().input.push(data);
            }
        }
    }

    fn served(&self, path: &str) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let matches = state
            .served
            .iter()
            .filter(|(_, target)| target.contains(path));
        matches.map(|(scope, _)| scope.clone()).collect()
    }
}

fn key(platform: DevicePlatform) -> DeviceKey {
    let device_id = match platform {
        DevicePlatform::Ios => "UDID-1",
        DevicePlatform::Android => "emulator-5554",
    };
    DeviceKey {
        node: "mini".to_owned(),
        device_id: device_id.to_owned(),
        platform,
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Every connection spends a new token of the scope it needs, also after a drop, and no request names a ticket.
#[tokio::test]
async fn devices_ios_streams_reconnect_with_fresh_scoped_tokens() {
    let (mac, source) = Mac::start().await;
    mac.state.lock().unwrap().drops_video = true;
    let (handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Ios));
    until("two video connections", || {
        mac.served("stream.avcc").len() >= 2
    })
    .await;
    until("the input socket", || mac.served("/helper/ws").len() == 1).await;
    let mut foreground = None;
    while foreground.is_none() {
        let event = receivers.events_rx.recv().await.expect("events");
        if let StreamUiEvent::ForegroundApp(app) = event {
            foreground = app;
        }
    }
    assert_eq!(foreground.unwrap().id, "dev.example");
    assert!(receivers.decoded_slot.take().is_some(), "a picture arrived");
    until("a touch", || {
        handle.send_input(DeviceInputCommand::Touch {
            phase: TouchPhase::Begin,
            x: 0.5,
            y: 0.5,
        });
        !mac.state.lock().unwrap().input.is_empty()
    })
    .await;

    let state = mac.state.lock().unwrap();
    assert_eq!(state.refused, 0, "no token was used twice");
    for (scope, target) in &state.served {
        let wants = if target.contains("/helper/ws") {
            "operate"
        } else {
            "read"
        };
        assert_eq!(scope, wants, "{target}");
        assert!(!target.to_ascii_lowercase().contains("ticket"), "{target}");
        assert!(!target.contains("synthetic"), "a token in a URL: {target}");
        assert!(
            target.starts_with("/v1/devices")
                || target.starts_with("/api/device-hub/vendor/serve-sim/"),
            "{target}"
        );
    }
    let scopes: HashSet<_> = state
        .served
        .iter()
        .map(|(scope, _)| scope.as_str())
        .collect();
    assert_eq!(scopes, HashSet::from(["read", "operate"]), "never `agent`");
    assert!(state.other_calls.is_empty(), "{:?}", state.other_calls);
    assert!(!format!("{handle:?}").contains("synthetic"));
}

#[tokio::test]
async fn devices_android_streams_and_types_over_one_operate_socket() {
    let (mac, source) = Mac::start().await;
    let (handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Android));
    until("text", || {
        handle.send_input(DeviceInputCommand::AndroidText("hi".to_owned()));
        let state = mac.state.lock().unwrap();
        state
            .input
            .iter()
            .any(|data| String::from_utf8_lossy(data).contains("hi"))
    })
    .await;
    let served = mac.state.lock().unwrap().served.clone();
    assert_eq!(served.len(), 1, "{served:?}");
    assert_eq!(served[0].0, "operate");
    assert_eq!(
        served[0].1,
        "/api/device-hub/vendor/serve-emu/ws?device=emulator-5554&frame-meta=1"
    );
    drop(handle);
    while receivers.events_rx.recv().await.is_some() {}
}

/// Losing the grant ends the stream with a reason: the Hub gives no further token, and none is asked for again.
#[tokio::test]
async fn devices_a_revoked_stream_stops_and_says_why() {
    let (mac, source) = Mac::start().await;
    mac.state.lock().unwrap().drops_video = true;
    let (handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Ios));
    until("video", || !mac.served("stream.avcc").is_empty()).await;
    mac.state.lock().unwrap().denies = Some((403, "node_access.required"));
    let error = loop {
        let event = receivers.events_rx.recv().await.expect("a reason");
        let text = format!("{event:?}");
        assert!(!text.contains("synthetic"), "{text}");
        if let StreamUiEvent::Status(StreamStatus::Error(error)) = event {
            break error;
        }
    };
    assert_eq!(error, "This device has no access to mini.");
    let connections = mac.state.lock().unwrap().served.len();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(mac.state.lock().unwrap().served.len(), connections);
    drop(handle);
}

/// A relay that refuses the scope keeps the picture and stops asking for input.
#[tokio::test]
async fn devices_refused_input_leaves_the_video_watchable() {
    let (mac, source) = Mac::start().await;
    mac.state.lock().unwrap().refuses_input = true;
    let (handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Ios));
    let detail = loop {
        if let StreamUiEvent::InputConnected { connected, detail } =
            receivers.events_rx.recv().await.expect("events")
        {
            assert!(!connected);
            break detail.expect("a reason");
        }
    };
    assert_eq!(
        detail,
        "This connection is not allowed to do that on the Mac."
    );
    until("video", || !mac.served("stream.avcc").is_empty()).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(mac.state.lock().unwrap().refused, 1, "asked once");
    assert!(!handle.is_cancelled());
}

/// Starting takes `operate`, reading the list again takes `read`, and the emulator is followed to its new ID.
#[tokio::test]
async fn devices_a_started_emulator_is_found_under_its_new_id() {
    let (mac, source) = Mac::start().await;
    let stopped = serde_json::from_value(json!({
        "id": "Pixel_9", "name": "Pixel 9", "platform": "android", "running": false,
    }))
    .unwrap();
    let running = crate::fleet::start_device(&source, &stopped).await.unwrap();
    assert!(running.running);
    assert_eq!(running.id, "emulator-5554");
    assert_eq!(mac.served("/v1/devices"), ["operate", "read"]);
}

#[tokio::test]
async fn devices_event_log_reads_with_a_token_of_its_own() {
    let (mac, source) = Mac::start().await;
    let (_handle, mut batches) = start_event_log_stream(source, key(DevicePlatform::Ios));
    let batch = tokio::time::timeout(Duration::from_secs(8), batches.recv())
        .await
        .expect("in time")
        .expect("a batch");
    assert_eq!(batch.entries[0].summary, "tap");
    assert_eq!(mac.served("/event-log/events"), ["read"]);
}

/// The Mac goes away and comes back, with agents off throughout: the thread keeps its device, and it streams again.
#[gpui_kit::test]
fn devices_the_open_device_disconnects_with_its_mac_and_returns(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (mac, source) = conn_ui::RT.block_on(Mac::start());
    let (window, panel) = mount(cx);
    let registry = |cx: &mut TestAppContext, online: bool| {
        let status = if online { "ready" } else { "offline" };
        let node = serde_json::from_value(json!({
            "name": "mini", "host": "mini", "platform": "macos", "online": online,
            "settings": {"remote_control": false, "devices": true, "devices_allow_agents": false},
            "devices": {"ios": status, "android": status},
        }))
        .expect("node");
        let fleet = DeviceFleet {
            read: next_read(),
            nodes: Some(vec![node]),
            hub: Some(source.hub.clone()),
            ..DeviceFleet::default()
        };
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.hub.relay = source.relay.clone();
                p.set_fleet(fleet, cx);
            });
        });
    };
    let wait = |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&DevicePanel) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if cx.read(|cx| done(panel.read(cx))) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    registry(cx, true);
    show(cx, &panel, true);
    let open = "Open iPhone 16 on mini";
    wait(cx, "the list", &|p| {
        p.hub.inventories["mini"].devices.is_some()
    });
    assert!(labels(cx, window).iter().any(|label| label == open));
    cx.update_window(window, |_, window, cx| {
        window.click("device-open-mini-UDID-1", cx)
    })
    .expect("window");
    wait(cx, "input", &|p| p.input_connected);

    registry(cx, false);
    cx.read(|cx| {
        let panel = panel.read(cx);
        assert!(panel.stream_session.is_none() && !panel.has_active_stream());
        assert!(panel.open_device().is_some(), "the thread keeps its device");
    });
    let rows = labels(cx, window);
    let away = "mini is offline. It reconnects when the Mac returns.";
    assert!(rows.iter().any(|label| label == away), "{rows:?}");

    let before = mac.served("/helper/ws").len();
    registry(cx, true);
    wait(cx, "input again", &|p| p.input_connected);
    assert!(mac.served("/helper/ws").len() > before);
    assert_eq!(mac.state.lock().unwrap().refused, 0);

    // Hiding the panel ends it: nothing decodes out of sight.
    show(cx, &panel, false);
    assert!(!cx.read(|cx| panel.read(cx).has_active_stream()));
}
