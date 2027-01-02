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
use crate::stream::{
    DecodedFrame, DecodedFrameSlot, DeviceKey, DeviceSource, StreamSessionReceivers, StreamStatus,
    StreamUiEvent, start_event_log_stream, start_stream_session, start_stream_session_within,
};
use crate::{DeviceFleet, HOST_SCREEN_WAIT, HostScreen};

/// The Hub and the Mac's relay behind it.
#[derive(Default)]
struct Mac {
    state: Mutex<State>,
    /// Ends the input sockets served so far, also one that is still being accepted.
    dropped: tokio::sync::watch::Sender<()>,
    /// Lets devices that [`State::boots_slowly`] finish.
    booted: tokio::sync::Notify,
}

#[derive(Default)]
struct State {
    issued: usize,
    /// Of those, the ones to read with.
    reads: usize,
    /// A start waits for [`Mac::booted`].
    boots_slowly: bool,
    /// The device boots, and what the relay does with it next fails, such as its first screenshot.
    fails_after_boot: bool,
    /// Tokens nobody used yet, with their scope.
    live: Vec<(String, String)>,
    /// The Hub's answer to a token request instead of a token.
    denies: Option<(u16, &'static str)>,
    /// How long a token request keeps its thread, as on a busy machine.
    stalls: Duration,
    /// The relay refuses input sockets whatever their token.
    refuses_input: bool,
    /// Video ends after its first picture.
    drops_video: bool,
    /// Video connections open and stay silent.
    silent: bool,
    /// So does H.264 video alone.
    silent_avcc: bool,
    /// Video and input connections are refused with `502` once this many were let through, as with a wedged engine.
    engine_fails_after: Option<usize>,
    engine_failures: usize,
    /// The device list never comes.
    inventory_hangs: bool,
    /// The connection closes instead of the device list.
    inventory_drops: bool,
    /// What the Mac lists: ID, name, platform and whether it runs.
    devices: Vec<(String, &'static str, &'static str, bool)>,
    /// Each admitted connection: its scope and its path with query.
    served: Vec<(String, String)>,
    refused: usize,
    input: Vec<Vec<u8>>,
    other_calls: Vec<String>,
    /// Where the Screen of `nick`, another Mac, answers.
    nick_screen: Option<String>,
}

impl HubTransport for Mac {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let mut state = self.state.lock().unwrap();
        let (status, body) = if request.path == "/nodes/mini/devices/token" {
            std::thread::sleep(state.stalls);
            if let Some((status, code)) = state.denies {
                (status, json!({"error": {"code": code, "message": ""}}))
            } else {
                state.issued += 1;
                let token = format!("synthetic-token-{}", state.issued);
                let scope = request.query["scope"].clone();
                state.reads += usize::from(scope == "read");
                state.live.push((token.clone(), scope));
                let url = "http://10.44.0.9:3790";
                (
                    200,
                    json!({"data": {"token": token, "url": url, "expires_at": 2_000_000_000}}),
                )
            }
        } else if request.path == "/nodes/nick/remote-control/token" {
            let url = state.nick_screen.clone().expect("nick shares its screen");
            (
                200,
                json!({"data": {"token": "synthetic", "url": url, "expires_at": 2_000_000_000}}),
            )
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
        mac.lists(&[
            ("UDID-1", "iPhone 16", "ios", true),
            ("emulator-5554", "Pixel_9", "android", true),
        ]);
        let relay = mac.clone().relay().await;
        let source = DeviceSource {
            node: "mini".to_owned(),
            hub: OrbitFleetClient::new(mac.clone()),
            http: relay_http_client().unwrap(),
            refused: Arc::default(),
            lost: Arc::default(),
            relay: Some(relay),
        };
        (mac, source)
    }

    fn lists(&self, devices: &[(&str, &'static str, &'static str, bool)]) {
        let own = |(id, name, platform, runs): &(&str, _, _, _)| {
            ((*id).to_owned(), *name, *platform, *runs)
        };
        self.state.lock().unwrap().devices = devices.iter().map(own).collect();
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
        if input || target.contains("/stream.") {
            let video =
                |path: &str| path.contains("/stream.avcc") || path.contains("/serve-emu/ws");
            let through = state.served.iter().filter(|(_, path)| video(path)).count();
            if state
                .engine_fails_after
                .is_some_and(|limit| through >= limit)
            {
                state.engine_failures += 1;
                return Err(502);
            }
        }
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
        // Before the connection counts as served, so a drop after that reaches it.
        let dropped = self.dropped.subscribe();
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
                self.input(socket, &target, dropped).await;
            };
        }
        let _ = tcp.read(&mut [0; 8192]).await;
        let silent = {
            let state = self.state.lock().unwrap();
            (state.silent && target.contains("/stream."))
                || (state.silent_avcc && target.contains("/stream.avcc"))
        };
        if silent {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: video/x\r\nConnection: close\r\n\r\n";
            let _ = tcp.write_all(head.as_bytes()).await;
            let _ = tcp.read(&mut [0; 16]).await;
            return;
        }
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
        } else if target.contains("/stream.mjpeg") {
            // Enough to wake the helper for the input socket.
            ("multipart/x-mixed-replace", b"--frame".to_vec())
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
            if request["op"] == "inventory" && self.state.lock().unwrap().inventory_drops {
                return;
            }
            if request["op"] == "inventory" && self.state.lock().unwrap().inventory_hangs {
                std::future::pending::<()>().await;
            }
            let boots = request["start"] == true && self.state.lock().unwrap().boots_slowly;
            if boots {
                self.booted.notified().await;
            }
            let reply = match request["op"].as_str().unwrap() {
                "inventory" => {
                    let devices: Vec<_> = self
                        .state
                        .lock()
                        .unwrap()
                        .devices
                        .iter()
                        .map(|(id, name, platform, runs)| {
                            json!({"id": id, "name": name, "platform": platform, "running": runs})
                        })
                        .collect();
                    json!({"type": "inventory", "devices": devices})
                }
                "session" => {
                    let mut state = self.state.lock().unwrap();
                    for device in &mut state.devices {
                        if request["start"] == true && request["device_id"] == device.0.as_str() {
                            device.3 = true;
                            device.0 = "emulator-5558".to_owned();
                        }
                    }
                    if state.fails_after_boot && request["start"] == true {
                        json!({"type": "error", "error": "failed"})
                    } else {
                        json!({"type": "session", "session_id": "s1", "width": 8, "height": 16})
                    }
                }
                "shutdown" => {
                    let mut state = self.state.lock().unwrap();
                    let meant = state.devices.iter_mut().find(|device| {
                        request["device_id"] == device.0.as_str() && request["name"] == device.1
                    });
                    match meant {
                        Some(device) => {
                            device.3 = false;
                            json!({"type": "done"})
                        }
                        None => json!({"type": "error", "error": "device_not_found"}),
                    }
                }
                _ => json!({"type": "done"}),
            };
            let _ = socket.send(Message::text(reply.to_string())).await;
        }
    }

    async fn input(
        &self,
        mut socket: tokio_tungstenite::WebSocketStream<TcpStream>,
        target: &str,
        mut dropped: tokio::sync::watch::Receiver<()>,
    ) {
        if target.contains("serve-sim") {
            let _ = socket
                .send(Message::Binary(
                    vec![conn_client::device_hub::IOS_TAG_INPUT_ADMITTED].into(),
                ))
                .await;
        }
        loop {
            let next = tokio::select! {
                next = socket.next() => next,
                _ = dropped.changed() => return,
            };
            let Some(Ok(message)) = next else { return };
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
    let (device_id, name) = match platform {
        DevicePlatform::Ios => ("UDID-1", "iPhone 16"),
        DevicePlatform::Android => ("emulator-5554", "Pixel_9"),
    };
    DeviceKey {
        node: "mini".to_owned(),
        device_id: device_id.to_owned(),
        name: name.to_owned(),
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
    let socket = "/api/device-hub/vendor/serve-emu/ws?device=emulator-5554&frame-meta=1";
    let expected = [("read", "/v1/devices"), ("operate", socket)];
    assert_eq!(
        served,
        expected.map(|(scope, path)| (scope.to_owned(), path.to_owned())),
        "it is checked to be the emulator meant, then opened"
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
    mac.lists(&[
        ("emulator-5554", "Pixel_8", "android", true),
        ("Pixel_9", "Pixel_9", "android", false),
    ]);
    let stopped = serde_json::from_value(json!({
        "id": "Pixel_9", "name": "Pixel_9", "platform": "android", "running": false,
    }))
    .unwrap();
    let started = crate::fleet::start_device(&source, &stopped).await;
    let crate::fleet::Listed::Read(Ok(listed)) = started.listed else {
        panic!("the list from after the boot");
    };
    assert_eq!(listed.len(), 2);
    let running = started.device.unwrap();
    assert!(running.running);
    assert_eq!(running.id, "emulator-5558");
    assert_eq!(mac.served("/v1/devices"), ["operate", "read"]);
}

/// The last status of a stream whose task ended, after everything it still had queued.
async fn last_status(mut receivers: crate::stream::StreamSessionReceivers) -> StreamStatus {
    let mut last = None;
    let drain = async {
        while let Some(event) = receivers.events_rx.recv().await {
            if let StreamUiEvent::Status(status) = event {
                last = Some(status);
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(12), drain)
        .await
        .expect("the stream ends");
    last.expect("a status")
}

/// The statuses a stream sends, up to its `pictures`th `Streaming`.
async fn statuses(receivers: &mut StreamSessionReceivers, pictures: usize) -> Vec<StreamStatus> {
    let mut sent = Vec::new();
    let read = async {
        while sent
            .iter()
            .filter(|s| **s == StreamStatus::Streaming)
            .count()
            < pictures
        {
            if let StreamUiEvent::Status(status) = receivers.events_rx.recv().await.expect("events")
            {
                sent.push(status);
            }
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(12), read).await;
    assert!(ended.is_ok(), "no picture reported after {sent:?}");
    sent
}

/// A stream says that it has a picture in line with its other statuses: never that it connects before that without a
/// reason, and again after each lost connection.
#[tokio::test]
async fn devices_a_stream_reports_its_pictures_in_line_with_its_statuses() {
    let (_mac, source) = Mac::start().await;
    let (_handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Ios));
    assert_eq!(statuses(&mut receivers, 1).await, [StreamStatus::Streaming]);

    let (mac, source) = Mac::start().await;
    mac.state.lock().unwrap().drops_video = true;
    let (_handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Ios));
    let retry = StreamStatus::Connecting(Some("Connecting video…".to_owned()));
    assert_eq!(
        statuses(&mut receivers, 3).await,
        [
            StreamStatus::Streaming,
            retry.clone(),
            StreamStatus::Streaming,
            retry,
            StreamStatus::Streaming,
        ]
    );
}

const NO_VIDEO: &str = "No video received from the device. Reconnect to try again.";

/// Waits for the error that puts Reconnect on the screen.
async fn final_error(receivers: &mut crate::stream::StreamSessionReceivers) -> String {
    loop {
        let event = receivers.events_rx.recv().await.expect("a status");
        if let StreamUiEvent::Status(StreamStatus::Error(error)) = event {
            return error;
        }
    }
}

/// A helper that takes the connection and sends nothing ends in an error the user can act on, on both platforms.
#[tokio::test]
async fn devices_a_silent_stream_ends_with_a_reason() {
    for platform in [DevicePlatform::Ios, DevicePlatform::Android] {
        let (mac, source) = Mac::start().await;
        mac.state.lock().unwrap().silent = true;
        let (handle, mut receivers) = start_stream_session(source, key(platform));
        let error = tokio::time::timeout(Duration::from_secs(12), final_error(&mut receivers))
            .await
            .expect("it does not connect for ever");
        assert_eq!(error, NO_VIDEO);
        if platform == DevicePlatform::Ios {
            assert_eq!(mac.served("stream.avcc").len(), 1);
            assert!(!mac.served("stream.mjpeg").is_empty());
        }
        drop(handle);
    }
}

/// Attempts that fail at once do not start the wait for a picture over, on either platform. A stream that had pictures
/// before the engine broke ends the same way.
#[tokio::test]
async fn devices_an_engine_that_keeps_failing_ends_with_a_reason() {
    for (platform, pictures_first) in [
        (DevicePlatform::Android, false),
        (DevicePlatform::Ios, false),
        (DevicePlatform::Ios, true),
    ] {
        let (mac, source) = Mac::start().await;
        {
            let mut state = mac.state.lock().unwrap();
            state.engine_fails_after = Some(usize::from(pictures_first));
            state.drops_video = true;
        }
        let started = Instant::now();
        let (_handle, mut receivers) = start_stream_session(source, key(platform));
        let error = tokio::time::timeout(Duration::from_secs(25), final_error(&mut receivers))
            .await
            .expect("it does not connect for ever");
        assert_eq!(error, NO_VIDEO, "{platform:?}");
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "not at the first failure"
        );
        assert!(
            mac.state.lock().unwrap().engine_failures > 1,
            "it tried again"
        );
        assert_eq!(receivers.decoded_slot.take().is_some(), pictures_first);
    }
}

/// The check that the port is still this emulator's counts against the same deadline.
#[tokio::test]
async fn devices_a_stalled_identity_check_ends_with_a_reason() {
    let (mac, source) = Mac::start().await;
    mac.state.lock().unwrap().inventory_hangs = true;
    let (_handle, receivers) = start_stream_session(source, key(DevicePlatform::Android));
    let error = StreamStatus::Error(NO_VIDEO.to_owned());
    assert_eq!(last_status(receivers).await, error);
    assert!(mac.served("/serve-emu/ws").is_empty());
}

/// A refusal stays the last word, also with the decoder still working off its queue.
#[tokio::test]
async fn devices_a_denied_android_stream_keeps_its_reason() {
    for connected_first in [false, true] {
        let (mac, source) = Mac::start().await;
        let denied = Some((403, "node_access.required"));
        if !connected_first {
            mac.state.lock().unwrap().denies = denied;
        }
        // However slow the machine, the wait for a picture must not end the stream before the refusal.
        let (_handle, receivers) = start_stream_session_within(
            source,
            key(DevicePlatform::Android),
            Duration::from_secs(60),
        );
        if connected_first {
            until("the socket", || !mac.served("/serve-emu/ws").is_empty()).await;
            mac.state.lock().unwrap().denies = denied;
            mac.dropped.send_replace(());
        }
        let reason = StreamStatus::Error("This device has no access to mini.".to_owned());
        assert_eq!(last_status(receivers).await, reason);
    }
}

/// A refusal that comes while its thread is held past the deadline is still the reason, every time.
#[tokio::test]
async fn devices_a_denied_android_stream_keeps_its_reason_past_the_deadline() {
    // Keeps the runtime's timers going, so the deadline is known to be over when the refusal is handled.
    let ticks = conn_ui::RT.spawn(async {
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    for _ in 0..32 {
        let (mac, source) = Mac::start().await;
        {
            let mut state = mac.state.lock().unwrap();
            state.denies = Some((403, "node_access.required"));
            state.stalls = Duration::from_millis(10);
        }
        let android = key(DevicePlatform::Android);
        let (_handle, receivers) = start_stream_session_within(source, android, Duration::ZERO);
        let reason = StreamStatus::Error("This device has no access to mini.".to_owned());
        assert_eq!(last_status(receivers).await, reason);
    }
    ticks.abort();
}

/// Another emulator took the port: its screen is not shown and it gets no input.
#[tokio::test]
async fn devices_a_reused_port_opens_no_socket() {
    let (mac, source) = Mac::start().await;
    mac.lists(&[
        ("emulator-5554", "Pixel_8", "android", true),
        ("emulator-5556", "Pixel_9", "android", true),
    ]);
    let (handle, receivers) = start_stream_session(source, key(DevicePlatform::Android));
    handle.send_input(DeviceInputCommand::AndroidText("secret".to_owned()));
    assert!(matches!(
        last_status(receivers).await,
        StreamStatus::Moved(_)
    ));
    assert!(mac.served("/serve-emu/").is_empty());
    assert!(mac.state.lock().unwrap().input.is_empty());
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

/// A panel on `mini`, whose Simulators are on and agents off.
struct Panel {
    mac: Arc<Mac>,
    source: DeviceSource,
    window: AnyWindowHandle,
    panel: Entity<DevicePanel>,
}

impl Panel {
    fn open(cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        let (mac, source) = conn_ui::RT.block_on(Mac::start());
        let (window, panel) = mount(cx);
        Self {
            mac,
            source,
            window,
            panel,
        }
    }

    /// Hands over a registry with `mini` online or not.
    fn registry(&self, cx: &mut TestAppContext, online: bool) {
        self.hand_over(cx, online, false);
    }

    /// [`Self::registry`], of a Hub that `refused` this device since or not.
    fn hand_over(&self, cx: &mut TestAppContext, online: bool, refused: bool) {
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
            hub: Some(self.source.hub.clone()),
            refused,
            ..DeviceFleet::default()
        };
        cx.update(|cx| {
            self.panel.update(cx, |p, cx| {
                p.hub.relay = self.source.relay.clone();
                p.set_fleet(fleet, cx);
            });
        });
    }

    fn wait(&self, cx: &mut TestAppContext, what: &str, done: impl Fn(&DevicePanel) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
                .expect("window");
            if cx.read(|cx| done(self.panel.read(cx))) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until the Mac's list is read and nothing more is on its way.
    fn listed(&self, cx: &mut TestAppContext) {
        self.wait(cx, "the list", |p| {
            let known = p.hub.inventories.get("mini");
            known.is_some_and(|known| known.devices.is_some() && !known.loading)
        });
    }

    /// How often the Hub was asked: for a token, and for anything else.
    fn asked(&self) -> (usize, usize) {
        let state = self.mac.state.lock().unwrap();
        (state.issued, state.other_calls.len())
    }

    fn click(&self, cx: &mut TestAppContext, id: &'static str) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .expect("window");
    }

    fn shows(&self, cx: &mut TestAppContext, label: &str) -> bool {
        labels(cx, self.window).iter().any(|shown| shown == label)
    }

    fn open_id(&self, cx: &TestAppContext) -> Option<String> {
        cx.read(|cx| {
            let open = self.panel.read(cx).open_device()?;
            open.confirmed.then(|| open.device.id.clone())
        })
    }
}

/// Lets everything on its way arrive and be answered. Every test shares the runtime's few threads, so each round waits
/// until they came around, however busy they are.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..30 {
        cx.run_until_parked();
        conn_ui::RT.block_on(conn_ui::RT.spawn(async {})).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Covering and uncovering the panel asks for nothing.
fn stays_quiet(cx: &mut TestAppContext, on: &Panel) {
    settle(cx);
    let asked = on.asked();
    for _ in 0..2 {
        show(cx, &on.panel, false);
        settle(cx);
        show(cx, &on.panel, true);
        settle(cx);
    }
    assert_eq!(on.asked(), asked, "nobody asked");
}

/// A Mac may be granted to a device the Hub refuses otherwise. Refresh lists its simulators once, whether the Mac was
/// known or came with the answer to that Refresh.
#[gpui_kit::test]
fn devices_refresh_lists_a_granted_macs_simulators_after_a_refusal(cx: &mut TestAppContext) {
    for known in [true, false] {
        let on = Panel::open(cx);
        if known {
            on.hand_over(cx, true, true);
        } else {
            let fleet = DeviceFleet {
                read: next_read(),
                hub: Some(on.source.hub.clone()),
                refused: true,
                ..DeviceFleet::default()
            };
            cx.update(|cx| on.panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
        }
        show(cx, &on.panel, true);
        stays_quiet(cx, &on);
        assert_eq!(on.asked(), (0, 0));
        on.click(
            cx,
            if known {
                "device-refresh"
            } else {
                "device-retry"
            },
        );
        settle(cx);
        // The app read the registry, and the follower was refused again before that.
        on.hand_over(cx, true, true);
        on.listed(cx);
        assert!(on.shows(cx, "Open iPhone 16 on mini"));
        settle(cx);
        assert_eq!(on.asked(), (1, 0), "one list, known: {known}");
        on.hand_over(cx, true, true);
        stays_quiet(cx, &on);
        assert_eq!(on.asked(), (1, 0));
    }
}

/// What the user powers off or starts after a refusal shows as it is then, also when its answer comes to a hidden panel.
#[gpui_kit::test]
fn devices_a_refused_panel_follows_what_the_user_stops_and_starts(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.mac.lists(&[
        ("UDID-1", "iPhone 16", "ios", true),
        ("emulator-5554", "Pixel_9", "android", true),
        ("Pixel_8", "Pixel_8", "android", false),
    ]);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.hand_over(cx, true, true);
    stays_quiet(cx, &on);

    on.click(cx, "device-power-off-mini-UDID-1");
    on.wait(cx, "powered off", |p| p.hub.stopping.is_empty());
    settle(cx);
    assert!(on.shows(cx, "Start iPhone 16 on mini"));
    assert!(!on.shows(cx, "Power off iPhone 16 on mini"));

    on.click(cx, "device-open-mini-Pixel_8");
    on.wait(cx, "started", |p| p.open_device().is_some());
    settle(cx);
    cx.update(|cx| on.panel.update(cx, |p, cx| p.return_to_list(cx)));
    settle(cx);
    assert!(on.shows(cx, "Open Pixel_8 on mini"));
    assert!(!on.shows(cx, "Start Pixel_8 on mini"));

    // Hidden before the answer.
    on.click(cx, "device-power-off-mini-emulator-5554");
    show(cx, &on.panel, false);
    on.wait(cx, "powered off", |p| p.hub.stopping.is_empty());
    settle(cx);
    show(cx, &on.panel, true);
    settle(cx);
    assert!(on.shows(cx, "Start Pixel_9 on mini"));

    // Back on the list before it started.
    on.click(cx, "device-open-mini-UDID-1");
    cx.update(|cx| on.panel.update(cx, |p, cx| p.return_to_list(cx)));
    settle(cx);
    assert!(on.shows(cx, "Open iPhone 16 on mini"));
    stays_quiet(cx, &on);
}

/// The open device waits for its Mac's list, which a refused panel does not read by itself. It says so, and Reconnect
/// reads it.
#[gpui_kit::test]
fn devices_reconnect_finds_the_device_after_a_refusal(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "input", |p| p.input_connected);
    on.registry(cx, false);
    on.hand_over(cx, true, true);
    settle(cx);
    assert!(on.open_id(cx).is_none(), "not confirmed");
    let waits = cx.read(|cx| on.panel.read(cx).waits_for_mac());
    assert!(matches!(waits, Some(StreamStatus::Error(_))), "{waits:?}");
    cx.update(|cx| on.panel.update(cx, |p, cx| p.reconnect_device(cx)));
    on.wait(cx, "input again", |p| p.input_connected);
    assert_eq!(on.open_id(cx).as_deref(), Some("UDID-1"));
}

/// The Hub refused this device while a simulator is open. Its stream goes on. Covered and shown again it asks for no new
/// token, and neither does the list. Both come back by themselves once access was refreshed.
#[gpui_kit::test]
fn devices_a_refused_panel_shown_again_asks_for_nothing(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "input", |p| p.input_connected);
    settle(cx);

    on.hand_over(cx, true, true);
    settle(cx);
    let asked = on.asked();
    assert!(
        cx.read(|cx| on.panel.read(cx).input_connected),
        "the open stream goes on"
    );
    for _ in 0..2 {
        show(cx, &on.panel, false);
        settle(cx);
        show(cx, &on.panel, true);
        // What the shell says again on every change around the panel.
        show(cx, &on.panel, true);
        settle(cx);
        assert_eq!(on.asked(), asked, "shown again");
        assert_eq!(on.open_id(cx).as_deref(), Some("UDID-1"));
    }
    let status = cx.read(|cx| on.panel.read(cx).stream_status.clone());
    assert!(matches!(status, StreamStatus::Error(_)), "it says why");

    on.hand_over(cx, true, false);
    on.wait(cx, "input again", |p| p.input_connected);
    settle(cx);
    assert!(on.asked().0 > asked.0, "the list and the stream");
    show(cx, &on.panel, false);
    show(cx, &on.panel, true);
    settle(cx);
    assert!(on.asked().1 > asked.1, "the registry, as it appears");
}

/// A Mac whose relay drops the list is asked again by itself, but not after a refusal: then each Refresh is one attempt,
/// shown or hidden, and a refusal ends the attempts under way.
#[gpui_kit::test]
fn devices_a_refused_panel_never_retries_a_list_by_itself(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.mac.state.lock().unwrap().inventory_drops = true;
    on.registry(cx, true);
    show(cx, &on.panel, true);
    let every_delay = |cx: &mut TestAppContext| {
        settle(cx);
        settle(cx);
        settle(cx);
    };
    every_delay(cx);
    assert_eq!(on.asked().0, 4, "with access it is tried again");

    // Refused between two attempts.
    on.click(cx, "device-refresh");
    on.wait(cx, "an attempt", |_| on.asked().0 == 5);
    on.hand_over(cx, true, true);
    every_delay(cx);
    let asked = on.asked().0;
    assert!(asked <= 6, "at most the attempt under way: {asked}");

    for hides in [false, true] {
        let asked = on.asked().0;
        on.click(cx, "device-refresh");
        on.wait(cx, "an attempt", |_| on.asked().0 == asked + 1);
        if hides {
            show(cx, &on.panel, false);
        }
        every_delay(cx);
        assert_eq!(on.asked().0, asked + 1, "hidden: {hides}");
    }
    show(cx, &on.panel, true);
    every_delay(cx);
    let asked = on.asked().0;
    stays_quiet(cx, &on);

    on.mac.state.lock().unwrap().inventory_drops = false;
    on.click(cx, "device-refresh");
    on.listed(cx);
    assert_eq!(on.asked().0, asked + 1);
    assert!(on.shows(cx, "Open iPhone 16 on mini"));
}

/// Two threads share the panel. The list that one thread's Power off is owed comes while the other is shown, and does not
/// connect that one's simulator.
#[gpui_kit::test]
fn devices_one_threads_command_never_connects_anothers_simulator(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    let owner = |thread: &str| Some(conn_state::PanelOwner::new("env-a", thread));
    on.registry(cx, true);
    view(cx, &on.panel, owner("b"), true, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "input", |p| p.input_connected);
    view(cx, &on.panel, owner("a"), true, true);
    settle(cx);
    on.hand_over(cx, true, true);
    settle(cx);

    on.click(cx, "device-power-off-mini-emulator-5554");
    view(cx, &on.panel, owner("a"), false, false);
    on.wait(cx, "powered off", |p| p.hub.stopping.is_empty());
    settle(cx);
    let asked = on.asked().0;
    on.mac.state.lock().unwrap().served.clear();
    view(cx, &on.panel, owner("b"), true, true);
    settle(cx);
    view(cx, &on.panel, owner("b"), true, true);
    settle(cx);
    assert_eq!(on.asked().0, asked + 1, "the owed list alone");
    let connections = on.mac.state.lock().unwrap().served.clone();
    assert!(
        connections
            .iter()
            .all(|(scope, target)| scope == "read" && target.starts_with("/v1/devices")),
        "{connections:?}"
    );
    let (connected, status) = cx.read(|cx| {
        let panel = on.panel.read(cx);
        (panel.input_connected, panel.stream_status.clone())
    });
    assert!(
        !connected && matches!(status, StreamStatus::Error(_)),
        "{status:?}"
    );
    assert_eq!(on.open_id(cx).as_deref(), Some("UDID-1"), "remembered");

    view(cx, &on.panel, owner("a"), true, true);
    settle(cx);
    assert!(on.shows(cx, "Start Pixel_9 on mini"));
    view(cx, &on.panel, owner("b"), true, true);
    settle(cx);
    assert_eq!(on.asked().0, asked + 1);

    cx.update(|cx| on.panel.update(cx, |p, cx| p.reconnect_device(cx)));
    on.wait(cx, "input again", |p| p.input_connected);
}

/// The user goes back while a device boots. The one list that its start reads afterwards settles its row: a list that
/// fails is not read again, and nothing connects the device they left.
#[gpui_kit::test]
fn devices_a_start_the_user_left_reads_one_list(cx: &mut TestAppContext) {
    for (drops, hidden) in [(false, false), (false, true), (true, false), (true, true)] {
        let on = Panel::open(cx);
        on.mac.lists(&[
            ("emulator-5554", "Pixel_9", "android", true),
            ("Pixel_8", "Pixel_8", "android", false),
        ]);
        on.registry(cx, true);
        show(cx, &on.panel, true);
        on.listed(cx);
        on.hand_over(cx, true, true);
        settle(cx);
        on.mac.state.lock().unwrap().boots_slowly = true;
        let before = on.asked().0;
        on.click(cx, "device-open-mini-Pixel_8");
        on.wait(cx, "the start", |_| on.asked().0 == before + 1);
        cx.update(|cx| on.panel.update(cx, |p, cx| p.return_to_list(cx)));
        if hidden {
            show(cx, &on.panel, false);
        }
        settle(cx);
        let reads = || on.mac.state.lock().unwrap().reads;
        let before = reads();
        on.mac.state.lock().unwrap().inventory_drops = drops;
        on.mac.booted.notify_one();
        on.wait(cx, "the list", |_| reads() > before);
        settle(cx);
        settle(cx);
        for shown in [false, true] {
            show(cx, &on.panel, shown);
            settle(cx);
        }
        assert_eq!(reads(), before + 1, "drops: {drops}, hidden: {hidden}");
        assert!(cx.read(|cx| on.panel.read(cx).open_device().is_none()));
        assert_eq!(on.mac.served("/serve-emu/ws"), Vec::<String>::new());
        if drops {
            on.mac.state.lock().unwrap().inventory_drops = false;
            on.click(cx, "device-refresh");
            on.wait(cx, "the list", |_| reads() == before + 2);
            on.listed(cx);
        }
        assert!(on.shows(cx, "Open Pixel_8 on mini"));
        assert!(on.shows(cx, "Open Pixel_9 on mini"), "the other emulator");
    }
}

/// A start can fail after the device booted. Its one list says so: the row offers Open and Power off, whether the user
/// stayed or went back, and nothing connects.
#[gpui_kit::test]
fn devices_a_start_that_fails_after_the_boot_shows_what_runs(cx: &mut TestAppContext) {
    for (left, hidden, drops) in [
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (true, true, true),
        (false, false, false),
        (false, false, true),
    ] {
        let case = format!("left: {left}, hidden: {hidden}, drops: {drops}");
        let on = Panel::open(cx);
        on.mac.lists(&[
            ("emulator-5554", "Pixel_9", "android", true),
            ("Pixel_8", "Pixel_8", "android", false),
        ]);
        on.registry(cx, true);
        show(cx, &on.panel, true);
        on.listed(cx);
        on.hand_over(cx, true, true);
        settle(cx);
        {
            let mut state = on.mac.state.lock().unwrap();
            state.boots_slowly = true;
            state.fails_after_boot = true;
        }
        let before = on.asked().0;
        on.click(cx, "device-open-mini-Pixel_8");
        on.wait(cx, "the start", |_| on.asked().0 == before + 1);
        if left {
            cx.update(|cx| on.panel.update(cx, |p, cx| p.return_to_list(cx)));
        }
        if hidden {
            show(cx, &on.panel, false);
        }
        settle(cx);
        let reads = || on.mac.state.lock().unwrap().reads;
        let before = reads();
        on.mac.state.lock().unwrap().inventory_drops = drops;
        on.mac.booted.notify_one();
        settle(cx);
        settle(cx);
        for shown in [true, false, true] {
            show(cx, &on.panel, shown);
            settle(cx);
        }
        assert_eq!(reads(), before + 1, "{case}");
        assert!(cx.read(|cx| on.panel.read(cx).open_device().is_none()));
        assert_eq!(on.mac.served("/serve-emu/ws"), Vec::<String>::new());
        let told = cx.read(|cx| on.panel.read(cx).notice().is_some());
        assert_eq!(told, !left, "the one who waits is told: {case}");
        if drops {
            on.mac.state.lock().unwrap().inventory_drops = false;
            on.click(cx, "device-refresh");
            on.wait(cx, "the list", |_| reads() == before + 2);
            on.listed(cx);
        }
        assert!(on.shows(cx, "Open Pixel_8 on mini"), "{case}");
        assert!(on.shows(cx, "Power off Pixel_8 on mini"), "{case}");
    }
}

/// A start that never reached the Mac changed nothing there, so nothing is read.
#[gpui_kit::test]
fn devices_a_start_the_hub_denies_reads_nothing(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.mac.lists(&[("Pixel_8", "Pixel_8", "android", false)]);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.hand_over(cx, true, true);
    settle(cx);
    let listed = on.mac.served("/v1/devices").len();
    on.mac.state.lock().unwrap().denies = Some((403, "node_access.required"));
    on.click(cx, "device-open-mini-Pixel_8");
    on.wait(cx, "the reason", |p| p.notice().is_some());
    on.mac.state.lock().unwrap().denies = None;
    settle(cx);
    assert_eq!(on.mac.served("/v1/devices").len(), listed);
    assert!(on.shows(cx, "Start Pixel_8 on mini"));
}

/// The far end of a stream the panel follows, so a test decides what the panel reads first.
struct Feed {
    slot: Arc<DecodedFrameSlot>,
    wakes: tokio::sync::mpsc::Sender<()>,
    events: tokio::sync::mpsc::Sender<StreamUiEvent>,
}

impl Feed {
    /// Takes the place of the stream the panel runs. Its pictures come from `slot`.
    fn follow(cx: &mut TestAppContext, on: &Panel, slot: Arc<DecodedFrameSlot>) -> Self {
        let (wakes, frame_wake_rx) = tokio::sync::mpsc::channel(1);
        let (events, events_rx) = tokio::sync::mpsc::channel(64);
        let receivers = StreamSessionReceivers {
            decoded_slot: Arc::clone(&slot),
            frame_wake_rx,
            events_rx,
        };
        cx.update(|cx| {
            on.panel.update(cx, |p, cx| {
                p.stop_stream_session(cx);
                DevicePanel::follow_stream(receivers, p.stream_session_gen, cx);
            });
        });
        Self {
            slot,
            wakes,
            events,
        }
    }

    /// Has the panel read a picture and nothing else.
    fn picture(&self, cx: &mut TestAppContext) {
        self.slot.store(DecodedFrame {
            width: 8,
            height: 16,
            bgra: vec![255; 8 * 16 * 4],
        });
        self.wakes.try_send(()).expect("the panel reads pictures");
        cx.run_until_parked();
    }

    /// Has the panel read `statuses`, one right after the other.
    fn statuses(&self, cx: &mut TestAppContext, statuses: &[StreamStatus]) {
        for status in statuses {
            let event = StreamUiEvent::Status(status.clone());
            self.events.try_send(event).expect("the panel reads events");
        }
        cx.run_until_parked();
    }
}

/// The status, and whether a picture is there.
fn stream(cx: &TestAppContext, on: &Panel) -> (StreamStatus, bool) {
    cx.read(|cx| {
        let panel = on.panel.read(cx);
        (panel.stream_status.clone(), panel.stream_frame.is_some())
    })
}

/// What the view over the picture says, if one covers it.
fn overlay(cx: &mut TestAppContext, on: &Panel) -> Option<String> {
    let status = gpui_kit::ElementId::from("device-loading-status");
    cx.update_window(on.window, |_, window, cx| {
        window.render_frame(cx);
        let elements = window.elements();
        let shown = elements.iter().find(|e| e.path().last() == Some(&status))?;
        shown.label().map(str::to_owned)
    })
    .expect("window")
}

/// A panel with a simulator open.
fn open_simulator(cx: &mut TestAppContext) -> Panel {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "input", |p| p.input_connected);
    on
}

/// A busy panel can read the only picture of a screen that stands still before any event of its stream. Nothing the
/// stream sent until then covers it.
#[gpui_kit::test]
fn devices_no_delayed_status_covers_the_first_picture(cx: &mut TestAppContext) {
    let on = open_simulator(cx);
    // A real stream, whose events the panel gets only after its picture.
    let (_handle, mut sent) = start_stream_session(on.source.clone(), key(DevicePlatform::Ios));
    let woken =
        async { tokio::time::timeout(Duration::from_secs(12), sent.frame_wake_rx.recv()).await };
    conn_ui::RT
        .block_on(woken)
        .expect("in time")
        .expect("a picture");
    let feed = Feed::follow(cx, &on, Arc::clone(&sent.decoded_slot));
    feed.wakes.try_send(()).unwrap();
    cx.run_until_parked();
    assert!(stream(cx, &on).1, "the picture came first");
    let late = conn_ui::RT.block_on(statuses(&mut sent, 1));
    feed.statuses(cx, &late);
    assert_eq!(stream(cx, &on), (StreamStatus::Streaming, true));
    assert_eq!(overlay(cx, &on), None);

    // The same with attempts that failed before the picture.
    let connecting = |why: Option<&str>| StreamStatus::Connecting(why.map(str::to_owned));
    let feed = Feed::follow(cx, &on, Arc::default());
    assert_eq!(overlay(cx, &on).as_deref(), Some("Connecting video…"));
    feed.picture(cx);
    let late = [
        connecting(None),
        connecting(Some("Could not reach the Hub.")),
        StreamStatus::Streaming,
    ];
    feed.statuses(cx, &late);
    assert_eq!(stream(cx, &on), (StreamStatus::Streaming, true));
    assert_eq!(overlay(cx, &on), None);
}

/// What happens to a stream after its pictures shows at once, and no picture from before hides it. A new stream starts
/// over, whatever the old one still sends.
#[gpui_kit::test]
fn devices_a_stream_that_ends_after_its_picture_says_so(cx: &mut TestAppContext) {
    let on = open_simulator(cx);
    let text = |text: &str| text.to_owned();
    for (status, shows) in [
        (StreamStatus::Error(text("No access.")), "No access."),
        (
            StreamStatus::Offline(text("mini is offline.")),
            "mini is offline.",
        ),
        (StreamStatus::Connecting(Some(text("Lost it."))), "Lost it."),
        // The panel looks for it in the Mac's list, which does not come.
        (
            StreamStatus::Moved(text("Not there.")),
            "Finding it on mini…",
        ),
    ] {
        on.mac.state.lock().unwrap().inventory_hangs = true;
        let feed = Feed::follow(cx, &on, Arc::default());
        feed.statuses(cx, &[StreamStatus::Streaming]);
        feed.picture(cx);
        assert_eq!(overlay(cx, &on), None, "before {status:?}");

        feed.statuses(cx, std::slice::from_ref(&status));
        assert_eq!(stream(cx, &on), (status.clone(), true));
        assert_eq!(overlay(cx, &on).as_deref(), Some(shows));

        feed.picture(cx);
        assert_eq!(stream(cx, &on).0, status, "a picture from before");
        feed.statuses(cx, &[StreamStatus::Streaming]);
        let now = stream(cx, &on).0;
        if status.is_final() {
            assert_eq!(now, status, "it stays the reason");
        } else {
            assert_eq!(now, StreamStatus::Streaming, "it is back");
        }

        let next = Feed::follow(cx, &on, Arc::default());
        assert_eq!(stream(cx, &on), (StreamStatus::Connecting(None), false));
        feed.statuses(cx, &[StreamStatus::Streaming]);
        assert_eq!(stream(cx, &on), (StreamStatus::Connecting(None), false));
        next.statuses(cx, &[StreamStatus::Streaming]);
        next.picture(cx);
        assert_eq!(stream(cx, &on), (StreamStatus::Streaming, true));
    }
}

/// A simulator that sends no picture ends with a reason after a refusal: the wait for the picture does not end in another
/// request for it in another format. Reconnect starts over.
#[gpui_kit::test]
fn devices_a_refused_silent_stream_asks_for_nothing_when_its_wait_ends(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.hand_over(cx, true, true);
    on.mac.state.lock().unwrap().silent_avcc = true;
    let opened = Instant::now();
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "every connection", |p| {
        p.input_connected
            && !on.mac.served("/appstate").is_empty()
            && !on.mac.served("stream.avcc").is_empty()
    });
    let asked = on.asked();
    assert!(opened.elapsed() < Duration::from_millis(1500), "in time");
    // The input socket wakes the helper with one.
    assert_eq!(on.mac.served("stream.mjpeg").len(), 1);
    on.wait(cx, "the end of the wait", |p| {
        matches!(p.stream_status, StreamStatus::Error(_)) || on.asked() != asked
    });
    settle(cx);
    assert_eq!(on.asked(), asked, "asked again");
    assert_eq!(on.mac.served("stream.mjpeg").len(), 1);

    on.mac.state.lock().unwrap().silent_avcc = false;
    cx.update(|cx| on.panel.update(cx, |p, cx| p.reconnect_device(cx)));
    on.wait(cx, "a picture", |p| {
        p.stream_status == StreamStatus::Streaming && p.stream_frame.is_some()
    });
}

/// Reconnect connects while the user waits for it. One who left finds the simulator as they left it.
#[gpui_kit::test]
fn devices_a_reconnect_the_user_left_connects_nothing_later(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "input", |p| p.input_connected);
    on.registry(cx, false);
    on.hand_over(cx, true, true);
    settle(cx);
    // Its list is on its way while the panel hides and shows.
    cx.update(|cx| {
        on.panel.update(cx, |p, cx| {
            p.reconnect_device(cx);
            p.set_visible(false, cx);
            p.set_visible(true, cx);
        });
    });
    settle(cx);
    assert_eq!(on.open_id(cx).as_deref(), Some("UDID-1"), "found");
    assert!(!cx.read(|cx| on.panel.read(cx).input_connected));
    assert_eq!(on.mac.served("stream.avcc").len(), 1, "the first one's");
    cx.update(|cx| on.panel.update(cx, |p, cx| p.reconnect_device(cx)));
    on.wait(cx, "input again", |p| p.input_connected);
}

/// A stream the user has open goes on after a refusal. Once lost it says why and asks for no token by itself.
#[tokio::test]
async fn devices_a_refused_stream_ends_when_it_is_lost() {
    let (mac, source) = Mac::start().await;
    mac.state.lock().unwrap().drops_video = true;
    source
        .refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (_handle, mut receivers) = start_stream_session(source, key(DevicePlatform::Ios));
    let reason = tokio::time::timeout(Duration::from_secs(10), final_error(&mut receivers))
        .await
        .expect("it ends");
    assert!(reason.contains("Reconnect"), "{reason}");
    mac.dropped.send_replace(());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let issued = mac.state.lock().unwrap().issued;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(mac.state.lock().unwrap().issued, issued, "asked again");
    assert_eq!(mac.served("stream.avcc").len(), 1);
}

/// The thread follows its emulator to another port while the panel is hidden, and leaves once it cannot tell which is it.
#[gpui_kit::test]
fn devices_a_thread_follows_its_emulator_and_never_another_on_its_port(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-emulator-5554");
    on.wait(cx, "input", |p| p.input_connected);

    show(cx, &on.panel, false);
    on.mac.lists(&[
        ("emulator-5554", "Pixel_8", "android", true),
        ("emulator-5556", "Pixel_9", "android", true),
    ]);
    on.mac.state.lock().unwrap().served.clear();
    show(cx, &on.panel, true);
    on.wait(cx, "input again", |p| p.input_connected);
    assert_eq!(on.open_id(cx).as_deref(), Some("emulator-5556"));
    let state = on.mac.state.lock().unwrap();
    let to_other = |(_, target): &&(String, String)| target.contains("device=emulator-5554");
    assert_eq!(state.served.iter().find(to_other), None);
    drop(state);

    show(cx, &on.panel, false);
    on.mac.lists(&[
        ("emulator-5554", "Pixel_9", "android", true),
        ("emulator-5556", "Pixel_9", "android", true),
    ]);
    show(cx, &on.panel, true);
    on.wait(cx, "back on the list", |p| p.open_device().is_none());
    assert!(on.shows(cx, "Pixel_9 is not running on mini any more."));
}

/// Two simulators of one model: the thread's own stops, and the other one is not taken for it.
#[gpui_kit::test]
fn devices_same_name_simulators_stay_apart(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.mac.lists(&[
        ("UDID-1", "iPhone 16", "ios", true),
        ("UDID-2", "iPhone 16", "ios", true),
    ]);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    assert_eq!(on.open_id(cx).as_deref(), Some("UDID-1"));
    show(cx, &on.panel, false);
    on.mac.lists(&[
        ("UDID-1", "iPhone 16", "ios", false),
        ("UDID-2", "iPhone 16", "ios", true),
    ]);
    show(cx, &on.panel, true);
    on.wait(cx, "back on the list", |p| p.open_device().is_none());
}

/// Power off stops the device the row names, from the list and from its open screen, and the row follows.
#[gpui_kit::test]
fn devices_power_off_stops_the_selected_device(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    assert!(on.shows(cx, "Power off iPhone 16 on mini"));
    on.mac.state.lock().unwrap().served.clear();
    on.click(cx, "device-power-off-mini-emulator-5554");
    on.wait(cx, "powered off", |p| p.hub.stopping.is_empty());
    on.listed(cx);
    assert!(on.shows(cx, "Start Pixel_9 on mini"));
    assert!(
        on.shows(cx, "Open iPhone 16 on mini"),
        "the other one still runs"
    );
    assert_eq!(on.mac.served("/v1/devices"), ["operate", "read"]);

    on.click(cx, "device-open-mini-UDID-1");
    on.click(cx, "device-rail-power-off");
    on.wait(cx, "powered off", |p| p.hub.stopping.is_empty());
    on.listed(cx);
    assert!(on.shows(cx, "Start iPhone 16 on mini"));

    // The row is from before another emulator took the port: that one keeps running, and the panel says why.
    on.mac
        .lists(&[("emulator-5554", "Pixel_9", "android", true)]);
    on.click(cx, "device-refresh");
    on.wait(cx, "the emulator again", |p| {
        let known = p.hub.inventories["mini"].devices.as_deref();
        known.is_some_and(|known| known.iter().any(|device| device.running))
    });
    on.mac
        .lists(&[("emulator-5554", "Pixel_8", "android", true)]);
    on.click(cx, "device-power-off-mini-emulator-5554");
    on.wait(cx, "refused", |p| p.notice().is_some());
    assert!(on.mac.state.lock().unwrap().devices[0].3, "Pixel_8 runs on");
}

/// The Mac goes away and comes back, with agents off throughout: the thread keeps its device, and it streams again.
#[gpui_kit::test]
fn devices_the_open_device_disconnects_with_its_mac_and_returns(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    on.registry(cx, true);
    show(cx, &on.panel, true);
    on.listed(cx);
    on.click(cx, "device-open-mini-UDID-1");
    on.wait(cx, "input", |p| p.input_connected);

    on.registry(cx, false);
    cx.read(|cx| {
        let panel = on.panel.read(cx);
        assert!(panel.stream_session.is_none() && !panel.has_active_stream());
        assert!(panel.open_device().is_some(), "the thread keeps its device");
    });
    assert!(on.shows(cx, "mini is offline. It reconnects when the Mac returns."));

    let before = on.mac.served("/helper/ws").len();
    on.registry(cx, true);
    on.wait(cx, "input again", |p| p.input_connected);
    assert!(on.mac.served("/helper/ws").len() > before);
    assert_eq!(on.mac.state.lock().unwrap().refused, 0);

    // Hiding the panel ends it: nothing decodes out of sight.
    show(cx, &on.panel, false);
    assert!(!cx.read(|cx| on.panel.read(cx).has_active_stream()));
}

/// A Hub whose registry lists `mini` and `nick`, both ready, and grants `mini`'s Screen alone.
#[derive(Default)]
struct ScreenHub {
    url: String,
    /// The Hub's answer to a token request instead of a grant.
    refuses: Mutex<Option<u16>>,
    /// The Macs a token was asked for.
    asked: Mutex<Vec<String>>,
    nodes: Mutex<Vec<serde_json::Value>>,
}

impl HubTransport for ScreenHub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let answer = if let Some(node) = request
            .path
            .strip_prefix("/nodes/")
            .and_then(|path| path.strip_suffix("/remote-control/token"))
        {
            self.asked.lock().unwrap().push(node.to_owned());
            assert_eq!(node, "mini", "another Mac was asked for");
            match *self.refuses.lock().unwrap() {
                Some(status) => HubResponse {
                    status,
                    body: r#"{"message":"synthetic-secret"}"#.to_owned(),
                },
                None => HubResponse {
                    status: 200,
                    body: json!({"data": {"url": self.url, "token": "synthetic-secret",
                        "expires_at": 2_000_000_000}})
                    .to_string(),
                },
            }
        } else {
            HubResponse {
                status: 200,
                body: json!({"data": *self.nodes.lock().unwrap()}).to_string(),
            }
        };
        Box::pin(async move { Ok(answer) })
    }
}

fn screen_node(name: &str) -> serde_json::Value {
    json!({"name": name, "host": name, "platform": "macos", "online": true,
        "settings": {"remote_control": true}, "remote_control": "ready"})
}

/// A panel that thread `a` of `env-a` shows, on [`ScreenHub`]'s Macs.
struct ScreenPanel {
    screen: mac_screen::MacScreen,
    hub: Arc<ScreenHub>,
    window: AnyWindowHandle,
    panel: Entity<DevicePanel>,
}

impl ScreenPanel {
    fn open(cx: &mut TestAppContext, refuses: Option<u16>) -> Self {
        cx.executor().allow_parking();
        let screen = conn_ui::RT.block_on(mac_screen::MacScreen::start("mini"));
        let hub = Arc::new(ScreenHub {
            url: screen.url.clone(),
            refuses: Mutex::new(refuses),
            ..ScreenHub::default()
        });
        let (window, panel) = mount(cx);
        let this = Self {
            screen,
            hub,
            window,
            panel,
        };
        this.registry(cx, vec![screen_node("mini"), screen_node("nick")]);
        view(cx, &this.panel, Some(this.owner()), true, true);
        this.wait(cx, "the registry", |p| !p.hub.reading);
        this
    }

    fn owner(&self) -> conn_state::PanelOwner {
        conn_state::PanelOwner::new("env-a", "a")
    }

    fn registry(&self, cx: &mut TestAppContext, nodes: Vec<serde_json::Value>) {
        self.hub.nodes.lock().unwrap().clone_from(&nodes);
        let fleet = DeviceFleet {
            read: next_read(),
            nodes: Some(
                nodes
                    .into_iter()
                    .map(|node| serde_json::from_value(node).expect("node"))
                    .collect(),
            ),
            local_node: Some("studio".to_owned()),
            hub: Some(OrbitFleetClient::new(self.hub.clone())),
            ..DeviceFleet::default()
        };
        cx.update(|cx| self.panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
    }

    fn ask(&self, cx: &mut TestAppContext, node: &str) -> gpui_kit::Task<HostScreen> {
        ask_screen(cx, &self.panel, self.owner(), node)
    }

    /// The answer to a request that waits for the Hub's registry.
    fn answer(
        &self,
        cx: &mut TestAppContext,
        mut asked: gpui_kit::Task<HostScreen>,
    ) -> Option<HostScreen> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let answer = answered(cx, &mut asked);
            if answer.is_some() || Instant::now() > deadline {
                return answer;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait(&self, cx: &mut TestAppContext, what: &str, done: impl Fn(&DevicePanel) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
                .expect("window");
            cx.run_until_parked();
            if cx.read(|cx| done(self.panel.read(cx))) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn selected(&self, cx: &TestAppContext) -> Option<String> {
        cx.read(|cx| self.panel.read(cx).vm.selected_key().cloned())
    }
}

/// Asks for `node`'s screen in `owner`'s thread, as the shell does for an agent.
fn ask_screen(
    cx: &mut TestAppContext,
    panel: &Entity<DevicePanel>,
    owner: conn_state::PanelOwner,
    node: &str,
) -> gpui_kit::Task<HostScreen> {
    let node = node.to_owned();
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let row = p.await_host_row(&node, cx);
            cx.spawn(async move |this, cx| {
                if let Err(why) = row.await {
                    return HostScreen::Failed(why);
                }
                let screen = this.update(cx, |p, cx| {
                    p.select_host_screen(&owner, &node, cx)
                        .map(|()| p.await_host_screen(&owner, &node, cx))
                });
                match screen.expect("the panel") {
                    Ok(screen) => screen.await,
                    Err(why) => HostScreen::Failed(why),
                }
            })
        })
    })
}

/// The answer, if it came.
fn answered(
    cx: &mut TestAppContext,
    answer: &mut gpui_kit::Task<HostScreen>,
) -> Option<HostScreen> {
    use futures::FutureExt as _;
    cx.run_until_parked();
    answer.now_or_never()
}

fn failed(why: &str) -> Option<HostScreen> {
    Some(HostScreen::Failed(why.to_owned()))
}

fn connected(panel: &DevicePanel) -> bool {
    panel
        .vm
        .selected_session()
        .is_some_and(|session| session.connected() && session.config.is_some())
}

/// After a refusal an agent's Mac connects once Devices shows it. A request that never came to be shown is over: opening
/// Devices later connects nothing.
#[gpui_kit::test]
fn devices_an_agents_request_ends_unless_it_is_shown(cx: &mut TestAppContext) {
    for comes in [true, false] {
        let on = ScreenPanel::open(cx, None);
        view(cx, &on.panel, Some(on.owner()), false, false);
        let owner = on.owner();
        let shown = crate::DeviceView {
            owner: Some(owner.clone()),
            shown: true,
            uncovered: true,
        };
        cx.update(|cx| {
            on.panel.update(cx, |p, cx| {
                p.hub.fleet.refused = true;
                p.select_host_screen(&owner, "mini", cx).expect("ready");
                if comes {
                    p.set_view(shown.clone(), cx);
                }
                p.await_host_screen(&owner, "mini", cx).detach();
                p.set_view(shown, cx);
            });
        });
        settle(cx);
        let asked = on.hub.asked.lock().unwrap().len();
        assert_eq!(asked, usize::from(comes), "shown: {comes}");
    }
}

/// Connected is not live: only the painted frame is, and a stream slower than the wait answers `Connecting`.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn devices_an_agents_screen_is_live_only_with_its_first_frame(cx: &mut TestAppContext) {
    let shown = ScreenPanel::open(cx, None);
    let mut slow = shown.ask(cx, "mini");
    shown.wait(cx, "the connection", connected);
    assert_eq!(answered(cx, &mut slow), None, "connected without a frame");
    let mut fast = shown.ask(cx, "mini");
    cx.executor()
        .advance_clock(HOST_SCREEN_WAIT - Duration::from_secs(1));
    assert_eq!(answered(cx, &mut slow), None);
    cx.executor().advance_clock(Duration::from_secs(1));
    assert_eq!(answered(cx, &mut slow), Some(HostScreen::Connecting));
    assert_eq!(answered(cx, &mut fast), Some(HostScreen::Connecting));

    // Asked again, it waits on the same connection, until its picture is painted.
    let mut again = shown.ask(cx, "mini");
    assert_eq!(answered(cx, &mut again), None);
    shown.screen.show_picture();
    shown.wait(cx, "a painted frame", |p| {
        p.vm.selected_session()
            .is_some_and(|session| session.frame_epoch.is_some())
    });
    assert_eq!(answered(cx, &mut again), Some(HostScreen::Live));
    let mut live = shown.ask(cx, "mini");
    assert_eq!(answered(cx, &mut live), Some(HostScreen::Live));
    assert_eq!(shown.selected(cx).as_deref(), Some("node:mini"));
    assert_eq!(
        shown
            .screen
            .viewers
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one connection"
    );

    // The user did not click: the keyboard stays where it was.
    cx.update_window(shown.window, |_, window, cx| {
        let panel = shown.panel.read(cx);
        assert!(!panel.vm.focus.is_focused(window));
        assert!(!panel.vm_focus_gate().focused());
    })
    .expect("window");
}

/// A user typing into one Mac does not type into the one an agent puts in its place, until they click it.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn devices_an_agents_screen_takes_no_keys_meant_for_the_one_before(cx: &mut TestAppContext) {
    let shown = ScreenPanel::open(cx, None);
    let rt = idle_runtime();
    cx.update_window(shown.window, |_, window, cx| {
        shown
            .panel
            .update(cx, |p, cx| p.vm_open(vm_candidate(&rt), window, cx));
    })
    .expect("window");
    as_connected(cx, &shown.panel, false);
    let typing = |cx: &TestAppContext| cx.read(|cx| shown.panel.read(cx).vm_focus_gate().focused());
    assert!(typing(cx), "the user types into the VM");

    shown.screen.show_picture();
    let mut answer = shown.ask(cx, "mini");
    shown.wait(cx, "mini's frame", |p| {
        p.vm.selected_key().map(String::as_str) == Some("node:mini")
            && p.vm_epoch().is_some()
            && connected(p)
    });
    assert_eq!(answered(cx, &mut answer), Some(HostScreen::Live));
    assert!(!typing(cx), "mini gets no keys");
    let open = |cx: &mut TestAppContext| {
        cx.update_window(shown.window, |_, window, cx| {
            shown
                .panel
                .update(cx, |p, cx| p.open_screen("node:mini", window, cx));
        })
        .expect("window");
    };
    open(cx);
    assert!(typing(cx), "the user's own click hands them over");
}

/// Every refusal says why, opens nothing, and leaves the session details out.
#[gpui_kit::test]
fn devices_an_agents_screen_never_opens_another_mac(cx: &mut TestAppContext) {
    let shown = ScreenPanel::open(cx, None);
    let with = |key: &str, value: serde_json::Value| {
        let mut node = screen_node("mini");
        node[key] = value;
        node
    };
    let nick = || screen_node("nick");
    let mini = || screen_node("mini");
    for (nodes, node, why) in [
        (vec![nick()], "mini", "Devices lists no Mac named mini."),
        (
            vec![mini(), nick()],
            "Mini",
            "Devices lists no Mac named Mini.",
        ),
        (
            vec![mini(), mini(), nick()],
            "mini",
            "Devices lists more than one Mac named mini.",
        ),
        (
            vec![with("platform", json!("linux")), nick()],
            "mini",
            "Devices lists no Mac named mini.",
        ),
        (
            vec![with("online", json!(false)), nick()],
            "mini",
            "mini is offline.",
        ),
        (
            vec![with("settings", json!({"remote_control": false})), nick()],
            "mini",
            "Screen is off for mini in Devices.",
        ),
        (
            vec![with("remote_control", json!("needs_permissions")), nick()],
            "mini",
            "Orbit on mini needs the Screen Recording and Accessibility permissions.",
        ),
        (
            vec![with("remote_control", json!("not_running")), nick()],
            "mini",
            "mini is still starting Remote Control. Try again in a moment.",
        ),
        (
            vec![screen_node("studio"), nick()],
            "studio",
            "Conn runs on studio itself, so it cannot show that Mac's screen.",
        ),
    ] {
        shown.registry(cx, nodes);
        let asked = shown.ask(cx, node);
        assert_eq!(shown.answer(cx, asked), failed(why));
        assert_eq!(shown.selected(cx), None, "{why}");
    }
    assert!(shown.hub.asked.lock().unwrap().is_empty());

    // Another thread's request does not reach this one's panel.
    shown.registry(cx, vec![mini(), nick()]);
    let other = conn_state::PanelOwner::new("env-b", "a");
    let mut answer = ask_screen(cx, &shown.panel, other, "mini");
    assert!(matches!(
        answered(cx, &mut answer),
        Some(HostScreen::Failed(_))
    ));
    assert_eq!(shown.selected(cx), None);
}

/// Denied, gone, or left by the user while it connects: the request fails, and `nick` stays closed.
#[gpui_kit::test]
fn devices_an_agents_pending_screen_fails_with_its_reason(cx: &mut TestAppContext) {
    let shown = ScreenPanel::open(cx, Some(403));
    let mut denied = shown.ask(cx, "mini");
    shown.wait(cx, "the refusal", |p| {
        p.vm.selected_session().is_some_and(|s| s.ended())
    });
    assert_eq!(
        answered(cx, &mut denied),
        failed("Conn could not show mini's screen: access removed.")
    );

    // A Hub that cannot answer is asked again for the same Mac, and the request keeps waiting.
    *shown.hub.refuses.lock().unwrap() = Some(503);
    let mut retried = shown.ask(cx, "mini");
    shown.wait(cx, "a retry", |_| {
        shown.hub.asked.lock().unwrap().len() >= 3
    });
    assert_eq!(answered(cx, &mut retried), None);
    shown.registry(cx, vec![screen_node("nick")]);
    assert_eq!(
        answered(cx, &mut retried),
        failed("Devices lists no Mac named mini.")
    );
    assert_eq!(shown.selected(cx), None, "nothing takes its place");

    *shown.hub.refuses.lock().unwrap() = None;
    shown.registry(cx, vec![screen_node("mini"), screen_node("nick")]);
    let left = failed("The user left mini's screen before it showed a picture.");
    let mut closed = shown.ask(cx, "mini");
    assert_eq!(answered(cx, &mut closed), None);
    cx.update(|cx| shown.panel.update(cx, |p, cx| p.vm_close(cx)));
    assert_eq!(answered(cx, &mut closed), left);
    let mut hidden = shown.ask(cx, "mini");
    assert_eq!(answered(cx, &mut hidden), None);
    view(cx, &shown.panel, Some(shown.owner()), false, false);
    assert_eq!(answered(cx, &mut hidden), left);
}

/// The thread has a simulator open on one Mac when an agent asks for another Mac's screen. The simulator's streams end,
/// and nothing brings them back: not the panel hiding, nor the screen going away while it connects.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn devices_an_agents_screen_ends_the_simulator_it_replaces(cx: &mut TestAppContext) {
    let on = Panel::open(cx);
    let screen = conn_ui::RT.block_on(mac_screen::MacScreen::start("nick"));
    on.mac.state.lock().unwrap().nick_screen = Some(screen.url.clone());
    let owner = |thread: &str| conn_state::PanelOwner::new("env-a", thread);
    let list = |cx: &mut TestAppContext, nick: bool| {
        let mut nodes = vec![json!({
            "name": "mini", "host": "mini", "platform": "macos", "online": true,
            "settings": {"remote_control": false, "devices": true},
            "devices": {"ios": "ready", "android": "ready"},
        })];
        nodes.extend(nick.then(|| screen_node("nick")));
        let fleet = DeviceFleet {
            read: next_read(),
            nodes: Some(
                nodes
                    .into_iter()
                    .map(|node| serde_json::from_value(node).expect("node"))
                    .collect(),
            ),
            hub: Some(on.source.hub.clone()),
            ..DeviceFleet::default()
        };
        cx.update(|cx| {
            on.panel.update(cx, |p, cx| {
                p.hub.relay = on.source.relay.clone();
                p.set_fleet(fleet, cx);
            })
        });
    };
    let show = |cx: &mut TestAppContext, thread: &str, shown: bool| {
        view(cx, &on.panel, Some(owner(thread)), shown, shown);
    };
    let connections = || {
        ["/helper/ws", "/stream.avcc", "/event-log/events"].map(|path| on.mac.served(path).len())
    };
    let open_simulator = |cx: &mut TestAppContext| {
        let before = connections();
        on.listed(cx);
        on.click(cx, "device-open-mini-UDID-1");
        cx.update(|cx| {
            on.panel.update(cx, |p, cx| {
                p.tools_open = true;
                p.tools_inputs.event_log_open = true;
                p.sync_event_log_stream(cx);
            })
        });
        on.wait(cx, "video, input and events", |_| {
            let now = connections();
            (0..3).all(|i| now[i] > before[i])
        });
    };
    let ask = |cx: &mut TestAppContext| ask_screen(cx, &on.panel, owner("a"), "nick");
    // No device is open or streams, and none comes back while the panel hides and shows.
    let gone = |cx: &mut TestAppContext, before: [usize; 3]| {
        for shown in [true, false, true] {
            show(cx, "a", shown);
            for _ in 0..20 {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(10));
            }
            cx.read(|cx| {
                let panel = on.panel.read(cx);
                assert!(panel.open_device().is_none(), "no device is open");
                assert!(panel.stream_session.is_none() && panel.event_log_handle.is_none());
            });
            assert_eq!(connections(), before);
        }
        assert!(!on.shows(cx, "Switch device"));
    };

    list(cx, true);
    show(cx, "b", true);
    open_simulator(cx);
    show(cx, "a", true);
    open_simulator(cx);

    // Nick leaves the registry while it connects.
    let before = connections();
    let mut pending = ask(cx);
    on.wait(cx, "the connection", connected);
    assert_eq!(answered(cx, &mut pending), None);
    list(cx, false);
    assert_eq!(
        answered(cx, &mut pending),
        failed("Devices lists no Mac named nick.")
    );
    gone(cx, before);

    // Nick is back, and its screen comes.
    list(cx, true);
    open_simulator(cx);
    let before = connections();
    screen.show_picture();
    let mut answer = ask(cx);
    on.wait(cx, "a painted frame", |p| {
        p.vm.selected_session()
            .is_some_and(|session| session.frame_epoch.is_some())
    });
    assert_eq!(answered(cx, &mut answer), Some(HostScreen::Live));
    gone(cx, before);

    // The simulator itself runs on, and thread b still has it.
    assert!(on.mac.state.lock().unwrap().devices[0].3);
    assert!(on.mac.served("shutdown").is_empty());
    show(cx, "b", true);
    assert_eq!(on.open_id(cx).as_deref(), Some("UDID-1"));
}
