//! Sent pictures download once: a thread opened again paints them from memory in its first
//! frame, a restart decodes them from disk, and another environment never gets them. A picture
//! the user sends never downloads at all: the bytes that went up fill both caches.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_client::{Credential, ServerConfig};
use conn_state::{ThreadState, TimelineEntry};
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::{
    click_row, kitchen_sink_shell, kitchen_sink_thread, labelled, linked_mini_shell,
    mount_app_with_server,
};
use crate::app::ConnMacApp;
use crate::chat::image_store::ImageStore;

const IMAGES: usize = 3;
const OUTLINE_PATH: &str = "/api/orchestration/threads/thread-selected/outline";

/// A thread whose first message carries [`IMAGES`] PNG attachments `image-0`, `image-1`, ….
fn image_thread() -> ThreadState {
    let mut thread = kitchen_sink_thread();
    thread.entries.truncate(1);
    let TimelineEntry::User { attachments, .. } = &mut thread.entries[0] else {
        panic!("expected the first user message");
    };
    attachments.clear();
    for index in 0..IMAGES {
        attachments.push(conn_contract::ChatAttachment::Image(
            conn_contract::ChatImageAttachment {
                r#type: conn_contract::lit::Image,
                id: format!("image-{index}"),
                name: format!("image-{index}.png"),
                mime_type: "image/png".into(),
                size_bytes: 100,
                source: None,
            },
        ));
    }
    thread
}

/// A screenshot-sized PNG (2880×1800, a busy pattern), like the pictures a thread collects.
fn screenshot_png() -> Vec<u8> {
    let picture = image::RgbaImage::from_fn(2880, 1800, |x, y| {
        let v = (x.wrapping_mul(31) ^ y.wrapping_mul(17)) as u8;
        image::Rgba([v, v.wrapping_add(x as u8), (y as u8) ^ v, 255])
    });
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(picture)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("the picture encodes as PNG");
    bytes
}

/// A loopback `conn-server`: `assets.createUrl` answers `/attachments/<id>`, and an HTTP `GET`
/// of that path returns `png`. It counts the downloads of each attachment.
///
/// It also takes uploads (`attachments.createUploadUrl`, then a `POST` of the bytes, kept as
/// they came, as conn-server does) and records `orchestration.dispatchCommand` payloads.
struct FakeServer {
    url: url::Url,
    state: Served,
}

/// What a [`FakeServer`] saw, shared with its connections.
#[derive(Clone, Default)]
struct Served {
    downloads: Arc<Mutex<HashMap<String, usize>>>,
    /// Upload bodies, in arrival order.
    uploads: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Names, without extension, of the uploads that arrived and wait for [`FakeServer::answer`].
    held: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<&'static str>>>>,
    /// Whether uploads wait for [`FakeServer::answer`] instead of succeeding at once.
    hold_uploads: Arc<std::sync::atomic::AtomicBool>,
    dispatches: Arc<Mutex<Vec<serde_json::Value>>>,
    /// Thread HTTP reads, including outlines, pages and windows.
    thread_reads: Arc<Mutex<Vec<String>>>,
    /// Threads asked for with `orchestration.subscribeThread`, which this server refuses.
    subscribed: Arc<Mutex<Vec<String>>>,
}

impl FakeServer {
    fn spawn(png: Arc<[u8]>) -> Self {
        let state = Served::default();
        let shared = state.clone();
        let addr = crate::live::RT.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a loopback listener");
            let addr = listener.local_addr().expect("a listener address");
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    tokio::spawn(serve(tcp, png.clone(), shared.clone()));
                }
            });
            addr
        });
        Self {
            url: url::Url::parse(&format!("http://{addr}")).expect("a loopback URL"),
            state,
        }
    }

    fn total_downloads(&self) -> usize {
        self.state
            .downloads
            .lock()
            .expect("counts")
            .values()
            .sum::<usize>()
    }

    /// Keeps every upload from now on unanswered until [`Self::answer`].
    fn hold_uploads(&self) {
        self.state.hold_uploads.store(true, Ordering::SeqCst);
    }

    /// Answers the held upload of `photo` with an HTTP status line.
    fn answer(&self, photo: &str, status: &'static str) {
        let held = self.state.held.lock().expect("held").remove(photo);
        held.unwrap_or_else(|| panic!("no upload of {photo} is held"))
            .send(status)
            .expect("the upload still waits");
    }

    fn thread_reads(&self) -> Vec<String> {
        self.state
            .thread_reads
            .lock()
            .expect("thread reads")
            .clone()
    }

    fn config(&self, token: &str) -> ServerConfig {
        ServerConfig {
            http_base_url: self.url.clone(),
            credential: Credential::Bearer(token.to_owned()),
        }
    }
}

async fn serve(tcp: tokio::net::TcpStream, png: Arc<[u8]>, state: Served) {
    let mut head = [0_u8; 2048];
    let Ok(len) = tcp.peek(&mut head).await else {
        return;
    };
    let text = String::from_utf8_lossy(&head[..len]).to_ascii_lowercase();
    if text.contains("upgrade: websocket") {
        serve_ws(tcp, state).await;
        return;
    }
    let mut tcp = tcp;
    let mut request = Vec::new();
    let mut buf = [0_u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match tcp.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&request).into_owned();
    let path = line.split_whitespace().nth(1).unwrap_or_default();
    if let Some(name) = path.strip_prefix("/api/attachments/upload/") {
        receive_upload(tcp, name, &line, request, &state).await;
        return;
    }
    let Some(id) = path.strip_prefix("/attachments/").map(str::to_owned) else {
        if path.starts_with("/api/orchestration/threads/") {
            state
                .thread_reads
                .lock()
                .expect("thread reads")
                .push(path.to_owned());
        }
        let response = if path == OUTLINE_PATH {
            let body = r#"{"snapshotSequence":1,"markers":[
                {"entryId":"u-0","preview":"Earlier prompt","isAgentPrompt":false,"hasCheckpoint":false,"hasError":false},
                {"entryId":"u-1","preview":"Current prompt","isAgentPrompt":false,"hasCheckpoint":false,"hasError":false}
            ]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        };
        let _ = tcp.write_all(response.as_bytes()).await;
        let _ = tcp.shutdown().await;
        return;
    };
    *state
        .downloads
        .lock()
        .expect("counts")
        .entry(id)
        .or_default() += 1;
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        png.len()
    );
    let _ = tcp.write_all(header.as_bytes()).await;
    let _ = tcp.write_all(&png).await;
    let _ = tcp.shutdown().await;
}

/// Reads a `POST` body to its `Content-Length`, keeps it, and answers `200`, or as
/// [`FakeServer::answer`] says while uploads are held.
async fn receive_upload(
    mut tcp: tokio::net::TcpStream,
    name: &str,
    head: &str,
    mut request: Vec<u8>,
    state: &Served,
) {
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or_default();
    let start = request
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(request.len(), |at| at + 4);
    let mut body = request.split_off(start);
    let mut buf = vec![0_u8; 64 * 1024];
    while body.len() < length {
        match tcp.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    state.uploads.lock().expect("uploads").push(body);
    let mut status = "200 OK";
    if state.hold_uploads.load(Ordering::SeqCst) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let stem = name.split('.').next().unwrap_or(name).to_owned();
        state.held.lock().expect("held").insert(stem, tx);
        let Ok(answer) = rx.await else {
            return;
        };
        status = answer;
    }
    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = tcp.write_all(answer.as_bytes()).await;
    let _ = tcp.shutdown().await;
}

async fn serve_ws(tcp: tokio::net::TcpStream, state: Served) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
            let conn_ws::FromClient::Request(req) = frame else {
                continue;
            };
            if req.tag == "orchestration.subscribeThread" {
                let thread = req.payload["threadId"].as_str().unwrap_or_default();
                state
                    .subscribed
                    .lock()
                    .expect("subscribed")
                    .push(thread.to_owned());
            }
            let exit = if req.tag == "assets.createUrl" {
                let id = req.payload["resource"]["attachmentId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                conn_ws::Exit::success(serde_json::json!({
                    "relativeUrl": format!("/attachments/{id}"),
                    "expiresAt": 4_102_444_800_000_u64,
                }))
            } else if req.tag == "attachments.createUploadUrl" {
                let name = req.payload["name"].as_str().unwrap_or_default();
                conn_ws::Exit::success(serde_json::json!({
                    "attachmentId": format!("pending-{name}"),
                    "relativeUrl": format!("/api/attachments/upload/{name}"),
                    "expiresAt": 4_102_444_800_000_u64,
                }))
            } else if req.tag == "orchestration.dispatchCommand" {
                state
                    .dispatches
                    .lock()
                    .expect("dispatches")
                    .push(req.payload.clone());
                conn_ws::Exit::success(serde_json::json!({ "sequence": 1 }))
            } else {
                conn_ws::Exit::die(conn_ws::error_defect("TestError", "not served"))
            };
            let reply = conn_ws::FromServer::Exit {
                request_id: req.id,
                exit,
            };
            let _ = ws
                .send(Message::Text(conn_ws::encode_server_frame(&reply).into()))
                .await;
        }
    }
}

fn mount(cx: &mut TestAppContext, server: &FakeServer) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    cx.executor().allow_parking();
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: server.config("primary-token"),
            label: Some("primary".to_owned()),
            orbit_server_id: Some("primary".to_owned()),
        }),
    );
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    (window, app)
}

fn use_store(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, store: &ImageStore) {
    let store = store.clone();
    cx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, _| chat.set_image_store_for_test(store));
    });
}

fn open_thread(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, id: &str, thread: ThreadState) {
    // Let the first device read finish before injecting rows into the thread it owns.
    if cx.read(|cx| app.read(cx).thread(id).is_none()) {
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread(id, cx)));
        let start = Instant::now();
        while cx.read(|cx| app.read(cx).thread(id).is_none()) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "thread never opened"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(id.to_owned(), thread, cx)
        })
    });
}

/// Renders one frame and returns how many gallery tiles painted a picture in it.
fn frame(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) -> usize {
    cx.update_window(window, |_, window, cx| {
        window.refresh();
        window.render_frame(cx);
        app.read(cx).chat_for_test().read(cx).ready_tiles_for_test()
    })
    .expect("mounted window")
}

/// Renders and runs the app's tasks until `want` tiles paint, and returns how long that took.
fn until_painted(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    want: usize,
) -> Duration {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if frame(cx, window, app) == want {
            return start.elapsed();
        }
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{want} tiles never painted");
}

/// Waits for the primary connection, so a thumbnail load has a server to ask.
fn until_connected(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) {
    for _ in 0..500 {
        cx.run_until_parked();
        if cx.read(|cx| app.read(cx).connected_for_test()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the primary never connected");
}

/// Lets background HTTP requests and disk writes finish.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui_kit::test]
fn a_reopened_thread_paints_its_pictures_in_the_first_frame_without_a_download(
    cx: &mut TestAppContext,
) {
    let server = FakeServer::spawn(Arc::from(screenshot_png()));
    let (window, app) = mount(cx, &server);
    let dir = tempfile::tempdir().expect("temp dir");
    let store = ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024);
    use_store(cx, &app, &store);
    until_connected(cx, &app);

    open_thread(cx, &app, "thread-selected", image_thread());
    let cold = until_painted(cx, window, &app, IMAGES);
    assert_eq!(
        server.total_downloads(),
        IMAGES,
        "each picture downloads once"
    );
    settle(cx);
    assert!(
        server.thread_reads().is_empty(),
        "opening the thread needs no outline or history reads"
    );
    let subscribed = server.state.subscribed.lock().expect("subscribed").clone();
    let mut once = subscribed.clone();
    once.sort();
    once.dedup();
    assert_eq!(
        subscribed.len(),
        once.len(),
        "a refused thread stream is not asked for again on the same connection"
    );

    open_thread(cx, &app, "thread-other", kitchen_sink_thread());
    for _ in 0..3 {
        frame(cx, window, &app);
    }
    let start = Instant::now();
    open_thread(cx, &app, "thread-selected", image_thread());
    assert_eq!(
        frame(cx, window, &app),
        IMAGES,
        "the first frame after reopening paints every picture"
    );
    let warm = start.elapsed();
    settle(cx);
    assert_eq!(
        server.total_downloads(),
        IMAGES,
        "reopening downloads nothing"
    );
    assert!(
        server.thread_reads().is_empty(),
        "reopening the thread needs no outline or history reads"
    );
    eprintln!(
        "image-cache timing: cold open {} ms, reopen (memory) {} ms",
        cold.as_millis(),
        warm.as_millis()
    );
}

#[gpui_kit::test]
fn a_partial_thread_fetches_its_outline_once_on_minimap_interaction(cx: &mut TestAppContext) {
    let server = FakeServer::spawn(Arc::from([]));
    let (window, app) = mount(cx, &server);
    until_connected(cx, &app);
    let mut thread = plain_thread();
    thread.has_more_history = true;
    open_thread(cx, &app, "thread-selected", thread);
    assert!(labelled(cx, window, "Show all prompts"));
    settle(cx);
    assert!(
        server.thread_reads().is_empty(),
        "even a partial thread opens without fetching the outline or paging history"
    );

    // The click moves the pointer over the control first. Both events request the outline.
    cx.update_window(window, |_, window, cx| window.click("chat-toc-load", cx))
        .expect("mounted window");
    let loaded = (0..500).any(|_| {
        cx.run_until_parked();
        if labelled(cx, window, "Turn 1: Earlier prompt") {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
        false
    });
    assert!(loaded, "the minimap never showed the off-page prompt");

    cx.update_window(window, |_, window, cx| {
        window.hover("chat-timeline-scroll", cx);
        window.hover("chat-toc-rail", cx);
    })
    .expect("mounted window");
    settle(cx);
    assert_eq!(
        server.thread_reads(),
        [OUTLINE_PATH],
        "the click shares the hover read and revisiting the minimap uses the cached outline"
    );
}

#[gpui_kit::test]
fn after_a_restart_pictures_decode_from_disk_without_a_download(cx: &mut TestAppContext) {
    let server = FakeServer::spawn(Arc::from(screenshot_png()));
    let (window, app) = mount(cx, &server);
    let dir = tempfile::tempdir().expect("temp dir");
    use_store(
        cx,
        &app,
        &ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024),
    );
    until_connected(cx, &app);
    open_thread(cx, &app, "thread-selected", image_thread());
    until_painted(cx, window, &app, IMAGES);
    settle(cx);
    assert_eq!(server.total_downloads(), IMAGES);

    // A restart: memory is empty and the store opens again from what is on disk.
    open_thread(cx, &app, "thread-other", kitchen_sink_thread());
    cx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.drop_thumbs_for_test(cx));
    });
    use_store(
        cx,
        &app,
        &ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024),
    );
    open_thread(cx, &app, "thread-selected", image_thread());
    let from_disk = until_painted(cx, window, &app, IMAGES);
    settle(cx);
    assert_eq!(
        server.total_downloads(),
        IMAGES,
        "pictures on disk never download again"
    );
    eprintln!(
        "image-cache timing: reopen after restart (disk) {} ms",
        from_disk.as_millis()
    );
}

#[gpui_kit::test]
fn another_environment_downloads_its_own_pictures(cx: &mut TestAppContext) {
    let primary = FakeServer::spawn(Arc::from(screenshot_png()));
    let mini = FakeServer::spawn(Arc::from(screenshot_png()));
    let (window, app) = mount(cx, &primary);
    let dir = tempfile::tempdir().expect("temp dir");
    use_store(
        cx,
        &app,
        &ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024),
    );
    until_connected(cx, &app);
    open_thread(cx, &app, "thread-selected", image_thread());
    until_painted(cx, window, &app, IMAGES);
    settle(cx);
    assert_eq!(primary.total_downloads(), IMAGES);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("mini", mini.config("mini-token"), cx);
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell("/tmp/mini", "Mini"),
                cx,
            );
        })
    });
    for _ in 0..500 {
        cx.run_until_parked();
        if cx.read(|cx| app.read(cx).linked_connected_for_test("mini")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // The same attachment ids on another server: its pictures are not the primary's.
    open_thread(cx, &app, "thread-mini", image_thread());
    until_painted(cx, window, &app, IMAGES);
    settle(cx);
    assert_eq!(
        mini.total_downloads(),
        IMAGES,
        "the linked server serves its own pictures"
    );
    assert_eq!(
        primary.total_downloads(),
        IMAGES,
        "the primary is not asked again"
    );

    // Back on the primary thread: still in memory, nothing downloads.
    open_thread(cx, &app, "thread-selected", image_thread());
    assert_eq!(frame(cx, window, &app), IMAGES);
    settle(cx);
    assert_eq!(
        primary.total_downloads() + mini.total_downloads(),
        2 * IMAGES
    );
}

/// The thread before the send: one user message with no attachments.
fn plain_thread() -> ThreadState {
    let mut thread = image_thread();
    let TimelineEntry::User { attachments, .. } = &mut thread.entries[0] else {
        panic!("expected the first user message");
    };
    attachments.clear();
    thread
}

/// The thread as the server echoes the send: message `sent.message_id` (its turn item is
/// `turn-item:<messageId>`) with the attachment as dispatched, under the id the server's claim
/// gave it.
fn echoed_thread(sent: &Sent, attachment_id: &str) -> ThreadState {
    let mut thread = image_thread();
    let TimelineEntry::User {
        id, attachments, ..
    } = &mut thread.entries[0]
    else {
        panic!("expected the first user message");
    };
    *id = format!("turn-item:{}", sent.message_id);
    let mut image = sent.image.clone();
    image.id = attachment_id.to_owned();
    *attachments = vec![conn_contract::ChatAttachment::Image(image)];
    thread
}

/// A message the composer sent: its id and its picture as the dispatch named it.
struct Sent {
    message_id: String,
    image: conn_contract::ChatImageAttachment,
}

/// The first value under `key` anywhere in `value`.
fn find_value<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|v| find_value(v, key))),
        serde_json::Value::Array(items) => items.iter().find_map(|v| find_value(v, key)),
        _ => None,
    }
}

/// The first string under `key` anywhere in `value`.
fn find_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    match value {
        serde_json::Value::Object(map) => map
            .get(key)
            .and_then(serde_json::Value::as_str)
            .or_else(|| map.values().find_map(|v| find_str(v, key))),
        serde_json::Value::Array(items) => items.iter().find_map(|v| find_str(v, key)),
        _ => None,
    }
}

/// Pastes `png` into the composer, waits for its upload, sends it, and returns what the
/// dispatch named.
fn send_picture(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    server: &FakeServer,
    png: Vec<u8>,
) -> Sent {
    let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.upload_image_for_test("shot.png", "image/png", png, window, cx);
        });
    })
    .expect("mounted window");
    let uploaded = (0..3000).any(|_| {
        cx.run_until_parked();
        let states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
        if states.iter().all(|(_, state)| state.starts_with("ready:")) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
        false
    });
    assert!(uploaded, "the upload never finished");
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| composer.submit(window, cx));
    })
    .expect("mounted window");
    for _ in 0..1000 {
        cx.run_until_parked();
        if let Some(command) = server.state.dispatches.lock().expect("dispatches").first() {
            let message_id = find_str(command, "messageId")
                .expect("the dispatch names its message")
                .to_owned();
            let attachment = find_value(command, "attachments")
                .and_then(|list| list.get(0))
                .cloned()
                .expect("the dispatch carries the picture");
            let image = serde_json::from_value(attachment).expect("an image attachment");
            return Sent { message_id, image };
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the send never reached the server");
}

/// A small picture in a colour of its own, so no two photos share their bytes.
fn photo_png(index: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::RgbImage::from_pixel(8, 8, image::Rgb([index * 30, 80, 200 - index * 20]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("the photo encodes as PNG");
    bytes
}

/// A thread's composer with a text draft and photos `photo-1`, `photo-2`, … whose uploads the
/// test answers one by one.
struct PhotoDraft {
    server: FakeServer,
    window: AnyWindowHandle,
    chat: Entity<crate::chat::ChatView>,
}

const PHOTO_TEXT: &str = "Seven photos from the walk";

impl PhotoDraft {
    fn attach(cx: &mut TestAppContext, photos: u8) -> Self {
        let server = FakeServer::spawn(Arc::from([]));
        server.hold_uploads();
        let (window, app) = mount(cx, &server);
        until_connected(cx, &app);
        open_thread(cx, &app, "thread-selected", plain_thread());
        frame(cx, window, &app);
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        cx.update_window(window, |_, window, cx| {
            let composer = chat.read(cx).composer_for_test();
            composer.update(cx, |composer, cx| {
                composer.set_text_for_test(PHOTO_TEXT, window, cx);
                for index in 1..=photos {
                    let name = format!("photo-{index}.png");
                    composer.upload_image_for_test(
                        &name,
                        "image/png",
                        photo_png(index),
                        window,
                        cx,
                    );
                }
            });
        })
        .expect("mounted window");
        Self {
            server,
            window,
            chat,
        }
    }

    /// Every photo's name and upload state, in the draft's order.
    fn states(&self, cx: &TestAppContext) -> Vec<(String, String)> {
        cx.read(|cx| {
            let composer = self.chat.read(cx).composer_for_test();
            composer.read(cx).attachment_states_for_test()
        })
    }

    fn text(&self, cx: &TestAppContext) -> String {
        cx.read(|cx| {
            let composer = self.chat.read(cx).composer_for_test();
            composer.read(cx).draft_text_for_test(cx)
        })
    }

    /// Submits as `Enter` does, whatever the Send button shows.
    fn submit(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            let composer = self.chat.read(cx).composer_for_test();
            composer.update(cx, |composer, cx| composer.submit(window, cx));
        })
        .expect("mounted window");
        settle(cx);
    }

    fn state(&self, cx: &TestAppContext, photo: &str) -> String {
        let states = self.states(cx);
        let name = format!("{photo}.png");
        let state = states.into_iter().find(|(n, _)| *n == name);
        state.expect("the photo is attached").1
    }

    /// The photos whose uploads reached the server and wait for an answer.
    fn held(&self) -> Vec<String> {
        let held = self.server.state.held.lock().expect("held");
        held.keys().cloned().collect()
    }

    /// Answers `photo`'s upload once the server has it, and waits for the state it leads to.
    fn finish(&self, cx: &mut TestAppContext, photo: &str, status: &'static str, state: &str) {
        self.until(cx, &format!("{photo} reaches the server"), |draft, _| {
            draft.held().iter().any(|held| held == photo)
        });
        self.server.answer(photo, status);
        self.until(cx, &format!("{photo} becomes {state}"), |draft, cx| {
            draft.state(cx, photo).starts_with(state)
        });
    }

    fn until(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        done: impl Fn(&Self, &mut TestAppContext) -> bool,
    ) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            cx.run_until_parked();
            if done(self, cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "never happened: {what}; the photos are {:?}",
            self.states(cx)
        );
    }

    fn dispatches(&self) -> Vec<serde_json::Value> {
        self.server
            .state
            .dispatches
            .lock()
            .expect("dispatches")
            .clone()
    }

    fn shows(&self, cx: &mut TestAppContext, id: &'static str) -> bool {
        cx.update_window(self.window, |_, window, cx| {
            window.refresh();
            window.render_frame(cx);
            window.try_find(id).is_some()
        })
        .expect("mounted window")
    }

    /// Send shows disabled, and submitting anyway (`Enter`) sends nothing and keeps the draft.
    fn assert_send_blocked(&self, cx: &mut TestAppContext, when: &str) {
        assert!(
            self.shows(cx, "chat-composer-send-disabled"),
            "Send is disabled {when}"
        );
        let before = self.states(cx);
        self.submit(cx);
        assert_eq!(self.dispatches().len(), 0, "nothing is sent {when}");
        assert_eq!(self.text(cx), PHOTO_TEXT, "the text stays {when}");
        assert_eq!(self.states(cx), before, "the photos stay {when}");
    }

    /// Clicks Send and returns the one dispatch: its text and its attachment ids.
    fn send(&self, cx: &mut TestAppContext) -> (String, Vec<String>) {
        assert!(self.shows(cx, "chat-composer-send"), "Send is enabled");
        cx.update_window(self.window, |_, window, cx| {
            window.click("chat-composer-send", cx);
        })
        .expect("mounted window");
        self.until(cx, "the message reaches the server", |draft, _| {
            !draft.dispatches().is_empty()
        });
        // A second submit of the same draft has nothing left to send.
        self.submit(cx);
        let dispatches = self.dispatches();
        assert_eq!(dispatches.len(), 1, "one message: {dispatches:?}");
        let text = find_str(&dispatches[0], "text")
            .expect("the text")
            .to_owned();
        let ids = find_value(&dispatches[0], "attachments")
            .and_then(serde_json::Value::as_array)
            .expect("the attachments")
            .iter()
            .map(|photo| photo["id"].as_str().expect("an id").to_owned())
            .collect();
        (text, ids)
    }
}

#[gpui_kit::test]
fn composer_sends_seven_photos_out_of_order_once(cx: &mut TestAppContext) {
    let draft = PhotoDraft::attach(cx, 7);
    draft.assert_send_blocked(cx, "before any photo is ready");

    // Three upload at once, in no fixed order. Of those, the last in the draft finishes first,
    // and photos 1 and 5 keep their slots until the other five are done.
    for left in (3..=7).rev() {
        draft.until(cx, "every slot is taken", |draft, _| {
            draft.held().len() == left.min(3)
        });
        let photo = draft
            .held()
            .into_iter()
            .filter(|photo| !["photo-1", "photo-5"].contains(&photo.as_str()))
            .max()
            .expect("a third photo uploads");
        draft.finish(cx, &photo, "200 OK", "ready:");
    }
    for photo in ["photo-1", "photo-5"] {
        assert_eq!(draft.state(cx, photo), "uploading");
    }
    draft.assert_send_blocked(cx, "while photos 1 and 5 upload");
    draft.finish(cx, "photo-5", "200 OK", "ready:");
    draft.assert_send_blocked(cx, "while photo 1 uploads");
    draft.finish(cx, "photo-1", "200 OK", "ready:");

    let ready: Vec<String> = (1..=7)
        .map(|index| {
            let state = draft.state(cx, &format!("photo-{index}"));
            let id = state.strip_prefix("ready:").expect("no photo spins");
            assert!(id.starts_with(&format!("pending-photo-{index}.")), "{id}");
            id.to_owned()
        })
        .collect();
    let (text, sent) = draft.send(cx);
    assert_eq!(text, PHOTO_TEXT);
    assert_eq!(sent, ready, "each photo once, in the draft's order");
}

#[gpui_kit::test]
fn a_failed_photo_blocks_send_until_it_is_retried(cx: &mut TestAppContext) {
    let draft = PhotoDraft::attach(cx, 2);
    draft.finish(cx, "photo-2", "200 OK", "ready:");
    draft.finish(cx, "photo-1", "503 Service Unavailable", "error:");
    draft.assert_send_blocked(cx, "while photo 1 has failed");

    // Only the photo whose chip says so uploads again.
    click_row(
        cx,
        draft.window,
        "Retry upload",
        gpui_kit::MouseButton::Left,
    );
    assert_eq!(draft.state(cx, "photo-1"), "uploading");
    draft.finish(cx, "photo-1", "200 OK", "ready:");
    let uploads = draft.server.state.uploads.lock().expect("uploads").len();
    assert_eq!(uploads, 3, "photo 2 uploads once, photo 1 twice");
    let (text, sent) = draft.send(cx);
    assert_eq!(text, PHOTO_TEXT);
    assert_eq!(sent.len(), 2, "{sent:?}");
}

/// The server's id for the sent picture: a new one, as `AttachmentStore::claim` gives.
const CLAIMED_ID: &str = "thread-0b5f-2d6e1c0a-3c1e-4c55-9d1a-7f2c3b4a5d6e.png";

#[gpui_kit::test]
fn a_sent_picture_paints_in_the_echos_first_frame_without_a_download(cx: &mut TestAppContext) {
    let server = FakeServer::spawn(Arc::from(screenshot_png()));
    let (window, app) = mount(cx, &server);
    let dir = tempfile::tempdir().expect("temp dir");
    use_store(
        cx,
        &app,
        &ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024),
    );
    until_connected(cx, &app);
    open_thread(cx, &app, "thread-selected", plain_thread());
    frame(cx, window, &app);

    let start = Instant::now();
    let sent = send_picture(cx, window, &app, &server, screenshot_png());
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let decoded = (0..3000).any(|_| {
        cx.run_until_parked();
        if cx.read(|cx| chat.read(cx).sent_images_decoded_for_test(&sent.message_id)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
        false
    });
    assert!(decoded, "the sent picture never decoded");
    let ready = start.elapsed();

    // The echo: the same message, its picture under the id the server's claim gave it.
    open_thread(
        cx,
        &app,
        "thread-selected",
        echoed_thread(&sent, CLAIMED_ID),
    );
    assert_eq!(
        frame(cx, window, &app),
        1,
        "the echoed bubble's first frame paints the picture"
    );
    settle(cx);
    assert_eq!(
        server.total_downloads(),
        0,
        "the sent picture never downloads"
    );

    // The bytes on disk are the ones the server stored (the upload scaled the screenshot).
    let environment = cx
        .read(|cx| chat.read(cx).environment_key_for_test())
        .expect("the primary has an environment key");
    let uploaded = server.state.uploads.lock().expect("uploads")[0].clone();
    assert_ne!(uploaded, screenshot_png(), "the upload re-encoded it");
    let reopened = ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024);
    assert_eq!(
        reopened.get(&environment, CLAIMED_ID).as_deref(),
        Some(uploaded.as_slice()),
        "the store keeps what the server serves, under the server's id"
    );

    // The full-image viewer reads the same bytes.
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_image_viewer_for_test(
                vec![crate::chat::image_viewer::ViewerItem::new(
                    CLAIMED_ID,
                    "shot.png",
                    "image/png",
                )],
                0,
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .expect("mounted window");
    let viewer = cx.read(|cx| app.read(cx).image_viewer_for_test().expect("open"));
    let shown = (0..3000).any(|_| {
        cx.run_until_parked();
        if cx.read(|cx| viewer.read(cx).ready_for_test()) == [true] {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
        false
    });
    assert!(shown, "the viewer never showed the picture");
    assert_eq!(server.total_downloads(), 0, "the viewer downloads nothing");
    eprintln!(
        "sent-image timing: send to decoded thumbnail {} ms",
        ready.as_millis()
    );
}

#[gpui_kit::test]
fn a_sent_picture_echoed_at_once_never_downloads_and_survives_a_restart(cx: &mut TestAppContext) {
    let server = FakeServer::spawn(Arc::from(screenshot_png()));
    let (window, app) = mount(cx, &server);
    let dir = tempfile::tempdir().expect("temp dir");
    use_store(
        cx,
        &app,
        &ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024),
    );
    until_connected(cx, &app);
    open_thread(cx, &app, "thread-selected", plain_thread());
    frame(cx, window, &app);

    // The echo lands before the picture decodes: the tile waits for that decode.
    let sent = send_picture(cx, window, &app, &server, screenshot_png());
    open_thread(
        cx,
        &app,
        "thread-selected",
        echoed_thread(&sent, CLAIMED_ID),
    );
    until_painted(cx, window, &app, 1);
    settle(cx);
    assert_eq!(server.total_downloads(), 0);

    // A restart: memory is empty and the store opens again from what is on disk.
    open_thread(cx, &app, "thread-other", kitchen_sink_thread());
    cx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.drop_thumbs_for_test(cx));
    });
    use_store(
        cx,
        &app,
        &ImageStore::at(dir.path().to_path_buf(), 256 * 1024 * 1024),
    );
    open_thread(
        cx,
        &app,
        "thread-selected",
        echoed_thread(&sent, CLAIMED_ID),
    );
    until_painted(cx, window, &app, 1);
    settle(cx);
    assert_eq!(
        server.total_downloads(),
        0,
        "after a restart the sent picture comes from disk"
    );
}
