//! The terminal belongs to the thread on screen: its shell runs on the thread's server, through
//! that environment's connection and in the thread's folder, and waits while no server is
//! confirmed; only the offline demo fixture keeps a local shell; switching threads switches
//! sessions.

use std::time::Duration;

use conn_client::{ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig};
use conn_theme::Tokens;
use futures::StreamExt as _;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, Point, TestAppContext,
    point, px, size,
};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::{
    linked_mini_shell, make_thread_shell, mount_two_thread_app, press, release, render_frames,
    two_project_shell,
};
use crate::live::RT;
use crate::panels::terminal::TerminalPanel;
use crate::panels::terminal_target::{SessionKey, TerminalFolder, TerminalStart, TerminalTarget};

type Requests = std::sync::mpsc::Receiver<(String, Value)>;

/// A loopback server that reports every `terminal.*` request it hears.
fn terminal_server() -> (
    Connection,
    Requests,
    tokio::sync::mpsc::Receiver<ClientEvent>,
) {
    let (tx, rx) = std::sync::mpsc::channel::<(String, Value)>();
    let addr = RT.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let addr = listener.local_addr().expect("listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            if let conn_ws::FromClient::Request(req) = frame
                                && req.tag.starts_with("terminal.")
                            {
                                let _ = tx.send((req.tag, req.payload));
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    let config = ServerConfig {
        http_base_url: url::Url::parse(&format!("http://{addr}")).expect("loopback URL"),
        credential: Credential::Bearer("test-token".to_owned()),
    };
    let (connection, mut events) = Connection::start(config, RT.handle());
    RT.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                return;
            }
        }
        panic!("the loopback server never connected");
    });
    (connection, rx, events)
}

/// The next request the server heard, once the app has run long enough to send it.
fn next_request(cx: &mut TestAppContext, requests: &Requests) -> Option<(String, Value)> {
    for _ in 0..100 {
        cx.run_until_parked();
        if let Ok(request) = requests.try_recv() {
            return Some(request);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn new_panel(cx: &mut TestAppContext) -> Entity<TerminalPanel> {
    let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
    let tokens = Tokens::derive(&theme);
    cx.new(|cx| TerminalPanel::new(tokens, cx))
}

fn target(environment: Option<&str>, thread: &str, cwd: &str, remote: bool) -> TerminalTarget {
    TerminalTarget {
        key: SessionKey {
            environment: environment.map(str::to_owned),
            thread: Some(thread.to_owned()),
        },
        cwd: Some(cwd.to_owned()),
        folder: TerminalFolder::Unbound,
        label: environment.map(str::to_owned),
        remote,
        start: TerminalStart::Start,
    }
}

/// A target for a thread bound to its own folder `path` (as the record carries it).
fn bound_target(
    environment: Option<&str>,
    thread: &str,
    path: &str,
    remote: bool,
) -> TerminalTarget {
    TerminalTarget {
        folder: TerminalFolder::Bound,
        ..target(environment, thread, path, remote)
    }
}

/// Draws `panel` alone in a window.
fn show_in_window(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> AnyWindowHandle {
    let panel = panel.clone();
    cx.update(|cx| {
        gpui_kit::init(cx);
        let bounds = Bounds::new(Point::default(), size(px(640.0), px(400.0)));
        let options = gpui_kit::WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        let (window, _) = gpui_kit::open_window(options, cx, move |_, _| panel)
            .expect("a headless test window opens");
        window
    })
}

fn show(
    cx: &mut TestAppContext,
    panel: &Entity<TerminalPanel>,
    target: TerminalTarget,
    connection: Option<Connection>,
) {
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_target(target, connection, cx);
            panel.ensure_started(cx);
        });
    });
}

fn sessions(
    cx: &mut TestAppContext,
    panel: &Entity<TerminalPanel>,
) -> Vec<(SessionKey, &'static str)> {
    cx.read(|cx| panel.read(cx).sessions_for_test())
}

// ------------------------------------------------ a connection that drops and comes back

/// What the scripted shell shows when it starts and after a form feed.
const PROMPT: &str = "agent$ ";

/// What a test tells the scripted terminal server to do.
#[derive(Clone, Debug)]
enum Control {
    /// Close every open socket. The server keeps listening, so the client can reconnect.
    Drop,
    /// The shell prints `data`; every attached socket hears it.
    Output(String),
    /// The shell exits.
    Exit,
    /// The clears that wait ([`ScriptedServer::hold_clears`]) on the newest socket are carried out, and later ones at once.
    ReleaseClears,
    /// The viewer fell behind: it gets what the server remembers now on the stream it has.
    Resync,
    /// The server starts over without the terminal, and closes every open socket.
    Restart,
}

/// What the scripted server does with Clear, on every socket.
#[derive(Default)]
struct ClearScript {
    /// Every `terminal.clear` waits.
    holds: std::sync::atomic::AtomicBool,
    /// The next clear is followed by this much output that the viewer falls behind: instead of
    /// `cleared` it gets a snapshot, before the answer (`true`) or after it.
    overflow: std::sync::Mutex<Option<(String, bool)>>,
    /// The connection goes under the next form feed, which never reaches the shell.
    drops_form_feed: std::sync::atomic::AtomicBool,
    /// The connection goes after the next form feed. The shell answered it, but nobody hears.
    drops_form_feed_answer: std::sync::atomic::AtomicBool,
    /// What is typed on the prompt, and how far the cursor stands before its end. The shell draws
    /// it again like that.
    input: std::sync::Mutex<(String, usize)>,
}

/// A loopback server that plays a terminal: like the real one it starts it for an attach that names
/// a folder, and refuses one that names none when it has no terminal. It answers `terminal.attach` with a snapshot of the
/// shell's history, then streams what `Control::Output` prints. It reports each `terminal.*`
/// request with the number of the socket that sent it.
pub(super) struct ScriptedServer {
    /// Where it listens, for an app that connects to it as its primary server.
    pub(super) url: url::Url,
    connection: Connection,
    control: tokio::sync::broadcast::Sender<Control>,
    script: std::sync::Arc<ClearScript>,
    history: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    heard: std::sync::mpsc::Receiver<(usize, String, Value)>,
    seen: Vec<(usize, String, Value)>,
    _events: tokio::sync::mpsc::Receiver<ClientEvent>,
}

impl ScriptedServer {
    pub(super) fn start() -> Self {
        let (control, _) = tokio::sync::broadcast::channel::<Control>(16);
        let (heard_tx, heard) = std::sync::mpsc::channel();
        let history = std::sync::Arc::new(std::sync::Mutex::new(Some(PROMPT.to_owned())));
        let sockets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let script = std::sync::Arc::new(ClearScript::default());
        let remembered = history.clone();
        let addr = RT.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind a loopback listener");
            let addr = listener.local_addr().expect("listener address");
            let (control, script) = (control.clone(), script.clone());
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    tokio::spawn(scripted_socket(
                        tcp,
                        sockets.clone(),
                        control.subscribe(),
                        heard_tx.clone(),
                        history.clone(),
                        script.clone(),
                    ));
                }
            });
            addr
        });
        let url = url::Url::parse(&format!("http://{addr}")).expect("loopback URL");
        let config = ServerConfig {
            http_base_url: url.clone(),
            credential: Credential::Bearer("test-token".to_owned()),
        };
        let (connection, mut events) = Connection::start(config, RT.handle());
        RT.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                    tokio::time::timeout(Duration::from_secs(1), events.recv()).await
                {
                    return;
                }
            }
            panic!("the scripted server never connected");
        });
        Self {
            url,
            connection,
            control,
            script,
            history: remembered,
            heard,
            seen: Vec::new(),
            _events: events,
        }
    }

    /// Every `terminal.clear` from now on waits, history and answer alike.
    fn hold_clears(&self) {
        self.script
            .holds
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Carries out the clear that waits on the newest socket, and later ones at once.
    fn release_clears(&self) {
        self.script
            .holds
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.tell(Control::ReleaseClears);
    }

    /// `input` is typed on the prompt, without Enter.
    fn type_ahead(&self, input: &str) {
        self.edit_ahead(input, 0);
    }

    /// The same, with the cursor moved `left` from its end.
    fn edit_ahead(&self, input: &str, left: usize) {
        *self.script.input.lock().expect("input") = (input.to_owned(), left);
    }

    fn remembers(&self, text: &str) -> bool {
        let history = self.history.lock().expect("history");
        history
            .as_ref()
            .is_some_and(|history| history.contains(text))
    }

    /// The shell prints `text` while nobody is connected.
    fn print_unseen(&self, text: &str) {
        let mut history = self.history.lock().expect("history");
        history.get_or_insert_default().push_str(text);
    }

    /// Another connection to it, as after its link was renewed.
    fn connect_again(&self) -> (Connection, tokio::sync::mpsc::Receiver<ClientEvent>) {
        let config = ServerConfig {
            http_base_url: self.url.clone(),
            credential: Credential::Bearer("test-token".to_owned()),
        };
        Connection::start(config, RT.handle())
    }

    /// Its shell is gone, as after a restart of the server.
    pub(super) fn lose_shell(&self) {
        self.tell(Control::Restart);
    }

    fn tell(&self, control: Control) {
        self.control
            .send(control)
            .expect("a socket listens for the control message");
    }

    /// Every `terminal.*` request heard so far, as (socket number, tag, payload).
    pub(super) fn requests(&mut self) -> &[(usize, String, Value)] {
        while let Ok(request) = self.heard.try_recv() {
            self.seen.push(request);
        }
        &self.seen
    }

    fn count(&mut self, tag: &str) -> usize {
        self.requests().iter().filter(|(_, t, _)| t == tag).count()
    }

    /// Number of distinct sockets that sent a `terminal.*` request (ignores silent TCP accepts).
    fn sockets_heard(&mut self) -> usize {
        self.requests()
            .iter()
            .map(|(socket, _, _)| *socket)
            .collect::<std::collections::HashSet<_>>()
            .len()
    }
}

fn terminal_event(kind: &str, extra: Value) -> Value {
    let mut event = serde_json::json!({
        "type": kind, "threadId": "thread-a", "terminalId": "term-1"
    });
    if let (Some(event), Some(extra)) = (event.as_object_mut(), extra.as_object()) {
        event.extend(extra.clone());
    }
    event
}

fn snapshot_event(history: &str) -> Value {
    serde_json::json!({
        "type": "snapshot",
        "snapshot": {
            "threadId": "thread-a", "terminalId": "term-1",
            "cwd": "/srv/a", "worktreePath": null, "status": "running",
            "pid": 1, "history": history,
            "exitCode": null, "exitSignal": null, "label": "zsh",
            "updatedAt": "2026-11-26T10:00:00.000Z"
        }
    })
}

async fn scripted_socket(
    tcp: tokio::net::TcpStream,
    sockets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    mut control: tokio::sync::broadcast::Receiver<Control>,
    heard: std::sync::mpsc::Sender<(usize, String, Value)>,
    history: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    script: std::sync::Arc<ClearScript>,
) {
    use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
    use futures::SinkExt as _;

    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    let socket = sockets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut attach_id = None;
    let mut held = Vec::new();
    loop {
        let chunk = |request_id, event| {
            Message::Text(
                encode_server_frame(&FromServer::Chunk {
                    request_id,
                    values: vec![event],
                })
                .into(),
            )
        };
        tokio::select! {
            message = ws.next() => {
                let Some(Ok(Message::Text(text))) = message else { return };
                for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                    let FromClient::Request(req) = frame else { continue };
                    if !req.tag.starts_with("terminal.") {
                        continue;
                    }
                    let _ = heard.send((socket, req.tag.clone(), req.payload.clone()));
                    if script.holds.load(std::sync::atomic::Ordering::SeqCst) && req.tag == "terminal.clear" {
                        held.push(req.id);
                        continue;
                    }
                    let folder = req.payload.get("cwd").is_some();
                    let screen = {
                        let mut history = history.lock().expect("history");
                        if history.is_none() && folder {
                            *history = Some(PROMPT.to_owned());
                        }
                        history.clone()
                    };
                    if req.tag == "terminal.attach" && screen.is_none() {
                        let refusal = serde_json::json!({
                            "_tag": "TerminalSessionLookupError",
                            "threadId": "thread-a", "terminalId": "term-1"
                        });
                        let reply = FromServer::Exit {
                            request_id: req.id,
                            exit: Exit::fail(refusal),
                        };
                        let _ = ws.send(Message::Text(encode_server_frame(&reply).into())).await;
                    } else if req.tag == "terminal.attach" {
                        attach_id = Some(req.id.clone());
                        let snapshot = snapshot_event(screen.as_deref().unwrap_or_default());
                        let _ = ws.send(chunk(req.id, snapshot)).await;
                    } else {
                        // Clear empties the history, and the shell draws its prompt again for a
                        // form feed.
                        let (mut event, mut late) = (None, None);
                        let mut unanswered = false;
                        if req.payload["data"] == "\x0c"
                            && script
                                .drops_form_feed
                                .swap(false, std::sync::atomic::Ordering::SeqCst)
                        {
                            let _ = ws.close(None).await;
                            return;
                        }
                        let overflow = (req.tag == "terminal.clear")
                            .then(|| script.overflow.lock().expect("overflow").take())
                            .flatten();
                        if let Some(history) = history.lock().expect("history").as_mut() {
                            if req.tag == "terminal.clear" {
                                history.clear();
                                event = Some(terminal_event("cleared", serde_json::json!({})));
                                if let Some((output, first)) = overflow {
                                    history.push_str(&output);
                                    let snapshot = Some(snapshot_event(history));
                                    (event, late) = if first {
                                        (snapshot, None)
                                    } else {
                                        (None, snapshot)
                                    };
                                }
                            } else if req.payload["data"] == "\x0c" {
                                let (input, left) = script.input.lock().expect("input").clone();
                                let left = "\x08".repeat(left);
                                let answer =
                                    format!("\x1b[H\x1b[2J\x1b[J{PROMPT}{input}\x1b[K{left}");
                                history.push_str(&answer);
                                unanswered = script
                                    .drops_form_feed_answer
                                    .swap(false, std::sync::atomic::Ordering::SeqCst);
                                let data = serde_json::json!({ "data": answer });
                                event = Some(terminal_event("output", data));
                            }
                        }
                        if unanswered {
                            let _ = ws.close(None).await;
                            return;
                        }
                        if let (Some(event), Some(id)) = (event, attach_id.clone()) {
                            let _ = ws.send(chunk(id, event)).await;
                        }
                        let reply = FromServer::Exit {
                            request_id: req.id,
                            exit: Exit::success(Value::Null),
                        };
                        let _ = ws.send(Message::Text(encode_server_frame(&reply).into())).await;
                        if let (Some(event), Some(id)) = (late, attach_id.clone()) {
                            let _ = ws.send(chunk(id, event)).await;
                        }
                    }
                }
            }
            told = control.recv() => match told {
                Ok(Control::Drop) => {
                    let _ = ws.close(None).await;
                    return;
                }
                Ok(Control::Restart) => {
                    *history.lock().expect("history") = None;
                    let _ = ws.close(None).await;
                    return;
                }
                Ok(Control::Resync) => {
                    let screen = history.lock().expect("history").clone().unwrap_or_default();
                    if let Some(id) = attach_id.clone() {
                        let _ = ws.send(chunk(id, snapshot_event(&screen))).await;
                    }
                }
                Ok(Control::ReleaseClears) => {
                    let newest = sockets.load(std::sync::atomic::Ordering::SeqCst) == socket + 1;
                    for request_id in held.drain(..).filter(|_| newest) {
                        if let Some(history) = history.lock().expect("history").as_mut() {
                            history.clear();
                        }
                        if let Some(id) = attach_id.clone() {
                            let event = terminal_event("cleared", serde_json::json!({}));
                            let _ = ws.send(chunk(id, event)).await;
                        }
                        let exit = Exit::success(Value::Null);
                        let reply = FromServer::Exit { request_id, exit };
                        let _ = ws.send(Message::Text(encode_server_frame(&reply).into())).await;
                    }
                }
                Ok(Control::Output(data)) => {
                    // Every open socket hears it, and the newest one remembers it.
                    let newest = sockets.load(std::sync::atomic::Ordering::SeqCst) == socket + 1;
                    if newest && let Some(history) = history.lock().expect("history").as_mut() {
                        history.push_str(&data);
                    }
                    if let Some(id) = attach_id.clone() {
                        let event = terminal_event("output", serde_json::json!({ "data": data }));
                        let _ = ws.send(chunk(id, event)).await;
                    }
                }
                Ok(Control::Exit) => {
                    if let Some(id) = attach_id.clone() {
                        let event = terminal_event(
                            "exited",
                            serde_json::json!({ "exitCode": 0, "exitSignal": null }),
                        );
                        let _ = ws.send(chunk(id, event)).await;
                    }
                }
                Err(_) => return,
            },
        }
    }
}

/// Runs the app (and its clock, which times the reattach delay) until `done` holds.
fn wait_until(
    cx: &mut TestAppContext,
    what: &str,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) {
    for _ in 0..400 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        cx.executor().advance_clock(Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

fn first_row(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> String {
    cx.read(|cx| panel.read(cx).first_row_for_test())
}

fn reconnecting(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> bool {
    cx.read(|cx| panel.read(cx).reconnecting_for_test())
}

fn type_into(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>, text: &str) {
    cx.update(|cx| panel.update(cx, |panel, cx| panel.type_for_test(text, cx)));
}

/// The first cell as drawn, and the columns and rows of the grid.
fn drawn(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> (Bounds<Pixels>, u16, u16) {
    cx.read(|cx| panel.read(cx).grid_for_test())
        .expect("the terminal is drawn")
}

fn bounds_of(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> Bounds<Pixels> {
    cx.update_window(window, |_, window, _| window.find(id).bounds())
        .expect("the window is open")
}

/// The last card as painted, its edge included: the right panel's, or the thread's without one.
fn painted_last_card(cx: &mut TestAppContext, window: AnyWindowHandle) -> Bounds<Pixels> {
    let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
    let tokens = Tokens::derive(&theme);
    cx.update_window(window, |_, window, _| {
        let cards = super::shell_cards::cards(window, &tokens);
        cards.last().expect("a card").0
    })
    .expect("the window is open")
}

/// Drags from `from` to `to` and returns what that selects.
fn select(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<TerminalPanel>,
    from: Point<Pixels>,
    to: Point<Pixels>,
) -> Option<String> {
    cx.update_window(window, |_, window, cx| {
        window.pointer_move(from, None, cx);
        window.pointer_down(from, MouseButton::Left, cx);
        window.pointer_move(to, Some(MouseButton::Left), cx);
    })
    .expect("the window is open");
    release(cx, window, to);
    cx.read(|cx| panel.read(cx).selection_for_test())
}

/// Prints a mark in the first and the last cell of the terminal as it is drawn now, and finds both
/// under the pointer. `frame` is the painted card, or its part under the drawer's line: the
/// actions float 4px from its top and right, and the first row is centred on them.
fn assert_grid_under_actions(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<TerminalPanel>,
    server: &ScriptedServer,
    frame: Bounds<Pixels>,
    at: &str,
) {
    render_frames(cx, window);
    let actions = bounds_of(cx, window, "terminal-actions");
    assert_eq!(actions.top() - frame.top(), px(4.0), "{at}");
    assert_eq!(frame.right() - actions.right(), px(4.0), "{at}");
    assert_eq!(actions.size.height, px(28.0), "{at}");
    let (cell, cols, rows) = drawn(cx, panel);
    assert_eq!(cell.left() - frame.left(), px(16.0), "{at}");
    assert_eq!(cell.center().y - frame.top(), px(18.0), "{at}");
    let end = point(
        cell.left() + cell.size.width * f32::from(cols),
        cell.top() + cell.size.height * f32::from(rows),
    );
    for (free, cell) in [
        (frame.right() - end.x, cell.size.width),
        (frame.bottom() - end.y, cell.size.height),
    ] {
        assert!(
            free >= px(12.0) && free < px(12.0) + cell,
            "{at}: {free:?} after the last whole cell"
        );
    }

    server.tell(Control::Output(format!(
        "\x1b[2J\x1b[{rows};{cols}HZ\x1b[HA {at}"
    )));
    let first = format!("A {at}");
    wait_until(cx, "the marks", |cx| first_row(cx, panel) == first);
    render_frames(cx, window);
    let inset = px(1.0);
    let (left, right) = (cell.left() + inset, cell.right() - inset);
    let y = cell.top() + inset;
    let picked = select(cx, window, panel, point(left, y), point(right, y));
    assert_eq!(picked.as_deref(), Some("A"), "{at}: the first cell");
    let y = end.y - inset;
    let from = point(end.x - cell.size.width + inset, y);
    let picked = select(cx, window, panel, from, point(end.x - inset, y));
    assert_eq!(picked.as_deref(), Some("Z"), "{at}: the last cell");
    // A drag that leaves the terminal ends at its last cell.
    let outside = point(frame.right() + px(40.0), frame.bottom() + px(40.0));
    let picked = select(
        cx,
        window,
        panel,
        cell.center() - point(px(3.0), px(0.0)),
        outside,
    );
    let picked = picked.expect("everything is selected");
    assert!(
        picked.starts_with(&first) && picked.trim_end().ends_with('Z'),
        "{at}: {picked:?}"
    );
}

/// The last size the server heard, in an attach or a resize.
fn heard_size(server: &mut ScriptedServer) -> Option<(u64, u64)> {
    let sizes = server.requests().iter().rev();
    sizes
        .filter(|(_, tag, _)| tag == "terminal.attach" || tag == "terminal.resize")
        .find_map(|(.., sent)| Some((sent["cols"].as_u64()?, sent["rows"].as_u64()?)))
}

fn wait_for_size(
    cx: &mut TestAppContext,
    panel: &Entity<TerminalPanel>,
    server: &mut ScriptedServer,
) {
    wait_until(cx, "the server to hear the size drawn", |cx| {
        let (_, cols, rows) = drawn(cx, panel);
        heard_size(server) == Some((cols.into(), rows.into()))
    });
}

/// The app on the thread `thread-a` of `server`.
fn mount_on_server(
    cx: &mut TestAppContext,
    server: &ScriptedServer,
) -> (
    AnyWindowHandle,
    Entity<crate::app::ConnMacApp>,
    Entity<TerminalPanel>,
) {
    let (window, app) = mount_with_orbit_sync(cx, crate::session_state::SessionState::default());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.await_orbit_launch_for_test(cx);
            confirm_server(app, server, cx);
        })
    });
    render_frames(cx, window);
    let (terminal, root) = cx.read(|cx| {
        let app = app.read(cx);
        let panel = app.right_panel_for_test().read(cx);
        (panel.terminal_entity(), app.root_focus_for_test())
    });
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        window.focus(&root, cx);
    })
    .expect("the window is open");
    (window, app, terminal)
}

/// The Hub confirms `server`, and its thread `thread-a` shows.
fn confirm_server(
    app: &mut crate::app::ConnMacApp,
    server: &ScriptedServer,
    cx: &mut gpui_kit::Context<'_, crate::app::ConnMacApp>,
) {
    app.connect_primary_for_test(server.url.clone(), "studio", cx);
    let mut shell = two_project_shell();
    shell.threads.push(make_thread_shell(super::ThreadSeedSpec {
        id: "thread-a",
        project_id: "proj-other",
        title: "Terminal thread",
        status: "completed",
        activity_run_status: None,
        pinned_at: None,
        settled_at: None,
        pending_kind: None,
    }));
    shell.synchronized = true;
    app.set_shell(shell, cx);
    app.select_thread("thread-a", cx);
}

/// Clear and Restart are one themed container over the first row. A press on either reaches
/// nothing under it and gives the keyboard back to the terminal; only Restart starts over.
#[gpui_kit::test]
fn the_terminals_actions_float_over_its_first_row(cx: &mut TestAppContext) {
    use crate::panels::chrome::{bar_control_border, bar_fill};

    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let (window, app, terminal) = mount_on_server(cx, &server);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(conn_state::RightPanelTab::Terminal, cx)
        })
    });
    render_frames(cx, window);
    wait_until(cx, "the shell", |cx| first_row(cx, &terminal) == "agent$");

    for theme_id in ["dark-ocean", "conn-light"] {
        let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
        let tokens = Tokens::derive(&theme);
        cx.update(|cx| app.update(cx, |app, cx| app.set_tokens(tokens.clone(), cx)));
        render_frames(cx, window);
        cx.update_window(window, |_, window, _| {
            let group = window.find("terminal-actions").bounds();
            let (fill, line) = super::hover_card::painted_card(window, group);
            assert_eq!(fill.background, bar_fill(&tokens).into(), "{theme_id}");
            let corners = gpui_kit::Corners::all(px(10.0)).scale(window.scale_factor());
            assert_eq!(fill.corner_radii, corners, "{theme_id}");
            for piece in line {
                assert_eq!(
                    piece.border_color,
                    bar_control_border(&tokens),
                    "{theme_id}"
                );
            }
            let panel = window.find("terminal-panel").bounds();
            assert_eq!(window.find_by_label("Terminal on studio").bounds(), panel);
            for label in ["Clear terminal", "Restart terminal"] {
                let button = window.find_by_label(label).bounds();
                assert_eq!(button.size, size(px(24.0), px(24.0)), "{label}");
                assert_eq!(button.center().y, group.center().y, "{label}");
            }
        })
        .expect("the window is open");
    }

    // A line of text runs under both buttons.
    let (_, cols, _) = drawn(cx, &terminal);
    server.tell(Control::Output(format!(
        "\x1b[2J\x1b[H{}",
        "x".repeat(cols.into())
    )));
    wait_until(cx, "the text", |cx| {
        first_row(cx, &terminal).starts_with("xxx")
    });
    let root = cx.read(|cx| app.read(cx).root_focus_for_test());
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.focus(&root, cx);
            window.render_frame(cx);
            window.click(id, cx);
        })
        .expect("the window is open");
        render_frames(cx, window);
    };
    let writes = |server: &mut ScriptedServer| -> Vec<String> {
        let heard = server.requests().iter();
        heard
            .filter(|(_, tag, _)| tag == "terminal.write")
            .map(|(.., sent)| sent["data"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    click(cx, "terminal-clear-btn");
    wait_until(cx, "the clear", |_| server.count("terminal.clear") == 1);
    assert_eq!(cx.read(|cx| terminal.read(cx).selection_for_test()), None);
    press(cx, window, "enter");
    wait_until(cx, "a key after Clear", |_| {
        writes(&mut server) == ["\x0c", "\r"]
    });
    assert_eq!(server.count("terminal.close"), 0, "Clear keeps the shell");
    assert_eq!(server.count("terminal.attach"), 1);

    click(cx, "terminal-restart-btn");
    wait_until(cx, "the new shell", |_| {
        server.count("terminal.attach") == 2
    });
    assert_eq!(server.count("terminal.close"), 1);
    assert_eq!(cx.read(|cx| terminal.read(cx).selection_for_test()), None);
    press(cx, window, "enter");
    wait_until(cx, "a key after Restart", |_| {
        writes(&mut server).len() == 3
    });
    wait_for_size(cx, &terminal, &mut server);
    assert_eq!(server.count("terminal.attach"), 2, "one press, one restart");
    assert_eq!(sessions(cx, &terminal).len(), 1);
}

/// What Clear cleared stays away through resizes, a thread switch and a lost connection, in the
/// right panel and under the thread. Clear pressed while the connection is away counts too.
#[gpui_kit::test]
fn cleared_output_stays_away_from_every_view_of_the_terminal(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let (window, app, terminal) = mount_on_server(cx, &server);
    let old: String = (1..=80).map(|n| format!("old-{n}\r\n")).collect();
    let lines = |cx: &mut TestAppContext| cx.read(|cx| terminal.read(cx).lines_for_test());
    let prompt = [PROMPT.trim_end()];
    let resize = |cx: &mut TestAppContext, height: f32| {
        cx.simulate_window_resize(window, size(px(1440.0), px(height)));
        render_frames(cx, window);
    };
    for under_the_thread in [false, true] {
        let view = format!("under the thread: {under_the_thread}");
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                if under_the_thread {
                    app.toggle_right_panel(cx);
                } else {
                    app.select_right_panel_tab(conn_state::RightPanelTab::Terminal, cx);
                }
            })
        });
        if under_the_thread {
            let root = cx.read(|cx| app.read(cx).root_focus_for_test());
            cx.update_window(window, |_, window, cx| window.focus(&root, cx))
                .expect("the window is open");
            press(cx, window, "cmd-j");
        }
        render_frames(cx, window);
        wait_until(cx, "the shell", |cx| !lines(cx).is_empty());
        server.tell(Control::Output(format!("{old}{PROMPT}")));
        wait_until(cx, "the output", |cx| lines(cx).len() > 80);

        let clears = server.count("terminal.clear");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("terminal-clear-btn", cx);
        })
        .expect("the window is open");
        assert_eq!(lines(cx), prompt, "{view}: at once");
        wait_until(cx, "the form feed", |_| {
            let last = server
                .requests()
                .iter()
                .rfind(|(_, tag, _)| tag == "terminal.write");
            last.is_some_and(|(.., sent)| sent["data"] == "\x0c")
        });
        wait_until(cx, "the clear", |_| {
            server.count("terminal.clear") == clears + 1
        });
        let (_, _, rows) = drawn(cx, &terminal);
        for height in [500.0, 900.0, 1200.0, 900.0] {
            resize(cx, height);
            assert_eq!(lines(cx), prompt, "{view}: {height}px high");
        }
        assert_eq!(drawn(cx, &terminal).2, rows);

        for thread in ["thread-other", "thread-a"] {
            cx.update(|cx| app.update(cx, |app, cx| app.select_thread(thread, cx)));
            render_frames(cx, window);
        }
        assert_eq!(lines(cx), prompt, "{view}: after a thread switch");

        let attaches = server.count("terminal.attach");
        server.tell(Control::Drop);
        wait_until(cx, "the attach", |cx| {
            server.count("terminal.attach") > attaches && !reconnecting(cx, &terminal)
        });
        assert_eq!(lines(cx), prompt, "{view}: attached again");

        // Clear while the connection is away reaches the server with the next attach.
        server.tell(Control::Output(format!("{old}{PROMPT}")));
        wait_until(cx, "the output", |cx| lines(cx).len() > 80);
        server.tell(Control::Drop);
        wait_until(cx, "the drop", |cx| reconnecting(cx, &terminal));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("terminal-clear-btn", cx);
        })
        .expect("the window is open");
        wait_until(cx, "the late clear", |cx| {
            server.count("terminal.clear") >= clears + 2 && lines(cx) == prompt
        });
        resize(cx, 500.0);
        resize(cx, 900.0);
        assert_eq!(lines(cx), prompt, "{view}: cleared while away");
        assert_eq!(
            server.count("terminal.close"),
            0,
            "the shell never restarts"
        );
    }
}

/// Clear pressed while the connection is away. The next attach still brings what the server
/// remembers from before it, and none of that shows, however long the server takes, also when
/// another connection takes over first.
#[gpui_kit::test]
fn an_old_snapshot_never_shows_what_was_cleared(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    let thread = || target(Some("studio"), "thread-a", "/srv/a", true);
    show(cx, &panel, thread(), Some(server.connection.clone()));
    let window = show_in_window(cx, &panel);
    let lines = |cx: &mut TestAppContext| cx.read(|cx| panel.read(cx).lines_for_test());
    wait_until(cx, "the shell", |cx| lines(cx) == ["agent$"]);
    let old: String = (1..=80).map(|n| format!("old-{n}\r\n")).collect();
    server.type_ahead("echo half");
    let prompt = ["agent$ echo half"];
    server.tell(Control::Output(format!("{old}{PROMPT}echo half")));
    wait_until(cx, "the output", |cx| lines(cx).len() > 80);

    server.hold_clears();
    server.tell(Control::Drop);
    wait_until(cx, "the drop", |cx| reconnecting(cx, &panel));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("terminal-clear-btn", cx);
    })
    .expect("the window is open");
    assert_eq!(lines(cx), prompt);

    // The server listens again, but keeps the clear waiting behind the old snapshot.
    let mut asked = 0;
    let mut _events = None;
    for renewed in [false, true] {
        if renewed {
            let (connection, events) = server.connect_again();
            _events = Some(events);
            show(cx, &panel, thread(), Some(connection));
            wait_until(cx, "the renewed link", |cx| {
                assert_eq!(cleared_lines(&lines(cx)), Vec::<String>::new());
                server.count("terminal.attach") == 3
            });
        }
        wait_until(cx, "the clear", |cx| {
            assert_eq!(cleared_lines(&lines(cx)), Vec::<String>::new());
            server.count("terminal.clear") == asked + 1
        });
        asked += 1;
        assert!(!reconnecting(cx, &panel), "the old snapshot has arrived");
        for height in [200.0, 700.0, 400.0] {
            cx.simulate_window_resize(window, size(px(640.0), px(height)));
            render_frames(cx, window);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(lines(cx), prompt, "renewed: {renewed}, {height}px high");
        }
    }

    server.release_clears();
    wait_until(cx, "the form feed", |_| server.count("terminal.write") == 1);
    server.tell(Control::Output(format!("\r\nnew\r\n{PROMPT}")));
    let expected = ["agent$ echo half", "new", "agent$"];
    wait_until(cx, "new output", |cx| lines(cx) == expected);
    let attaches = server.count("terminal.attach");
    server.tell(Control::Drop);
    wait_until(cx, "another attach", |cx| {
        assert_eq!(cleared_lines(&lines(cx)), Vec::<String>::new());
        server.count("terminal.attach") > attaches && !reconnecting(cx, &panel)
    });
    assert_eq!(lines(cx), expected, "the replay is whole and clear");
    assert_eq!(server.count("terminal.clear"), asked);
    assert_eq!(
        server.count("terminal.close"),
        0,
        "the shell never restarts"
    );
}

/// A panel on `thread-a` of `server` that shows 80 old lines and the prompt, in a window.
fn panel_with_old_lines(
    cx: &mut TestAppContext,
    server: &ScriptedServer,
) -> (AnyWindowHandle, Entity<TerminalPanel>) {
    let panel = new_panel(cx);
    let thread = target(Some("studio"), "thread-a", "/srv/a", true);
    show(cx, &panel, thread, Some(server.connection.clone()));
    let window = show_in_window(cx, &panel);
    wait_until(cx, "the shell", |cx| first_row(cx, &panel) == "agent$");
    let old: String = (1..=80).map(|n| format!("old-{n}\r\n")).collect();
    server.tell(Control::Output(format!("{old}{PROMPT}")));
    wait_until(cx, "the output", |cx| terminal_lines(cx, &panel).len() > 80);
    (window, panel)
}

fn terminal_lines(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> Vec<String> {
    cx.read(|cx| panel.read(cx).lines_for_test())
}

fn press_clear(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("terminal-clear-btn", cx);
    })
    .expect("the window is open");
}

/// A burst after Clear makes the server drop `cleared` for a new snapshot on the same stream. Its
/// lines are new and stay, whether it arrives before or after Clear's answer.
#[gpui_kit::test]
fn a_burst_right_after_clear_keeps_its_lines(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    for snapshot_first in [false, true] {
        let mut server = ScriptedServer::start();
        let (window, panel) = panel_with_old_lines(cx, &server);
        let new: String = (1..=60).map(|n| format!("new-{n}\r\n")).collect();
        *server.script.overflow.lock().expect("overflow") =
            Some((format!("{new}{PROMPT}"), snapshot_first));
        press_clear(cx, window);
        let mut expected: Vec<String> = (1..=60).map(|n| format!("new-{n}")).collect();
        expected.push("agent$".to_owned());
        wait_until(cx, "the new lines", |cx| {
            let lines = terminal_lines(cx, &panel);
            assert_eq!(cleared_lines(&lines), Vec::<String>::new());
            lines.starts_with(&expected)
        });
        wait_until(cx, "the form feed", |_| server.count("terminal.write") == 1);
        for height in [200.0, 700.0, 400.0] {
            cx.simulate_window_resize(window, size(px(640.0), px(height)));
            render_frames(cx, window);
            let lines = terminal_lines(cx, &panel);
            assert!(lines.starts_with(&expected), "{height}px high: {lines:?}");
        }
        // Typing goes on, and the shell is the same.
        type_into(cx, &panel, "x");
        wait_until(cx, "a key", |_| server.count("terminal.write") == 2);
        assert_eq!(server.count("terminal.clear"), 1);
        assert_eq!(server.count("terminal.close"), 0);
    }
}

/// While the server has a Clear in hand, a snapshot of what it still remembers does not show, on
/// the stream there is or after a drop. Output nobody saw does not either.
#[gpui_kit::test]
fn a_clear_on_its_way_hides_what_the_server_remembers(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let (window, panel) = panel_with_old_lines(cx, &server);
    let no_old_lines = |cx: &mut TestAppContext| {
        assert_eq!(
            cleared_lines(&terminal_lines(cx, &panel)),
            Vec::<String>::new()
        );
    };
    server.hold_clears();
    press_clear(cx, window);
    wait_until(cx, "the clear", |_| server.count("terminal.clear") == 1);
    server.tell(Control::Resync);
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(20));
        cx.run_until_parked();
        no_old_lines(cx);
    }
    // The connection goes, and the shell prints on, without a line feed at the end.
    server.tell(Control::Drop);
    wait_until(cx, "the drop", |cx| {
        no_old_lines(cx);
        reconnecting(cx, &panel)
    });
    server.print_unseen("make\r\nold-81\r\nold-82 is unfin");
    type_into(cx, &panel, "lost");
    wait_until(cx, "the clear again", |cx| {
        no_old_lines(cx);
        server.count("terminal.clear") == 2
    });
    for height in [200.0, 700.0, 400.0] {
        cx.simulate_window_resize(window, size(px(640.0), px(height)));
        render_frames(cx, window);
        no_old_lines(cx);
    }
    server.release_clears();
    wait_until(cx, "the prompt", |cx| {
        no_old_lines(cx);
        terminal_lines(cx, &panel) == ["agent$"]
    });
    assert_eq!(server.count("terminal.close"), 0);
    let mut writes = server.requests().iter().filter(|r| r.1 == "terminal.write");
    assert!(
        writes.all(|(.., sent)| sent["data"] == "\x0c"),
        "keys typed while it was away are not sent later"
    );
}

/// The connection goes between Clear and its form feed. Only the form feed goes out again: what
/// was printed meanwhile stays.
#[gpui_kit::test]
fn a_lost_form_feed_takes_no_new_output(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let (window, panel) = panel_with_old_lines(cx, &server);
    let once = std::sync::atomic::Ordering::SeqCst;
    server.script.drops_form_feed.store(true, once);
    press_clear(cx, window);
    wait_until(cx, "the form feed", |_| server.count("terminal.write") == 1);
    server.print_unseen("new-1\r\nnew-2\r\n");
    wait_until(cx, "the form feed again", |_| {
        server.count("terminal.write") == 2
    });
    wait_until(cx, "the prompt", |cx| {
        let lines = terminal_lines(cx, &panel);
        assert_eq!(cleared_lines(&lines), Vec::<String>::new());
        lines == ["new-1", "new-2", "agent$"]
    });
    assert_eq!(server.count("terminal.clear"), 1);
}

#[gpui_kit::test]
fn a_renewed_link_brings_the_prompt_back_once(cx: &mut TestAppContext) {
    assert_the_prompt_comes_back_once(cx, true);
}

#[gpui_kit::test]
fn a_link_that_returns_brings_the_prompt_back_once(cx: &mut TestAppContext) {
    assert_the_prompt_comes_back_once(cx, false);
}

/// The link goes between Clear and its form feed. The same link, or a new one in its place
/// (`renewed`), brings the prompt back with what is typed on it, once, whatever was printed
/// meanwhile, and clears nothing again.
fn assert_the_prompt_comes_back_once(cx: &mut TestAppContext, renewed: bool) {
    struct Case {
        /// What stands before the prompt on its row.
        beside: &'static str,
        input: &'static str,
        /// How often Left is pressed after it.
        left: usize,
        /// The form feed reached the shell, and only its answer was lost.
        reached: bool,
        /// Printed while the link is away.
        unseen: &'static str,
        expected: &'static [&'static str],
    }
    let prompt = |unseen, expected| Case {
        beside: "",
        input: "echo half",
        left: 0,
        reached: false,
        unseen,
        expected,
    };
    let cases = [
        prompt("", &["agent$ echo half"]),
        prompt(
            "new-1\r\nnew-2\r\n",
            &["new-1", "new-2", "agent$ echo half"],
        ),
        // A program in the background clears the screen itself. That is not the shell's answer.
        prompt(
            "new-1\r\n\x1b[H\x1b[2Jnew-2\r\n",
            &["new-1", "new-2", "agent$ echo half"],
        ),
        prompt("\x1b[H\x1b[2J", &["agent$ echo half"]),
        prompt(
            "\x1b[2J\x1b[H$HOME is half\r\n",
            &["$HOME is half", "agent$ echo half"],
        ),
        Case {
            input: "",
            ..prompt("\x1b[H\x1b[2J$HOME\r\n", &["$HOME", "agent$"])
        },
        // The cursor stands before the last letter. The form feed was lost.
        Case {
            left: 1,
            ..prompt(
                "new-1\r\n\x1b[H\x1b[2Jnew-2\r\n",
                &["new-1", "new-2", "agent$ echo half"],
            )
        },
        // It arrived.
        Case {
            left: 1,
            reached: true,
            ..prompt("", &["agent$ echo half"])
        },
        Case {
            left: 4,
            reached: true,
            beside: "unfinished old-",
            ..prompt("", &["agent$ echo half"])
        },
        Case {
            left: 1,
            reached: true,
            beside: "unfinished ",
            ..prompt("", &["agent$ echo half"])
        },
        Case {
            left: 1,
            reached: true,
            ..prompt("\r\nnew-1\r\n", &["agent$ echo half", "new-1"])
        },
        // The shell did answer, alone or with more after it. Its prompt is there.
        Case {
            reached: true,
            ..prompt("", &["agent$ echo half"])
        },
        Case {
            reached: true,
            ..prompt("\r\nnew-1\r\n", &["agent$ echo half", "new-1"])
        },
        Case {
            reached: true,
            beside: "unfinished old-",
            ..prompt("", &["agent$ echo half"])
        },
        Case {
            reached: true,
            beside: "unfinished old-",
            input: "",
            ..prompt("", &["agent$"])
        },
    ];
    cx.executor().allow_parking();
    let once = std::sync::atomic::Ordering::SeqCst;
    for case in &cases {
        let name = format!(
            "renewed: {renewed}, reached: {}, {:?} beside {:?}, {} left, unseen {:?}",
            case.reached, case.input, case.beside, case.left, case.unseen
        );
        let mut server = ScriptedServer::start();
        let (window, panel) = panel_with_old_lines(cx, &server);
        server.edit_ahead(case.input, case.left);
        let row = format!("{}{PROMPT}{}", case.beside, case.input);
        server.tell(Control::Output(format!("\r\n{}{PROMPT}", case.beside)));
        type_into(cx, &panel, case.input);
        server.tell(Control::Output(case.input.to_owned()));
        wait_until(cx, "typing", |cx| {
            terminal_lines(cx, &panel).last().map(String::as_str) == Some(row.trim_end())
        });
        // Real arrow keys, which the shell echoes as cursor motion.
        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.focus(window, cx));
        })
        .expect("the window is open");
        for _ in 0..case.left {
            press(cx, window, "left");
            server.tell(Control::Output("\x08".to_owned()));
        }
        let edit = PROMPT.len() + case.input.len() - case.left;
        let cursor = |cx: &mut TestAppContext| {
            cx.read(|cx| panel.read(cx).cursor_for_test())
                .expect("a cursor")
        };
        wait_until(cx, "the cursor", |cx| {
            cursor(cx).1 == case.beside.len() + edit
        });
        let typed = usize::from(!case.input.is_empty()) + case.left;
        wait_until(cx, "the keys", |_| server.count("terminal.write") == typed);
        if case.reached {
            server.script.drops_form_feed_answer.store(true, once);
        } else {
            server.script.drops_form_feed.store(true, once);
        }
        press_clear(cx, window);
        wait_until(cx, "the form feed", |_| {
            server.count("terminal.write") == typed + 1
        });
        if renewed {
            // The old link stays away for good.
            RT.block_on(server.connection.pause())
                .expect("the connection stops");
        }
        while case.reached && !server.remembers("\x1b[2J") {
            std::thread::sleep(Duration::from_millis(5));
        }
        server.print_unseen(case.unseen);
        let mut _events = None;
        if renewed {
            wait_until(cx, "the drop", |cx| {
                assert_no_cleared_line(&terminal_lines(cx, &panel), &name);
                reconnecting(cx, &panel)
            });
            let (connection, events) = server.connect_again();
            _events = Some(events);
            let thread = target(Some("studio"), "thread-a", "/srv/a", true);
            show(cx, &panel, thread, Some(connection));
        }
        let settled = settle_on(case.expected, |tries| {
            if tries > 0 {
                cx.executor().advance_clock(Duration::from_millis(300));
                std::thread::sleep(Duration::from_millis(10));
            }
            cx.run_until_parked();
            let attached = server.count("terminal.attach") == 2;
            (terminal_lines(cx, &panel), attached)
        });
        assert_eq!(settled, Ok(()), "{name}");
        let at_the_edit = |cx: &mut TestAppContext, what: &str| {
            if case
                .expected
                .last()
                .is_some_and(|row| row.starts_with(PROMPT.trim_end()))
            {
                assert_eq!(cursor(cx).1, edit, "{name}, {what}");
            }
        };
        at_the_edit(cx, "back");
        // Nothing follows, and a replay shows the same.
        for replay in [false, true] {
            if replay {
                let attaches = server.count("terminal.attach");
                server.tell(Control::Drop);
                wait_until(cx, "another attach", |cx| {
                    server.count("terminal.attach") > attaches && !reconnecting(cx, &panel)
                });
            }
            for height in [200.0, 700.0, 400.0] {
                cx.simulate_window_resize(window, size(px(640.0), px(height)));
                render_frames(cx, window);
                std::thread::sleep(Duration::from_millis(15));
                cx.run_until_parked();
                let lines = terminal_lines(cx, &panel);
                assert_eq!(lines, case.expected, "{name}, replay: {replay}, {height}px");
                at_the_edit(cx, &format!("replay: {replay}, {height}px"));
            }
        }
        let feeds = if case.reached { 1 } else { 2 };
        assert_eq!(server.count("terminal.write"), typed + feeds, "{name}");
        assert_eq!(server.count("terminal.clear"), 1, "{name}");
        assert_eq!(server.count("terminal.close"), 0, "{name}");
    }
}

/// Takes samples of the terminal's lines, each with whether it is there again, until they are
/// `expected`. One cleared line in any of them fails, whatever follows.
fn settle_on(
    expected: &[&str],
    mut sample: impl FnMut(usize) -> (Vec<String>, bool),
) -> Result<(), String> {
    let mut last = Vec::new();
    for tries in 0..200 {
        let (lines, attached) = sample(tries);
        let cleared = cleared_lines(&lines);
        if !cleared.is_empty() {
            return Err(format!("sample {tries} shows {cleared:?}"));
        }
        if attached && lines == expected {
            return Ok(());
        }
        last = lines;
    }
    Err(format!("it stays at {last:?}"))
}

fn assert_no_cleared_line(lines: &[String], case: &str) {
    assert_eq!(cleared_lines(lines), Vec::<String>::new(), "{case}");
}

#[test]
fn a_cleared_line_in_a_single_sample_fails() {
    let good = || vec!["new-1".to_owned(), "agent$".to_owned()];
    let expected = ["new-1", "agent$"];
    let run = |samples: Vec<Vec<String>>| {
        let mut samples = samples.into_iter().chain(std::iter::repeat_with(good));
        settle_on(&expected, |_| (samples.next().expect("a sample"), true))
    };
    assert_eq!(run(vec![vec![], vec!["agent$".to_owned()]]), Ok(()));
    let mut transient = good();
    transient.insert(0, "old-1".to_owned());
    assert_eq!(
        run(vec![vec![], transient]),
        Err("sample 1 shows [\"old-1\"]".to_owned())
    );
}

/// The lines among `lines` that a Clear took: they are numbered.
fn cleared_lines(lines: &[String]) -> Vec<String> {
    let old = lines.iter().filter(|line| {
        line.split("old-")
            .skip(1)
            .any(|after| after.starts_with(|c: char| c.is_ascii_digit()))
    });
    old.cloned().collect()
}

/// The terminal under the thread and the one in the right panel are one view of one shell. Every
/// size it gets, by its height, its place, its window or its font, is the grid the pointer finds
/// and the size the shell has.
#[gpui_kit::test]
fn the_terminal_under_the_thread_is_the_right_panels_own(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let (window, app, terminal) = mount_on_server(cx, &server);
    press(cx, window, "cmd-j");
    assert!(cx.read(|cx| app.read(cx).right_panel_state_for_test().1));
    wait_until(cx, "the shell", |cx| first_row(cx, &terminal) == "agent$");
    // What the 1px line over the terminal leaves of the thread's painted card.
    let under_the_line = |cx: &mut TestAppContext| {
        let card = painted_last_card(cx, window);
        let line = bounds_of(cx, window, "terminal-drawer").top() + px(1.0);
        Bounds::from_corners(point(card.left(), line), card.bottom_right())
    };
    let height = |cx: &mut TestAppContext| bounds_of(cx, window, "terminal-drawer").size.height;
    render_frames(cx, window);
    assert_eq!(height(cx), px(280.0));
    let frame = under_the_line(cx);
    assert_grid_under_actions(cx, window, &terminal, &server, frame, "as it opens");

    // The handle shows itself by the pointer's shape alone.
    let handle = bounds_of(cx, window, "terminal-drawer-resize").center();
    let quads = |cx: &mut TestAppContext, at: Point<Pixels>| {
        cx.update_window(window, |_, window, cx| {
            window.pointer_move(at, None, cx);
            window.render_frame(cx);
            window.painted_quads().len()
        })
        .expect("the window is open")
    };
    assert_eq!(quads(cx, frame.center()), quads(cx, handle));

    for (to, limit) in [(2_000.0, 180.0), (-2_000.0, 675.0)] {
        let from = bounds_of(cx, window, "terminal-drawer-resize").center();
        let to = point(from.x, from.y + px(to));
        cx.update_window(window, |_, window, cx| {
            window.pointer_move(from, None, cx);
            window.pointer_down(from, MouseButton::Left, cx);
            window.render_frame(cx);
            window.pointer_move(to, Some(MouseButton::Left), cx);
        })
        .expect("the window is open");
        release(cx, window, to);
        render_frames(cx, window);
        assert_eq!(height(cx), px(limit));
        let frame = under_the_line(cx);
        let at = format!("{limit}px high");
        assert_grid_under_actions(cx, window, &terminal, &server, frame, &at);
        wait_for_size(cx, &terminal, &mut server);
    }

    // Closed and opened again it has its height and its screen.
    let screen = first_row(cx, &terminal);
    press(cx, window, "cmd-j");
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("terminal-drawer").is_none());
    })
    .expect("the window is open");
    press(cx, window, "cmd-j");
    render_frames(cx, window);
    assert_eq!(height(cx), px(675.0));
    assert_eq!(first_row(cx, &terminal), screen);

    // The right panel takes the same view over.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(conn_state::RightPanelTab::Terminal, cx)
        })
    });
    render_frames(cx, window);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("terminal-drawer").is_none());
    })
    .expect("the window is open");
    // The taller grid shows scrollback above it, so the screen's mark is somewhere further down.
    press(cx, window, "cmd-a");
    let all = cx.read(|cx| terminal.read(cx).selection_for_test());
    let all = all.expect("the terminal has the keyboard");
    assert!(all.contains("A 675px high"), "{all:?}");
    let frame = painted_last_card(cx, window);
    assert_grid_under_actions(cx, window, &terminal, &server, frame, "at the right");
    wait_for_size(cx, &terminal, &mut server);

    // A card of 741px holds 9px, 40 rows of 18px and 12px: its edge costs no row.
    cx.simulate_window_resize(window, size(px(1_200.0), px(44.0 + 741.0 + 4.0)));
    render_frames(cx, window);
    let frame = painted_last_card(cx, window);
    assert_eq!(frame.size.height, px(741.0));
    let (cell, _, rows) = drawn(cx, &terminal);
    assert_eq!((cell.size.height, rows), (px(18.0), 40));
    let end = cell.top() + cell.size.height * f32::from(rows);
    assert_eq!(frame.bottom() - end, px(12.0));
    assert_grid_under_actions(cx, window, &terminal, &server, frame, "741px high");
    wait_for_size(cx, &terminal, &mut server);
    assert_eq!(heard_size(&mut server).map(|(_, rows)| rows), Some(40));

    // A smaller window, then a larger font.
    cx.simulate_window_resize(window, size(px(1_000.0), px(620.0)));
    render_frames(cx, window);
    let frame = painted_last_card(cx, window);
    assert_grid_under_actions(cx, window, &terminal, &server, frame, "small");
    let (cell, ..) = drawn(cx, &terminal);
    cx.update(|cx| {
        crate::panels::terminal::settings::update(cx, |settings| settings.font_size = 17.0);
    });
    render_frames(cx, window);
    assert!(drawn(cx, &terminal).0.size.height > cell.size.height);
    assert_grid_under_actions(cx, window, &terminal, &server, frame, "large");
    wait_for_size(cx, &terminal, &mut server);

    assert_eq!(server.count("terminal.attach"), 1, "nothing is replayed");
    assert_eq!(server.count("terminal.close"), 0);
    assert_eq!(sessions(cx, &terminal).len(), 1, "one shell");
}

#[gpui_kit::test]
fn a_dropped_connection_reattaches_the_same_terminal_and_never_restarts_it(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    let window = show_in_window(cx, &panel);
    show(
        cx,
        &panel,
        target(Some("agent"), "thread-a", "/srv/a", true),
        Some(server.connection.clone()),
    );
    wait_until(cx, "the first snapshot", |cx| {
        first_row(cx, &panel) == "agent$"
    });

    render_frames(cx, window);
    wait_for_size(cx, &panel, &mut server);
    let (cell, cols, rows) = drawn(cx, &panel);
    let note = |cx: &mut TestAppContext| {
        render_frames(cx, window);
        cx.update_window(window, |_, window, _| {
            let note = window.try_find("terminal-note")?;
            Some((note.label()?.to_owned(), note.bounds()))
        })
        .expect("the window is open")
    };
    assert_eq!(note(cx), None, "nothing to say while the shell runs");

    // Typing reaches the shell while the connection is up.
    type_into(cx, &panel, "ls");
    wait_until(cx, "the first write", |_| {
        server.count("terminal.write") == 1
    });
    server.tell(Control::Output("ls".to_owned()));
    wait_until(cx, "the echo", |cx| first_row(cx, &panel) == "agent$ ls");

    // The WebSocket drops (sleep, a network blip, a server restart) and comes back by itself.
    server.tell(Control::Drop);
    wait_until(cx, "the panel to notice the drop", |cx| {
        reconnecting(cx, &panel)
    });
    assert_eq!(
        first_row(cx, &panel),
        "agent$ ls",
        "the screen stays while it reconnects"
    );

    let (text, under) = note(cx).expect("the panel says so");
    assert_eq!(
        text,
        "Reconnecting to agent… Typing is paused until the terminal is back."
    );
    let (kept, _, fewer) = drawn(cx, &panel);
    assert_eq!(kept, cell, "the first row stays under the actions");
    assert!(
        kept.top() + kept.size.height * f32::from(fewer) + px(12.0) <= under.top(),
        "whole rows stay clear of the note"
    );

    // Typing while disconnected is blocked, not queued: it never reaches the shell later.
    type_into(cx, &panel, "rm -rf nothing\r");

    wait_until(cx, "the second attach", |_| {
        server.count("terminal.attach") == 2
    });
    wait_until(cx, "the panel to be back", |cx| !reconnecting(cx, &panel));
    assert_eq!(
        server.sockets_heard(),
        2,
        "the second attach came on the new socket"
    );
    let attaches: Vec<Value> = server
        .requests()
        .iter()
        .filter(|(_, tag, _)| tag == "terminal.attach")
        .map(|(_, _, payload)| payload.clone())
        .collect();
    assert_eq!(attaches[0]["threadId"], attaches[1]["threadId"]);
    assert_eq!(attaches[1]["threadId"], "thread-a");
    assert_eq!(attaches[0]["terminalId"], "term-1");
    assert_eq!(
        attaches[1]["terminalId"], "term-1",
        "the same terminal id, so the server's shell and history stay"
    );

    // The server's replay replaces the screen: the scrollback is neither lost nor doubled.
    wait_until(cx, "the replay", |cx| first_row(cx, &panel) == "agent$ ls");

    assert_eq!(note(cx), None);
    assert_eq!(drawn(cx, &panel), (cell, cols, rows), "the size is back");
    wait_for_size(cx, &panel, &mut server);

    // Output after the reconnect arrives, and typing works again.
    server.tell(Control::Output("x".to_owned()));
    wait_until(cx, "output after the reconnect", |cx| {
        first_row(cx, &panel) == "agent$ lsx"
    });
    type_into(cx, &panel, "q");
    wait_until(cx, "a write after the reconnect", |_| {
        server.count("terminal.write") == 2
    });

    assert_eq!(
        server.count("terminal.close"),
        0,
        "reconnecting never closes the shell"
    );
    let writes: Vec<String> = server
        .requests()
        .iter()
        .filter(|(_, tag, _)| tag == "terminal.write")
        .map(|(_, _, payload)| payload["data"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        writes,
        ["ls", "q"],
        "input typed while disconnected was dropped, not replayed"
    );
    assert!(
        !cx.read(|cx| panel.read(cx).exited_for_test()),
        "the terminal did not end"
    );
}

/// A Terminal tab another Mac opened joins the shell that runs. Once the server has none it says
/// so and starts nothing, until the user asks for one here.
#[gpui_kit::test]
fn a_terminal_another_mac_opened_is_joined_and_never_started(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    let joined = |start| TerminalTarget {
        start,
        ..target(Some("agent"), "thread-a", "/srv/a", true)
    };
    show(
        cx,
        &panel,
        joined(TerminalStart::Join),
        Some(server.connection.clone()),
    );
    wait_until(cx, "the running shell", |cx| {
        first_row(cx, &panel) == "agent$"
    });

    server.tell(Control::Restart);
    wait_until(cx, "the refusal", |cx| failure(cx, &panel).is_some());
    let heard = server.requests();
    assert!(
        heard
            .iter()
            .all(|(_, tag, payload)| tag == "terminal.attach" && payload.get("cwd").is_none()),
        "nothing starts, writes to or closes a shell: {heard:?}"
    );

    // A tab that names another terminal asks the server for nothing at all.
    let attaches = server.count("terminal.attach");
    let mut elsewhere = joined(TerminalStart::Never);
    elsewhere.key.thread = Some("thread-b".to_owned());
    show(cx, &panel, elsewhere, Some(server.connection.clone()));
    assert!(failure(cx, &panel).is_some());
    assert_eq!(server.count("terminal.attach"), attaches);

    show(
        cx,
        &panel,
        joined(TerminalStart::Join),
        Some(server.connection.clone()),
    );
    restart(cx, &panel);
    wait_until(cx, "the shell the user asked for", |cx| {
        first_row(cx, &panel) == "agent$"
    });
    assert_eq!(server.count("terminal.close"), 0, "there was none to end");

    // Opening the terminal here after such a refusal starts it too.
    let mut opened = joined(TerminalStart::Asked(1));
    opened.key.thread = Some("thread-b".to_owned());
    show(cx, &panel, opened, Some(server.connection.clone()));
    assert_eq!(failure(cx, &panel), None);
}

/// One request starts one shell. When the server loses it, neither the reconnect, nor a new
/// connection, nor drawing the terminal again starts another: the user asks for the next one.
#[gpui_kit::test]
fn a_reconnect_starts_no_shell_the_user_did_not_ask_for(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    let asked = |request| TerminalTarget {
        start: TerminalStart::Asked(request),
        ..target(Some("agent"), "thread-a", "/srv/a", true)
    };
    let folders = |server: &mut ScriptedServer| {
        let heard = server.requests().iter();
        let attaches = heard.filter(|(_, tag, _)| tag == "terminal.attach");
        attaches
            .filter(|(_, _, payload)| payload.get("cwd").is_some())
            .count()
    };
    show(cx, &panel, asked(1), Some(server.connection.clone()));
    wait_until(cx, "the shell", |cx| first_row(cx, &panel) == "agent$");
    assert_eq!(folders(&mut server), 1);

    server.tell(Control::Restart);
    wait_until(cx, "the loss", |cx| failure(cx, &panel).is_some());
    for _ in 0..20 {
        show(cx, &panel, asked(1), Some(server.connection.clone()));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
    }
    assert_eq!(folders(&mut server), 1, "nobody asked again");

    // The same terminal over a renewed connection, from another server that has none either.
    let mut renewed = ScriptedServer::start();
    renewed.tell(Control::Restart);
    show(cx, &panel, asked(1), Some(renewed.connection.clone()));
    wait_until(cx, "the refusal", |cx| failure(cx, &panel).is_some());
    assert_eq!(folders(&mut renewed), 0);

    show(cx, &panel, asked(2), Some(renewed.connection.clone()));
    wait_until(cx, "the shell asked for", |cx| {
        first_row(cx, &panel) == "agent$"
    });
    assert_eq!(folders(&mut renewed), 1);
}

#[gpui_kit::test]
fn a_shell_that_exits_is_not_attached_again(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    show(
        cx,
        &panel,
        target(Some("agent"), "thread-a", "/srv/a", true),
        Some(server.connection.clone()),
    );
    wait_until(cx, "the first snapshot", |cx| {
        first_row(cx, &panel) == "agent$"
    });

    server.tell(Control::Exit);
    wait_until(cx, "the exit", |cx| {
        cx.read(|cx| panel.read(cx).exited_for_test())
    });
    for _ in 0..40 {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        server.count("terminal.attach"),
        1,
        "an ended shell is not attached again"
    );
    assert!(!reconnecting(cx, &panel));
}

#[gpui_kit::test]
fn a_local_shell_ignores_a_dropped_connection(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    let folder = std::env::temp_dir().to_string_lossy().into_owned();
    show(
        cx,
        &panel,
        target(None, "thread-local", &folder, false),
        Some(server.connection.clone()),
    );

    // Drop the primary connection and let it come back: a local PTY does not care.
    server.tell(Control::Drop);
    let before = cx.read(|cx| sessions_len(&panel, cx));
    for _ in 0..40 {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(before, 1);
    let kinds: Vec<&str> = sessions(cx, &panel).iter().map(|(_, kind)| *kind).collect();
    assert_eq!(kinds, ["local"]);
    assert!(!reconnecting(cx, &panel));
    assert!(!cx.read(|cx| panel.read(cx).exited_for_test()));
    assert!(
        server.requests().is_empty(),
        "a local shell sends no terminal request, before or after the drop"
    );
}

fn sessions_len(panel: &Entity<TerminalPanel>, cx: &gpui_kit::App) -> usize {
    panel.read(cx).sessions_for_test().len()
}

#[gpui_kit::test]
fn a_linked_thread_opens_its_terminal_through_its_own_connection(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (agent, agent_requests, _agent_events) = terminal_server();
    let (primary, primary_requests, _primary_events) = terminal_server();
    let panel = new_panel(cx);

    show(
        cx,
        &panel,
        target(Some("agent"), "thread-a", "/srv/agent/worktree", true),
        Some(agent),
    );

    let (tag, payload) = next_request(cx, &agent_requests).expect("the agent heard the attach");
    assert_eq!(tag, "terminal.attach");
    assert_eq!(payload["threadId"], "thread-a");
    assert_eq!(payload["terminalId"], "term-1");
    assert_eq!(payload["cwd"], "/srv/agent/worktree");
    assert!(
        next_request(cx, &primary_requests).is_none(),
        "the primary server never hears of a thread that lives on the agent"
    );
    assert_eq!(
        sessions(cx, &panel)
            .iter()
            .map(|(_, backend)| *backend)
            .collect::<Vec<_>>(),
        ["remote"],
        "no local shell starts for it"
    );
    assert_eq!(
        cx.read(|cx| panel.read(cx).machine_label().map(str::to_owned)),
        Some("agent".to_owned())
    );
    drop(primary);
}

#[gpui_kit::test]
fn a_remote_thread_waits_for_its_connection_instead_of_opening_on_this_mac(
    cx: &mut TestAppContext,
) {
    let panel = new_panel(cx);
    show(
        cx,
        &panel,
        target(Some("agent"), "thread-a", "/srv/agent/worktree", true),
        None,
    );
    assert!(sessions(cx, &panel).is_empty());
    assert!(cx.read(|cx| panel.read(cx).waiting_for_connection_for_test()));
}

/// Opens the app as a launch with Orbit sync on and no saved session (`Launch::DemoUntilOrbit`,
/// as after a first run or a rejected bearer), restoring `session`. The demo fixture shows, but
/// Orbit may still connect a Node, so it is not the offline demo.
fn mount_with_orbit_sync(
    cx: &mut TestAppContext,
    session: crate::session_state::SessionState,
) -> (gpui_kit::AnyWindowHandle, Entity<crate::app::ConnMacApp>) {
    crate::live::ORBIT_SYNC_AT_LAUNCH_FOR_TEST.set(true);
    let mounted = cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
        let tokens = Tokens::derive(&theme);
        crate::theme::apply_kit_theme(&tokens, cx);
        crate::app::register_keybindings(cx);
        let bounds = gpui_kit::Bounds::new(
            gpui_kit::Point::default(),
            gpui_kit::size(gpui_kit::px(1440.0), gpui_kit::px(900.0)),
        );
        let options = gpui_kit::WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                crate::app::ConnMacApp::new_with_session_state_for_test(
                    theme.id, tokens, session, None, None, window, cx,
                )
            })
        })
        .expect("a headless test window opens")
    });
    crate::live::ORBIT_SYNC_AT_LAUNCH_FOR_TEST.set(false);
    mounted
}

/// With Orbit sync on and no saved session the window opens on the demo fixture with its saved
/// Terminal tab, while Orbit may still connect a Node. That fixture is not the offline demo: the
/// terminal starts no shell on this Mac and waits for a Hub-confirmed connection.
#[gpui_kit::test]
fn a_restored_terminal_waits_while_orbit_may_still_connect(cx: &mut TestAppContext) {
    let session = crate::session_state::SessionState {
        right_panel_open: true,
        right_panel_tab: Some(conn_state::RightPanelTab::Terminal),
        ..Default::default()
    };
    let (window, app) = mount_with_orbit_sync(cx, session);
    render_frames(cx, window);
    let (open, tab) = cx.read(|cx| {
        let layout = app.read(cx).layout();
        (layout.right_panel_open, layout.right_panel_tab.clone())
    });
    assert!(open, "the saved right panel is restored");
    assert_eq!(tab, conn_state::RightPanelTab::Terminal);
    let terminal = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    let shown = cx.read(|cx| terminal.read(cx).target_for_test().clone());
    assert!(shown.key.thread.is_some(), "a demo fixture thread is shown");
    assert!(shown.remote);
    assert!(
        sessions(cx, &terminal).is_empty(),
        "no local shell starts before Orbit confirms a server"
    );
    assert!(cx.read(|cx| terminal.read(cx).waiting_for_connection_for_test()));
}

/// A launch that awaits Orbit (a saved session, no server confirmed yet) with the Terminal open
/// starts no shell on this Mac: it waits. Once the confirmed server connects, here on this Mac at
/// a loopback address, the thread's terminal attaches there; after a dropped connection it
/// attaches the same terminal again and never starts another.
#[gpui_kit::test]
fn awaiting_orbit_the_terminal_waits_then_attaches_to_the_confirmed_server(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let (window, app) = mount_with_orbit_sync(cx, crate::session_state::SessionState::default());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.await_orbit_launch_for_test(cx);
            app.select_right_panel_tab(conn_state::RightPanelTab::Terminal, cx);
        })
    });
    render_frames(cx, window);
    let terminal = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    assert!(cx.read(|cx| terminal.read(cx).target_for_test().remote));
    assert!(
        sessions(cx, &terminal).is_empty(),
        "no local shell starts before Orbit confirms a server"
    );
    assert!(cx.read(|cx| terminal.read(cx).waiting_for_connection_for_test()));

    // The Hub confirms the server and the restored thread shows again with its Terminal.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            confirm_server(app, &server, cx);
            // The thread's saved panels come back with it: its Terminal tab.
            app.select_right_panel_tab(conn_state::RightPanelTab::Terminal, cx);
        })
    });
    render_frames(cx, window);
    wait_until(cx, "the attach", |_| server.count("terminal.attach") == 1);
    let attach = server
        .requests()
        .iter()
        .find(|(_, tag, _)| tag == "terminal.attach")
        .map(|(_, _, payload)| payload.clone())
        .expect("the server heard the attach");
    assert_eq!(attach["threadId"], "thread-a");
    assert_eq!(attach["cwd"], "/tmp/orbit-parity", "in the thread's folder");
    assert_eq!(
        sessions(cx, &terminal)
            .iter()
            .map(|(key, backend)| (key.thread.clone(), *backend))
            .collect::<Vec<_>>(),
        [(Some("thread-a".to_owned()), "remote")],
        "the shell runs on the server, never on this Mac"
    );
    wait_until(cx, "the first snapshot", |cx| {
        first_row(cx, &terminal) == "agent$"
    });

    // The connection drops and comes back: the same terminal attaches again.
    server.tell(Control::Drop);
    wait_until(cx, "the second attach", |_| {
        server.count("terminal.attach") == 2
    });
    wait_until(cx, "the panel to be back", |cx| {
        !reconnecting(cx, &terminal)
    });
    let attaches: Vec<Value> = server
        .requests()
        .iter()
        .filter(|(_, tag, _)| tag == "terminal.attach")
        .map(|(_, _, payload)| payload.clone())
        .collect();
    assert_eq!(attaches[1]["threadId"], "thread-a");
    assert_eq!(attaches[1]["terminalId"], attaches[0]["terminalId"]);
    assert_eq!(
        server.count("terminal.close"),
        0,
        "the shell is never closed"
    );
    assert_eq!(sessions(cx, &terminal).len(), 1);
    assert!(!cx.read(|cx| terminal.read(cx).exited_for_test()));
}

#[gpui_kit::test]
fn a_local_thread_still_opens_a_local_shell_in_its_folder(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary, primary_requests, _events) = terminal_server();
    let panel = new_panel(cx);
    let folder = std::env::temp_dir();
    show(
        cx,
        &panel,
        target(None, "thread-local", &folder.to_string_lossy(), false),
        Some(primary),
    );
    let sessions = sessions(cx, &panel);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].1, "local");
    assert!(
        next_request(cx, &primary_requests).is_none(),
        "a local shell needs no terminal RPC"
    );
}

#[gpui_kit::test]
fn switching_threads_switches_terminal_sessions(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (agent, agent_requests, _events) = terminal_server();
    let panel = new_panel(cx);
    let folder = std::env::temp_dir().to_string_lossy().into_owned();

    let remote_a = target(Some("agent"), "thread-a", "/srv/a", true);
    let remote_b = target(Some("agent"), "thread-b", "/srv/b", true);
    let local = target(None, "thread-a", &folder, false);

    show(cx, &panel, remote_a.clone(), Some(agent.clone()));
    let (_, first) = next_request(cx, &agent_requests).expect("thread A attaches");
    assert_eq!(first["threadId"], "thread-a");

    // Thread B on the same machine has its own terminal, not A's.
    show(cx, &panel, remote_b.clone(), Some(agent.clone()));
    let (_, second) = next_request(cx, &agent_requests).expect("thread B attaches");
    assert_eq!(second["threadId"], "thread-b");
    assert_eq!(second["cwd"], "/srv/b");
    assert_eq!(
        cx.read(|cx| panel.read(cx).target_for_test().key.clone()),
        remote_b.key
    );

    // A local thread with the same id as A's is another session: the environment is part of the key.
    show(cx, &panel, local.clone(), Some(agent.clone()));
    assert_eq!(
        cx.read(|cx| panel.read(cx).target_for_test().key.clone()),
        local.key
    );
    assert_eq!(sessions(cx, &panel).len(), 3);

    // Back on A: its session is still there, so nothing attaches again.
    show(cx, &panel, remote_a.clone(), Some(agent));
    assert_eq!(
        cx.read(|cx| panel.read(cx).target_for_test().key.clone()),
        remote_a.key
    );
    assert_eq!(sessions(cx, &panel).len(), 3);
    assert!(next_request(cx, &agent_requests).is_none());
}

#[gpui_kit::test]
fn the_app_points_the_terminal_at_the_threads_machine_and_folder(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell("/work/mini", "Mini diagnostics"),
                cx,
            );
            app.select_thread("thread-mini", cx);
        })
    });
    render_frames(cx, window);
    let terminal = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    let shown = cx.read(|cx| terminal.read(cx).target_for_test().clone());
    assert_eq!(shown.key.environment.as_deref(), Some("mini"));
    assert_eq!(shown.key.thread.as_deref(), Some("thread-mini"));
    assert_eq!(shown.cwd.as_deref(), Some("/work/mini"));
    assert_eq!(shown.label.as_deref(), Some("mini"));
    assert!(shown.remote);

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    let shown = cx.read(|cx| terminal.read(cx).target_for_test().clone());
    assert_eq!(shown.key.environment, None);
    assert_eq!(shown.key.thread.as_deref(), Some("thread-selected"));
    assert!(
        !shown.remote,
        "the offline demo fixture (no server at all) keeps a local shell"
    );
    assert!(
        shown.cwd.is_some(),
        "and still opens in the thread's folder"
    );
}

// ------------------------------------------------ a thread bound to its own folder

/// A fresh, canonical scratch directory (the Mac's temp folder sits behind `/var` -> `/private`),
/// removed on drop.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("temp dir resolves");
        let dir = base.join(format!("conn-bound-term-{}-{name}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn path(&self, rel: &str) -> String {
        self.0.join(rel).to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn launched_in(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> Option<String> {
    cx.read(|cx| panel.read(cx).launched_in_for_test())
        .map(|p| p.to_string_lossy().into_owned())
}

fn failure(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> Option<String> {
    cx.read(|cx| panel.read(cx).failure_for_test())
}

fn restart(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) {
    cx.update(|cx| panel.update(cx, |panel, cx| panel.restart_for_test(cx)));
}

/// Shows `target` and asserts the folder check is pending when the launch returns: it runs on
/// the background executor, not on the UI thread.
fn show_bound(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>, target: TerminalTarget) {
    let checking = cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_target(target, None, cx);
            panel.ensure_started(cx);
            panel.checking_folder_for_test()
        })
    });
    assert!(checking, "the folder check runs off the UI thread");
}

/// Runs until the shown local session started its shell or ended.
fn settle_launch(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) {
    wait_until(cx, "the folder check", |cx| {
        !cx.read(|cx| panel.read(cx).checking_folder_for_test())
    });
}

#[gpui_kit::test]
fn a_bound_local_thread_starts_its_shell_in_the_checked_folder(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let scratch = Scratch::new("valid");
    let folder = scratch.path("notes");
    std::fs::create_dir(&folder).unwrap();
    let panel = new_panel(cx);

    show_bound(
        cx,
        &panel,
        bound_target(None, "thread-bound", &folder, false),
    );
    settle_launch(cx, &panel);
    assert_eq!(launched_in(cx, &panel).as_deref(), Some(folder.as_str()));
    assert_eq!(failure(cx, &panel), None);
    assert!(!cx.read(|cx| panel.read(cx).exited_for_test()));

    // Showing the thread again keeps its running shell: no new launch, no new check.
    show(
        cx,
        &panel,
        bound_target(None, "thread-bound", &folder, false),
        None,
    );
    assert!(!cx.read(|cx| panel.read(cx).checking_folder_for_test()));
    assert_eq!(sessions(cx, &panel).len(), 1);
}

#[gpui_kit::test]
fn a_bound_local_shell_keeps_running_across_a_dropped_connection(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let scratch = Scratch::new("reconnect");
    let folder = scratch.path("notes");
    std::fs::create_dir(&folder).unwrap();
    let panel = new_panel(cx);
    let bound = bound_target(None, "thread-bound", &folder, false);
    show(cx, &panel, bound.clone(), Some(server.connection.clone()));
    settle_launch(cx, &panel);
    assert_eq!(launched_in(cx, &panel).as_deref(), Some(folder.as_str()));

    server.tell(Control::Drop);
    for _ in 0..20 {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(10));
    }
    show(cx, &panel, bound, Some(server.connection.clone()));
    assert!(
        !cx.read(|cx| panel.read(cx).checking_folder_for_test()),
        "a reconnect neither checks nor relaunches the running shell"
    );
    assert_eq!(launched_in(cx, &panel).as_deref(), Some(folder.as_str()));
    assert!(!cx.read(|cx| panel.read(cx).exited_for_test()));
    assert!(
        server.requests().is_empty(),
        "a local shell sends no terminal RPC"
    );
}

#[gpui_kit::test]
fn a_missing_bound_folder_refuses_the_shell_until_it_is_restored(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let scratch = Scratch::new("missing");
    let folder = scratch.path("notes");
    let panel = new_panel(cx);

    show_bound(
        cx,
        &panel,
        bound_target(None, "thread-bound", &folder, false),
    );
    settle_launch(cx, &panel);
    let why = failure(cx, &panel).expect("the launch is refused");
    assert!(why.contains("no longer exists"), "{why}");
    assert_eq!(
        launched_in(cx, &panel),
        None,
        "no shell started anywhere else"
    );
    assert!(cx.read(|cx| panel.read(cx).exited_for_test()));
    assert!(
        !std::path::Path::new(&folder).exists(),
        "the folder is not recreated"
    );

    // Restored at the same path: Restart checks again and starts there.
    std::fs::create_dir(&folder).unwrap();
    restart(cx, &panel);
    settle_launch(cx, &panel);
    assert_eq!(failure(cx, &panel), None);
    assert_eq!(launched_in(cx, &panel).as_deref(), Some(folder.as_str()));

    // Gone again: each new launch checks, so Restart refuses once more.
    std::fs::remove_dir_all(&folder).unwrap();
    restart(cx, &panel);
    settle_launch(cx, &panel);
    assert!(failure(cx, &panel).is_some_and(|why| why.contains("no longer exists")));
    assert_eq!(launched_in(cx, &panel), None);
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_bound_folder_retargeted_through_an_ancestor_link_is_refused(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let scratch = Scratch::new("symlink");
    let parent = scratch.path("parent");
    let folder = scratch.path("parent/notes");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::create_dir_all(scratch.path("elsewhere/notes")).unwrap();
    let panel = new_panel(cx);
    let bound = bound_target(None, "thread-bound", &folder, false);
    show_bound(cx, &panel, bound.clone());
    settle_launch(cx, &panel);
    assert_eq!(launched_in(cx, &panel).as_deref(), Some(folder.as_str()));

    // The parent is swapped for a link to another tree holding a `notes` folder.
    std::fs::remove_dir_all(&parent).unwrap();
    std::os::unix::fs::symlink(scratch.path("elsewhere"), &parent).unwrap();
    restart(cx, &panel);
    settle_launch(cx, &panel);
    let why = failure(cx, &panel).expect("refused");
    assert!(why.contains("resolves to another path"), "{why}");
    assert_eq!(launched_in(cx, &panel), None);

    // A remounted panel (the terminal restored after a relaunch) checks before its first launch.
    let remounted = new_panel(cx);
    show_bound(cx, &remounted, bound);
    settle_launch(cx, &remounted);
    assert!(failure(cx, &remounted).is_some());
    assert_eq!(launched_in(cx, &remounted), None);

    // The real folder restored in place: the remounted panel recovers on Restart.
    std::fs::remove_file(&parent).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    restart(cx, &remounted);
    settle_launch(cx, &remounted);
    assert_eq!(
        launched_in(cx, &remounted).as_deref(),
        Some(folder.as_str())
    );
}

#[gpui_kit::test]
fn an_invalid_binding_starts_no_local_shell(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let panel = new_panel(cx);
    let invalid = TerminalTarget {
        cwd: None,
        folder: TerminalFolder::Invalid,
        ..target(None, "thread-invalid", "", false)
    };
    show(cx, &panel, invalid, None);
    assert_eq!(
        failure(cx, &panel).as_deref(),
        Some(crate::panels::terminal::folder::INVALID_BINDING)
    );
    assert_eq!(launched_in(cx, &panel), None, "no $HOME or / fallback");
    assert!(cx.read(|cx| panel.read(cx).exited_for_test()));
}

#[gpui_kit::test]
fn a_remote_bound_thread_sends_its_folder_unchanged_and_reattaches(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mut server = ScriptedServer::start();
    let panel = new_panel(cx);
    // A path that does not exist on this Mac: the Mac never checks it.
    let remote_folder = "/srv/agent-only/conn-bound-notes";
    assert!(!std::path::Path::new(remote_folder).exists());
    show(
        cx,
        &panel,
        bound_target(Some("agent"), "thread-a", remote_folder, true),
        Some(server.connection.clone()),
    );
    wait_until(cx, "the first attach", |_| {
        server.count("terminal.attach") == 1
    });
    assert!(!cx.read(|cx| panel.read(cx).checking_folder_for_test()));
    assert_eq!(failure(cx, &panel), None);

    wait_until(cx, "the shell", |cx| first_row(cx, &panel) == "agent$");
    server.tell(Control::Drop);
    wait_until(cx, "the reattach", |_| server.count("terminal.attach") == 2);
    let attaches: Vec<Value> = server
        .requests()
        .iter()
        .filter(|(_, tag, _)| tag == "terminal.attach")
        .map(|(_, _, payload)| payload.clone())
        .collect();
    assert_eq!(attaches[0]["cwd"], remote_folder, "forwarded unchanged");
    // The shell is there, so the second one only joins it.
    assert_eq!(attaches[1].get("cwd"), None);
    for attach in &attaches {
        assert_eq!(attach["threadId"], "thread-a");
        assert_eq!(attach["terminalId"], "term-1");
    }
    assert_eq!(server.count("terminal.close"), 0);
    let kinds: Vec<&str> = sessions(cx, &panel).iter().map(|(_, kind)| *kind).collect();
    assert_eq!(kinds, ["remote"]);
}

#[gpui_kit::test]
fn the_app_gives_the_terminal_the_threads_folder_binding(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let terminal = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    let shown = |cx: &mut TestAppContext| cx.read(|cx| terminal.read(cx).target_for_test().clone());
    let rebind = |cx: &mut TestAppContext, folder: Option<&str>, worktree: Option<&str>| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut shell = two_project_shell();
                let mut other = make_thread_shell(super::ThreadSeedSpec {
                    id: "thread-other",
                    project_id: "proj-other",
                    title: "Other project thread",
                    status: "completed",
                    activity_run_status: None,
                    pinned_at: None,
                    settled_at: None,
                    pending_kind: None,
                });
                other.folder_path = folder.map(str::to_owned);
                other.worktree_path = worktree.map(str::to_owned);
                shell.threads.push(other);
                shell.synchronized = true;
                app.set_shell(shell, cx);
                app.select_thread("thread-other", cx);
            })
        });
        render_frames(cx, window);
    };

    // Unbound: the project root, as before.
    rebind(cx, None, None);
    let target = shown(cx);
    assert_eq!(target.folder, TerminalFolder::Unbound);
    assert_eq!(target.cwd.as_deref(), Some("/tmp/orbit-parity"));
    assert!(!target.remote);

    // Bound: the folder, never the project root.
    rebind(cx, Some("/Users/nick/notes"), None);
    let target = shown(cx);
    assert_eq!(target.folder, TerminalFolder::Bound);
    assert_eq!(target.cwd.as_deref(), Some("/Users/nick/notes"));

    // `Some("")` and a folder beside a worktree are invalid: no cwd at all.
    for (folder, worktree) in [
        (Some(""), None),
        (Some("/Users/nick/notes"), Some("/tmp/orbit-parity/wt")),
    ] {
        rebind(cx, folder, worktree);
        let target = shown(cx);
        assert_eq!(
            target.folder,
            TerminalFolder::Invalid,
            "{folder:?} {worktree:?}"
        );
        assert_eq!(target.cwd, None);
    }

    // A worktree thread without a binding keeps its worktree.
    rebind(cx, None, Some("/tmp/orbit-parity/wt"));
    let target = shown(cx);
    assert_eq!(target.folder, TerminalFolder::Unbound);
    assert_eq!(target.cwd.as_deref(), Some("/tmp/orbit-parity/wt"));
}

#[gpui_kit::test]
fn a_linked_bound_thread_forwards_its_folder_to_its_machine(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = linked_mini_shell("/work/mini", "Mini diagnostics");
            shell.threads[0].folder_path = Some("/home/agent/bound-notes".to_owned());
            app.add_linked_shell_for_test("mini", "mini", shell, cx);
            app.select_thread("thread-mini", cx);
        })
    });
    render_frames(cx, window);
    let terminal = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    let shown = cx.read(|cx| terminal.read(cx).target_for_test().clone());
    assert!(shown.remote);
    assert_eq!(shown.key.environment.as_deref(), Some("mini"));
    assert_eq!(shown.folder, TerminalFolder::Bound);
    assert_eq!(shown.cwd.as_deref(), Some("/home/agent/bound-notes"));
}

// ------------------------------------------------ sessions that go

fn key(environment: Option<&str>, thread: &str) -> SessionKey {
    SessionKey {
        environment: environment.map(str::to_owned),
        thread: Some(thread.to_owned()),
    }
}

fn session_keys(cx: &mut TestAppContext, panel: &Entity<TerminalPanel>) -> Vec<SessionKey> {
    sessions(cx, panel)
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// Deleting a thread frees its terminal session, emulator and scrollback, and only its own: the
/// same thread id on another environment and other threads keep theirs.
#[gpui_kit::test]
fn deleting_a_thread_frees_its_terminal(cx: &mut TestAppContext) {
    let (_window, app) = super::mount_app(cx);
    let panel = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.insert_session_for_test(key(None, "doomed"), false, cx);
            panel.insert_session_for_test(key(Some("mini"), "doomed"), false, cx);
            panel.insert_session_for_test(key(None, "other"), true, cx);
        });
        app.update(cx, |app, cx| app.forget_thread_terminal(None, "doomed", cx));
    });
    let left = session_keys(cx, &panel);
    assert!(!left.contains(&key(None, "doomed")), "{left:?}");
    assert!(left.contains(&key(Some("mini"), "doomed")), "{left:?}");
    assert!(left.contains(&key(None, "other")), "{left:?}");
}

/// Past the cap, the least recently shown ended sessions go. Live local shells and the session on
/// screen stay whatever the count.
#[gpui_kit::test]
fn parked_terminals_are_capped_without_ending_live_local_shells(cx: &mut TestAppContext) {
    use crate::panels::terminal::MAX_PARKED_SESSIONS;

    let panel = new_panel(cx);
    let ended = MAX_PARKED_SESSIONS + 3;
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            for i in 0..2 {
                panel.insert_session_for_test(key(None, &format!("live-{i}")), false, cx);
            }
            for i in 0..ended {
                let id = format!("ended-{i:02}");
                // Show each, oldest first, so the cap knows which was on screen last.
                panel.set_target(target(None, &id, "/tmp", false), None, cx);
                panel.insert_session_for_test(key(None, &id), true, cx);
            }
            panel.set_target(target(None, "current", "/tmp", false), None, cx);
        });
    });
    let left = session_keys(cx, &panel);
    assert_eq!(left.len(), MAX_PARKED_SESSIONS, "{left:?}");
    for i in 0..2 {
        assert!(left.contains(&key(None, &format!("live-{i}"))), "{left:?}");
    }
    for i in 0..ended - (MAX_PARKED_SESSIONS - 2) {
        assert!(
            !left.contains(&key(None, &format!("ended-{i:02}"))),
            "the oldest ended sessions went: {left:?}"
        );
    }
    assert!(left.contains(&key(None, &format!("ended-{:02}", ended - 1))));
}

/// Switching threads frees the parked ended terminals of threads that left the lists. A live
/// local shell of such a thread stays, and so do listed threads' sessions.
#[gpui_kit::test]
fn switching_threads_frees_terminals_of_threads_that_are_gone(cx: &mut TestAppContext) {
    let (_window, app) = super::mount_app(cx);
    let panel = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| app.set_shell(super::kitchen_sink_shell(), cx));
        panel.update(cx, |panel, cx| {
            panel.insert_session_for_test(key(None, "gone-ended"), true, cx);
            panel.insert_session_for_test(key(None, "gone-live"), false, cx);
            panel.insert_session_for_test(key(None, "thread-pinned"), true, cx);
        });
        app.update(cx, |app, cx| app.select_thread("thread-failed", cx));
    });
    let left = session_keys(cx, &panel);
    assert!(!left.contains(&key(None, "gone-ended")), "{left:?}");
    assert!(left.contains(&key(None, "gone-live")), "{left:?}");
    assert!(left.contains(&key(None, "thread-pinned")), "{left:?}");
}
