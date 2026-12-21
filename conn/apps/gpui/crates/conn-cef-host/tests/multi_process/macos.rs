//! Each scenario starts a real `conn-cef-host` daemon with the deterministic stub backend in a
//! disposable socket directory, then drives real client processes: this test binary re-executed
//! with `CONN_CEF_HOST_TEST_CLIENT` set. A client reads one JSON command per line on stdin, runs
//! it through `conn_web::proxy`, and answers with one JSON line on stdout, so the parent decides
//! the exact interleaving between processes.
//!
//! Scenarios run one at a time (`harness = false`): on macOS a socket gets close-on-exec only
//! after it is created, so a process spawned by one scenario could inherit another's socket.

#![expect(
    clippy::expect_used,
    reason = "the harness and client roles panic as assertions"
)]

use conn_cef_host::stub::frame_is_whole;
use conn_web::ipc::{self, IpcError, PeerRequirement};
use conn_web::proxy::{HostProxy, PageHandle, PageRequest, ProxyError};
use conn_web_proto::{
    ClientToHost, DialogId, DocumentId, Hello, OpaqueBlob, PageId, PagePolicy, PickerId, Preamble,
    ProfileSelector, Role, ScriptOrigins, ScriptWorld,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const CLIENT_ENV: &str = "CONN_CEF_HOST_TEST_CLIENT";
const DIR_ENV: &str = "CONN_CEF_HOST_TEST_DIR";
const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
const CHANNEL: &str = "dev";
const WAIT_MS: u64 = 5_000;

const SCENARIOS: &[(&str, fn())] = &[
    (
        "a_page_survives_detach_and_reattach_across_client_processes",
        a_page_survives_detach_and_reattach_across_client_processes,
    ),
    (
        "controller_takeover_revokes_and_resets_cdp_emulation",
        controller_takeover_revokes_and_resets_cdp_emulation,
    ),
    (
        "observer_stale_epoch_and_wrong_connection_mutations_are_rejected",
        observer_stale_epoch_and_wrong_connection_mutations_are_rejected,
    ),
    (
        "a_disconnected_controller_loses_control_but_not_its_page",
        a_disconnected_controller_loses_control_but_not_its_page,
    ),
    (
        "stale_dialog_and_picker_replies_are_rejected",
        stale_dialog_and_picker_replies_are_rejected,
    ),
    (
        "lost_control_navigation_and_close_cancel_pending_dialogs_and_pickers",
        lost_control_navigation_and_close_cancel_pending_dialogs_and_pickers,
    ),
    (
        "replayed_and_out_of_order_input_is_rejected",
        replayed_and_out_of_order_input_is_rejected,
    ),
    (
        "document_blobs_and_tokens_are_wiped_on_document_committed",
        document_blobs_and_tokens_are_wiped_on_document_committed,
    ),
    (
        "execute_js_refuses_a_mismatched_document_or_origin",
        execute_js_refuses_a_mismatched_document_or_origin,
    ),
    (
        "a_mismatched_hello_gets_shutdown_and_the_host_keeps_serving",
        a_mismatched_hello_gets_shutdown_and_the_host_keeps_serving,
    ),
    (
        "live_frames_reach_two_processes_across_a_resize",
        live_frames_reach_two_processes_across_a_resize,
    ),
    (
        "shutdown_host_closes_pages_and_exits",
        shutdown_host_closes_pages_and_exits,
    ),
];

/// Runs the client role when `CONN_CEF_HOST_TEST_CLIENT` is set, else every scenario whose name
/// contains the first non-flag argument.
pub(crate) fn main() {
    if std::env::var_os(CLIENT_ENV).is_some() {
        client_main();
        return;
    }
    let filter = std::env::args()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .unwrap_or_default();
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, scenario) in SCENARIOS
        .iter()
        .filter(|(name, _)| name.contains(filter.as_str()))
    {
        ran += 1;
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(scenario);
        let verdict = if outcome.is_ok() { "ok" } else { "FAILED" };
        println!("test {name} ... {verdict} ({:.2?})", started.elapsed());
        if outcome.is_err() {
            failed.push(*name);
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if !failed.is_empty() {
        println!("failures: {failed:?}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------------------------
// Harness: the daemon and client processes
// ---------------------------------------------------------------------------------------------

/// A running daemon in its own disposable socket directory. Killed on drop if still running.
struct Daemon {
    child: Child,
    dir: PathBuf,
    _root: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("ns");
        let mut child = Command::new(env!("CARGO_BIN_EXE_conn-cef-host"))
            .args([
                "--backend",
                "stub",
                "--cef-archive-sha256",
                ARCHIVE,
                "--channel",
                CHANNEL,
                "--frame-interval-ms",
                "8",
                "--socket-dir",
            ])
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn conn-cef-host");
        let stdout = child.stdout.take().expect("daemon stdout");
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("daemon READY line");
        assert!(line.starts_with("READY "), "daemon did not start: {line:?}");
        Self {
            child,
            dir,
            _root: root,
        }
    }

    fn client(&self) -> Client {
        Client::spawn(&self.dir)
    }

    /// Waits for the daemon to exit on its own.
    fn wait_exit(mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(Instant::now() < deadline, "daemon did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A client process, scripted one command at a time.
struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Client {
    fn spawn(dir: &Path) -> Self {
        let exe = std::env::current_exe().expect("current exe");
        let mut child = Command::new(exe)
            .env(CLIENT_ENV, "1")
            .env(DIR_ENV, dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn client process");
        let stdin = child.stdin.take().expect("client stdin");
        let stdout = BufReader::new(child.stdout.take().expect("client stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    /// A client that already completed the handshake.
    fn connected(daemon: &Daemon) -> Self {
        let mut client = daemon.client();
        let reply = client.call(json!({"op": "connect"}));
        assert_eq!(reply, json!({"ok": true}), "client connects");
        client
    }

    fn send(&mut self, command: &Value) {
        writeln!(self.stdin, "{command}").expect("write command");
        self.stdin.flush().expect("flush command");
    }

    fn reply(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read reply");
        assert!(n > 0, "client process died");
        serde_json::from_str(&line).expect("reply json")
    }

    fn call(&mut self, command: Value) -> Value {
        self.send(&command);
        self.reply()
    }

    /// Runs a command that must succeed and returns its reply.
    fn ok(&mut self, command: Value) -> Value {
        let reply = self.call(command.clone());
        assert!(reply.get("error").is_none(), "{command} failed: {reply}");
        reply
    }

    /// Waits for the next event of `kind` whose fields include `fields`.
    fn wait(&mut self, kind: &str, fields: Value) -> Value {
        self.ok(json!({"op": "wait", "type": kind, "match": fields, "timeout_ms": WAIT_MS}))
    }

    /// Waits for a `rejected` event with `reason` and returns it.
    fn rejected(&mut self, reason: &str) -> Value {
        self.wait("rejected", json!({"reason": reason}))
    }

    /// Asserts that no event of `kind` arrives within `ms`.
    fn none(&mut self, kind: &str, ms: u64) {
        let reply = self.call(json!({"op": "none", "type": kind, "ms": ms}));
        assert_eq!(reply, json!({"ok": true}), "unexpected {kind}: {reply}");
    }

    fn create(&mut self, url: &str) -> (u64, u64) {
        let reply = self.ok(json!({"op": "create", "url": url, "width": 64, "height": 48}));
        (
            reply["page"].as_u64().expect("page"),
            reply["epoch"].as_u64().expect("epoch"),
        )
    }

    fn snapshot(&mut self, page: u64) -> Value {
        self.ok(json!({"op": "snapshot", "page": page}))
    }

    fn stub_state(&mut self, page: u64) -> Value {
        let reply =
            self.ok(json!({"op": "cdp", "page": page, "method": "Stub.state", "params": {}}));
        reply["result"].clone()
    }

    fn raw(&mut self, message: &ClientToHost) {
        self.ok(json!({"op": "raw", "msg": message}));
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn exit(mut self) {
        let _ = self.call(json!({"op": "exit"}));
        let _ = self.child.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn navigate(page: u64, epoch: u64, url: &str) -> ClientToHost {
    ClientToHost::Navigate {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
        url: url.into(),
    }
}

// ---------------------------------------------------------------------------------------------
// Client role
// ---------------------------------------------------------------------------------------------

struct ClientState {
    dir: PathBuf,
    proxy: Option<HostProxy>,
    pages: HashMap<u64, PageHandle>,
    events: Vec<Value>,
}

fn client_main() {
    let dir = PathBuf::from(std::env::var(DIR_ENV).expect("socket dir"));
    let mut state = ClientState {
        dir,
        proxy: None,
        pages: HashMap::new(),
        events: Vec::new(),
    };
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let command: Value = serde_json::from_str(&line).expect("command json");
        let exit = command["op"] == "exit";
        if exit {
            // Drop handles first: each sends Detach, never a close.
            state.pages.clear();
            state.proxy = None;
        }
        let reply = if exit {
            json!({"ok": true})
        } else {
            run(&mut state, &command)
        };
        let mut out = std::io::stdout().lock();
        writeln!(out, "{reply}").expect("write reply");
        out.flush().expect("flush reply");
        if exit {
            return;
        }
    }
}

fn hello(channel: &str) -> Hello {
    Hello::new(ARCHIVE, channel)
}

fn error(err: &ProxyError) -> Value {
    match err {
        ProxyError::Rejected(reason) => json!({"error": "rejected", "reason": reason}),
        ProxyError::Ipc(IpcError::Handshake(reason) | IpcError::PeerShutdown(reason)) => {
            json!({"error": "handshake", "reason": reason})
        }
        ProxyError::HostShutdown(reason) => json!({"error": "host_shutdown", "reason": reason}),
        other => json!({"error": other.to_string()}),
    }
}

/// True when every field of `expected` appears in `actual` with the same value (recursively).
fn subset(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|a| subset(value, a))),
        _ => expected == actual,
    }
}

fn page_arg(command: &Value) -> u64 {
    command["page"].as_u64().expect("page argument")
}

fn run(state: &mut ClientState, command: &Value) -> Value {
    let op = command["op"].as_str().expect("op");
    if op == "connect" {
        let channel = command["channel"].as_str().unwrap_or(CHANNEL);
        return match HostProxy::connect(&state.dir, &PeerRequirement::SameUser, &hello(channel)) {
            Ok(proxy) => {
                state.proxy = Some(proxy);
                json!({"ok": true})
            }
            Err(err) => error(&err),
        };
    }
    if op == "raw_hello" {
        return raw_hello(&state.dir, command["channel"].as_str().expect("channel"));
    }
    let Some(proxy) = state.proxy.as_ref() else {
        return json!({"error": "not connected"});
    };
    match op {
        "create" => {
            let request = PageRequest {
                url: command["url"].as_str().expect("url").to_owned(),
                profile: ProfileSelector::Shared,
                policy: PagePolicy::default(),
                width: u32::try_from(command["width"].as_u64().unwrap_or(64)).unwrap_or(64),
                height: u32::try_from(command["height"].as_u64().unwrap_or(48)).unwrap_or(48),
                scale_milli: 2000,
            };
            match proxy.create_page(request) {
                Ok(handle) => {
                    let reply = json!({
                        "page": handle.id().0,
                        "epoch": handle.epoch().map(|e| e.0),
                    });
                    state.pages.insert(handle.id().0, handle);
                    reply
                }
                Err(err) => error(&err),
            }
        }
        "attach" => {
            let role = if command["role"] == "controller" {
                Role::Controller
            } else {
                Role::Observer
            };
            match proxy.attach(PageId(page_arg(command)), role) {
                Ok(handle) => {
                    let reply = json!({
                        "epoch": handle.epoch().map(|e| e.0),
                        "role": handle.role(),
                    });
                    state.pages.insert(handle.id().0, handle);
                    reply
                }
                Err(err) => error(&err),
            }
        }
        "detach" => {
            state.pages.remove(&page_arg(command));
            json!({"ok": true})
        }
        "raw" => {
            let message: ClientToHost =
                serde_json::from_value(command["msg"].clone()).expect("raw message");
            match proxy.send(&message) {
                Ok(()) => json!({"ok": true}),
                Err(err) => error(&err),
            }
        }
        "shutdown_host" => match proxy.shutdown_host() {
            Ok(()) => json!({"ok": true}),
            Err(err) => error(&err),
        },
        "closed" => match proxy.closed() {
            Some(err) => error(&err),
            None => json!({"open": true}),
        },
        "wait" => wait(state, command),
        "none" => {
            let kind = command["type"].clone();
            let ms = command["ms"].as_u64().unwrap_or(300);
            let deadline = Instant::now() + Duration::from_millis(ms);
            if let Some(event) = state.events.iter().find(|e| e["type"] == kind) {
                return json!({"error": "unexpected", "event": event});
            }
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match proxy.next_event(left) {
                    Ok(event) => {
                        let event = serde_json::to_value(&event).expect("event json");
                        if event["type"] == kind {
                            return json!({"error": "unexpected", "event": event});
                        }
                        state.events.push(event);
                    }
                    Err(ProxyError::Timeout) => break,
                    Err(err) => return error(&err),
                }
            }
            json!({"ok": true})
        }
        _ => page_command(state, op, command),
    }
}

fn wait(state: &mut ClientState, command: &Value) -> Value {
    let Some(proxy) = state.proxy.as_ref() else {
        return json!({"error": "not connected"});
    };
    let kind = command["type"].clone();
    let fields = command["match"].clone();
    let matches = |event: &Value| event["type"] == kind && subset(&fields, event);
    let deadline =
        Instant::now() + Duration::from_millis(command["timeout_ms"].as_u64().unwrap_or(WAIT_MS));
    loop {
        if let Some(index) = state.events.iter().position(matches) {
            return state.events.remove(index);
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return json!({"error": "timeout", "pending": state.events});
        };
        match proxy.next_event(left) {
            Ok(event) => state
                .events
                .push(serde_json::to_value(&event).expect("event json")),
            Err(ProxyError::Timeout) => {}
            Err(err) => return error(&err),
        }
    }
}

fn page_command(state: &mut ClientState, op: &str, command: &Value) -> Value {
    let page = page_arg(command);
    let Some(handle) = state.pages.get_mut(&page) else {
        return json!({"error": "no handle for page"});
    };
    let result = match op {
        "snapshot" => {
            return handle.snapshot().map_or(Value::Null, |s| {
                serde_json::to_value(&*s).expect("snapshot json")
            });
        }
        "wait_snapshot" => {
            let fields = command["match"].clone();
            let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
            while Instant::now() < deadline {
                if let Some(snapshot) = handle.snapshot() {
                    let snapshot = serde_json::to_value(&*snapshot).expect("snapshot json");
                    if subset(&fields, &snapshot) {
                        return snapshot;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            return json!({"error": "timeout", "snapshot": handle.snapshot().map(|s| serde_json::to_value(&*s).ok())});
        }
        "role" => {
            return json!({"role": handle.role(), "epoch": handle.epoch().map(|e| e.0)});
        }
        "navigate" => handle
            .navigate(command["url"].as_str().expect("url"))
            .map(|()| json!({"ok": true})),
        "cdp" => handle
            .cdp(
                command["method"].as_str().expect("method"),
                command["params"].clone(),
            )
            .map(|outcome| serde_json::to_value(outcome).expect("outcome json")),
        "js" => handle
            .execute_js(
                DocumentId(command["document"].as_u64().expect("document")),
                command["origin"].as_str().expect("origin"),
                ScriptWorld::Main,
                "document.title",
                1000,
            )
            .map(|outcome| serde_json::to_value(outcome).expect("outcome json")),
        "blob" => handle
            .set_document_blob(
                DocumentId(command["document"].as_u64().expect("document")),
                command["origin"].as_str().expect("origin"),
                OpaqueBlob(
                    command["bytes"]
                        .as_str()
                        .expect("bytes")
                        .as_bytes()
                        .to_vec(),
                ),
            )
            .map(|()| json!({"ok": true})),
        "input" => {
            let count = command["count"].as_u64().unwrap_or(1);
            let mut last = None;
            for _ in 0..count {
                match handle.input(conn_web_proto::InputEvent::Focus { focused: true }) {
                    Ok(seq) => last = Some(seq.0),
                    Err(err) => return error(&err),
                }
            }
            Ok(json!({"last_seq": last}))
        }
        "reply_dialog" => handle
            .reply_dialog(
                DialogId(command["id"].as_u64().expect("id")),
                command["accept"].as_bool().unwrap_or(true),
                None,
            )
            .map(|()| json!({"ok": true})),
        "reply_picker" => handle
            .reply_picker(
                PickerId(command["id"].as_u64().expect("id")),
                vec!["/tmp/picked".into()],
            )
            .map(|()| json!({"ok": true})),
        "frames" => return frames(handle, command),
        other => return json!({"error": format!("unknown op {other}")}),
    };
    result.unwrap_or_else(|err| error(&err))
}

/// Reads frames for `ms`, optionally resizing halfway, and reports what it saw.
fn frames(handle: &mut PageHandle, command: &Value) -> Value {
    let duration = Duration::from_millis(command["ms"].as_u64().unwrap_or(1000));
    let resize = command.get("resize").and_then(|r| {
        Some((
            u32::try_from(r[0].as_u64()?).ok()?,
            u32::try_from(r[1].as_u64()?).ok()?,
        ))
    });
    let started = Instant::now();
    let (mut frames, mut torn) = (0u64, 0u64);
    let mut generations: Vec<u64> = Vec::new();
    let mut size = (0, 0);
    let mut resized = false;
    while started.elapsed() < duration {
        if let Some((width, height)) = resize
            && !resized
            && started.elapsed() >= duration / 2
        {
            if let Err(err) = handle.resize(width, height, 2000) {
                return error(&err);
            }
            resized = true;
        }
        match handle.read_frame() {
            Some(frame) => {
                frames += 1;
                if !frame_is_whole(frame.bgra, frame.frame_no) {
                    torn += 1;
                }
                if generations.last() != Some(&frame.geometry.generation) {
                    generations.push(frame.geometry.generation);
                }
                size = (frame.geometry.width, frame.geometry.height);
            }
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    json!({
        "frames": frames,
        "torn": torn,
        "generations": generations,
        "width": size.0,
        "height": size.1,
    })
}

/// Sends a `HELLO` on a bare connection and reports every preamble message the host sent back.
fn raw_hello(dir: &Path, channel: &str) -> Value {
    let mut conn = match ipc::connect(dir, &PeerRequirement::SameUser) {
        Ok(conn) => conn,
        Err(err) => return json!({"error": err.to_string()}),
    };
    conn.set_read_timeout(Some(Duration::from_millis(WAIT_MS)))
        .expect("timeout");
    conn.send_message(&Preamble::Hello(hello(channel)), None)
        .expect("send hello");
    let mut received = Vec::new();
    while let Ok((message, _)) = conn.recv_message::<Preamble>() {
        received.push(serde_json::to_value(message).expect("preamble json"));
    }
    json!({"received": received})
}

// ---------------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------------

fn a_page_survives_detach_and_reattach_across_client_processes() {
    let daemon = Daemon::start();
    let mut outgoing = Client::connected(&daemon);
    let (page, epoch) = outgoing.create("https://a.test/");
    assert_eq!(epoch, 1, "creator controls with epoch 1");
    outgoing.ok(json!({"op": "navigate", "page": page, "url": "https://a.test/kept"}));
    outgoing.wait("document_committed", json!({"url": "https://a.test/kept"}));
    let seen = outgoing.ok(json!({"op": "frames", "page": page, "ms": 200}));
    assert!(
        seen["frames"].as_u64() > Some(0),
        "frames before detach: {seen}"
    );

    // The outgoing process detaches and then exits entirely.
    outgoing.ok(json!({"op": "detach", "page": page}));
    outgoing.exit();

    let mut replacement = Client::connected(&daemon);
    let attached = replacement.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(
        attached["epoch"],
        json!(2),
        "a fresh epoch for the replacement"
    );
    let snapshot = replacement.snapshot(page);
    assert_eq!(
        snapshot["url"],
        json!("https://a.test/kept"),
        "page state survived"
    );
    assert_eq!(
        snapshot["controller_epoch"],
        json!(2),
        "snapshot names the new epoch"
    );
    let seen = replacement.ok(json!({"op": "frames", "page": page, "ms": 200}));
    assert!(
        seen["frames"].as_u64() > Some(0),
        "frames after reattach: {seen}"
    );
    assert_eq!(seen["torn"], json!(0), "no torn frames");
}

fn controller_takeover_revokes_and_resets_cdp_emulation() {
    let daemon = Daemon::start();
    let mut outgoing = Client::connected(&daemon);
    let (page, _) = outgoing.create("https://a.test/");
    outgoing.ok(json!({
        "op": "cdp", "page": page,
        "method": "Emulation.setDeviceMetricsOverride",
        "params": {"width": 390, "height": 844, "deviceScaleFactor": 3, "mobile": true},
    }));
    assert_eq!(
        outgoing.stub_state(page)["emulation"],
        json!(["DeviceMetricsOverride"]),
        "override applied"
    );

    let mut replacement = Client::connected(&daemon);
    let attached = replacement.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(attached["epoch"], json!(2), "takeover epoch");
    outgoing.wait("control_revoked", json!({"page": page, "epoch": 2}));
    let role = outgoing.ok(json!({"op": "role", "page": page}));
    assert_eq!(
        role,
        json!({"role": "observer", "epoch": null}),
        "outgoing demoted"
    );
    assert_eq!(
        replacement.stub_state(page)["emulation"],
        json!([]),
        "the new epoch starts without the old emulation"
    );

    outgoing.raw(&navigate(page, 1, "https://evil.test/"));
    outgoing.rejected("not_controller");
    replacement.ok(json!({"op": "navigate", "page": page, "url": "https://b.test/"}));
    replacement.wait("document_committed", json!({"url": "https://b.test/"}));
}

fn observer_stale_epoch_and_wrong_connection_mutations_are_rejected() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, epoch) = controller.create("https://a.test/");
    let mut observer = Client::connected(&daemon);
    observer.ok(json!({"op": "attach", "page": page, "role": "observer"}));

    observer.raw(&navigate(page, epoch, "https://evil.test/"));
    observer.rejected("wrong_connection");
    observer.raw(&navigate(page, 99, "https://evil.test/"));
    observer.rejected("not_controller");
    observer.raw(&ClientToHost::ClosePage {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
    });
    observer.rejected("wrong_connection");
    controller.raw(&navigate(page, 0, "https://evil.test/"));
    controller.rejected("stale_epoch");

    let snapshot = observer.snapshot(page);
    assert_eq!(snapshot["url"], json!("https://a.test/"), "nothing applied");
    controller.ok(json!({"op": "navigate", "page": page, "url": "https://b.test/"}));
    observer.wait("document_committed", json!({"url": "https://b.test/"}));
}

fn a_disconnected_controller_loses_control_but_not_its_page() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, _) = controller.create("https://a.test/");
    let mut observer = Client::connected(&daemon);
    observer.ok(json!({"op": "attach", "page": page, "role": "observer"}));

    controller.kill();
    observer.ok(json!({"op": "wait_snapshot", "page": page, "match": {"controller_epoch": null}}));
    observer.raw(&navigate(page, 1, "https://evil.test/"));
    observer.rejected("no_controller");

    let attached = observer.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(
        attached["epoch"],
        json!(2),
        "control passes on with a fresh epoch"
    );
    observer.ok(json!({"op": "navigate", "page": page, "url": "https://b.test/"}));
    observer.wait("document_committed", json!({"url": "https://b.test/"}));
}

fn stale_dialog_and_picker_replies_are_rejected() {
    let daemon = Daemon::start();
    let mut outgoing = Client::connected(&daemon);
    let (page, _) = outgoing.create("https://a.test/");
    outgoing.ok(json!({
        "op": "cdp", "page": page, "method": "Stub.openDialog",
        "params": {"kind": "confirm", "message": "Leave?"},
    }));
    let dialog = outgoing.wait("dialog", json!({"page": page}));
    let id = dialog["id"].as_u64().expect("dialog id");

    // Control moves; the open dialog moves with it.
    let mut replacement = Client::connected(&daemon);
    replacement.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    replacement.wait("dialog", json!({"id": id}));
    outgoing.wait("control_revoked", json!({"page": page}));

    outgoing.raw(&ClientToHost::DialogReply(conn_web_proto::DialogReply {
        id: DialogId(id),
        epoch: conn_web_proto::ControllerEpoch(1),
        accept: true,
        text: None,
    }));
    outgoing.rejected("not_controller");
    replacement.ok(json!({"op": "reply_dialog", "page": page, "id": id, "accept": false}));
    replacement.ok(json!({"op": "reply_dialog", "page": page, "id": id, "accept": true}));
    replacement.rejected("stale_reply");
    assert_eq!(
        replacement.stub_state(page)["answered_dialogs"],
        json!([[id, false]]),
        "exactly the first current answer reached the page"
    );

    replacement.ok(json!({"op": "cdp", "page": page, "method": "Stub.openPicker", "params": {}}));
    let picker = replacement.wait("picker", json!({"page": page}))["id"]
        .as_u64()
        .expect("picker id");
    outgoing.none("picker", 200);
    replacement.ok(json!({"op": "navigate", "page": page, "url": "https://a.test/next"}));
    replacement.wait("document_committed", json!({"url": "https://a.test/next"}));
    replacement.ok(json!({"op": "reply_picker", "page": page, "id": picker}));
    replacement.rejected("stale_reply");
    assert_eq!(
        replacement.stub_state(page)["answered_pickers"],
        json!([[picker, 0]]),
        "the commit cancelled the replaced document's picker once; the late reply never landed"
    );
}

/// Pending dialogs and pickers are cancelled, exactly once, when control ends with no successor
/// (a controller process dies), when the document is replaced, and when the page closes; the
/// next controller inherits none of them and its late replies are stale.
fn lost_control_navigation_and_close_cancel_pending_dialogs_and_pickers() {
    let daemon = Daemon::start();
    let mut doomed = Client::connected(&daemon);
    let (page, _) = doomed.create("https://a.test/");
    let mut heir = Client::connected(&daemon);
    heir.ok(json!({"op": "attach", "page": page, "role": "observer"}));
    doomed.ok(json!({
        "op": "cdp", "page": page, "method": "Stub.openDialog",
        "params": {"kind": "beforeunload", "is_reload": true},
    }));
    let dialog = doomed.wait("dialog", json!({"page": page}));
    assert_eq!(
        dialog["kind"],
        json!({"kind": "before_unload", "is_reload": true}),
        "beforeunload keeps is_reload"
    );
    let dialog = dialog["id"].as_u64().expect("dialog id");
    doomed.ok(json!({
        "op": "cdp", "page": page, "method": "Stub.openPicker", "params": {"mode": "save"},
    }));
    let picker = doomed.wait("picker", json!({"page": page, "mode": "save"}));
    assert_eq!(
        picker["default_name"],
        json!("download.bin"),
        "a save picker carries its suggested name"
    );
    let picker = picker["id"].as_u64().expect("picker id");
    heir.none("dialog", 100);

    // The controller's process dies with both open: no successor, so both are cancelled.
    doomed.kill();
    heir.ok(json!({"op": "wait_snapshot", "page": page, "match": {"controller_epoch": null}}));
    let epoch = heir.ok(json!({"op": "attach", "page": page, "role": "controller"}))["epoch"]
        .as_u64()
        .expect("epoch");
    heir.none("dialog", 200);
    assert_eq!(
        heir.stub_state(page)["answers"],
        json!([
            {"page": page, "dialog": dialog, "accept": false},
            {"page": page, "picker": picker, "paths": 0},
        ]),
        "a lost controller's requests are cancelled once"
    );
    heir.ok(json!({"op": "reply_dialog", "page": page, "id": dialog, "accept": true}));
    heir.rejected("stale_reply");
    heir.ok(json!({"op": "reply_picker", "page": page, "id": picker, "paths": ["/tmp/x"]}));
    heir.rejected("stale_reply");

    // A navigation cancels the replaced document's dialog.
    heir.ok(json!({
        "op": "cdp", "page": page, "method": "Stub.openDialog",
        "params": {"kind": "prompt", "message": "name?"},
    }));
    let prompt = heir.wait("dialog", json!({"page": page}))["id"]
        .as_u64()
        .expect("prompt id");
    heir.ok(json!({"op": "navigate", "page": page, "url": "https://a.test/next"}));
    heir.wait("document_committed", json!({"url": "https://a.test/next"}));
    assert_eq!(
        heir.stub_state(page)["answers"][2],
        json!({"page": page, "dialog": prompt, "accept": false}),
        "the replaced document's dialog is cancelled"
    );

    // Closing the page cancels what it still holds; another page sees the host-wide log.
    heir.ok(json!({"op": "cdp", "page": page, "method": "Stub.openPicker", "params": {}}));
    let open = heir.wait("picker", json!({"page": page}))["id"]
        .as_u64()
        .expect("picker id");
    let (other, _) = heir.create("https://b.test/");
    heir.raw(&ClientToHost::ClosePage {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
    });
    heir.wait("page_closed", json!({"page": page}));
    let answers = heir.stub_state(other)["answers"].clone();
    assert_eq!(
        answers[3],
        json!({"page": page, "picker": open, "paths": 0}),
        "closing the page cancels its picker"
    );
    assert_eq!(
        answers.as_array().map(Vec::len),
        Some(4),
        "every request answered exactly once"
    );
}

fn replayed_and_out_of_order_input_is_rejected() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, epoch) = controller.create("https://a.test/");
    let sent = controller.ok(json!({"op": "input", "page": page, "count": 3}));
    assert_eq!(sent["last_seq"], json!(3), "three events");
    controller.wait("input_ack", json!({"page": page, "seq": 3}));
    for seq in [3, 2] {
        controller.raw(&ClientToHost::Input(conn_web_proto::InputEnvelope {
            page: PageId(page),
            epoch: conn_web_proto::ControllerEpoch(epoch),
            seq: conn_web_proto::InputSeq(seq),
            event: conn_web_proto::InputEvent::Focus { focused: false },
        }));
        controller.rejected("out_of_order_input");
    }
    assert_eq!(
        controller.stub_state(page)["inputs"],
        json!(3),
        "replays never applied"
    );
}

fn document_blobs_and_tokens_are_wiped_on_document_committed() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, epoch) = controller.create("https://a.test/");
    let mut observer = Client::connected(&daemon);
    observer.ok(json!({"op": "attach", "page": page, "role": "observer"}));

    controller.raw(&ClientToHost::RegisterScriptTemplate {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
        template: conn_web_proto::ScriptTokenTemplate {
            id: "bridge".into(),
            source: "window.__bridge = \"__CONN_TOKEN__\";".into(),
            placeholder: "\"__CONN_TOKEN__\"".into(),
            world: ScriptWorld::Main,
            origins: ScriptOrigins::Exact {
                origins: vec!["https://a.test".into()],
            },
            all_frames: false,
        },
    });
    controller.ok(json!({"op": "navigate", "page": page, "url": "https://a.test/app"}));
    let commit = controller.wait("document_committed", json!({"url": "https://a.test/app"}));
    let document = commit["document"].as_u64().expect("document");
    let token = controller.wait(
        "document_token",
        json!({"document": document, "template": "bridge"}),
    );
    assert_eq!(
        token["token"].as_array().map(Vec::len),
        Some(32),
        "a 16-byte hex token"
    );
    observer.none("document_token", 200);

    controller.ok(json!({"op": "blob", "page": page, "document": document,
                         "origin": "https://other.test", "bytes": "nope"}));
    controller.rejected("document_mismatch");
    controller.ok(json!({"op": "blob", "page": page, "document": document,
                         "origin": "https://a.test", "bytes": "secret"}));
    let state = controller.stub_state(page);
    assert_eq!(
        state["blob"],
        json!({"document": document, "len": 6}),
        "blob held"
    );
    assert_eq!(
        state["scripts"][0]["document"],
        json!(document),
        "template injected"
    );

    controller.ok(json!({"op": "navigate", "page": page, "url": "https://b.test/"}));
    controller.wait("document_committed", json!({"url": "https://b.test/"}));
    let state = controller.stub_state(page);
    assert_eq!(
        state["blob"],
        json!(null),
        "blob wiped on DocumentCommitted"
    );
    controller.none("document_token", 200);
}

fn execute_js_refuses_a_mismatched_document_or_origin() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, _) = controller.create("https://a.test/");
    let first = controller.ok(json!({"op": "wait_snapshot", "page": page,
                                     "match": {"origin": "https://a.test"}}));
    let document = first["document"].as_u64().expect("document");

    let ran = controller
        .ok(json!({"op": "js", "page": page, "document": document, "origin": "https://a.test"}));
    assert_eq!(
        ran["outcome"],
        json!("value"),
        "matching document runs: {ran}"
    );
    let wrong_origin = controller
        .ok(json!({"op": "js", "page": page, "document": document, "origin": "https://b.test"}));
    assert_eq!(
        wrong_origin,
        json!({"outcome": "origin_mismatch", "actual": "https://a.test"}),
        "origin checked at dispatch"
    );
    controller.ok(json!({"op": "navigate", "page": page, "url": "https://a.test/2"}));
    let commit = controller.wait("document_committed", json!({"url": "https://a.test/2"}));
    let stale = controller
        .ok(json!({"op": "js", "page": page, "document": document, "origin": "https://a.test"}));
    assert_eq!(
        stale,
        json!({"outcome": "document_changed", "current": commit["document"]}),
        "old document refused"
    );

    // Another connection cannot run script even with the right document.
    let mut observer = Client::connected(&daemon);
    observer.ok(json!({"op": "attach", "page": page, "role": "observer"}));
    observer.raw(&ClientToHost::ExecuteJs(conn_web_proto::ExecuteJs {
        request: conn_web_proto::RequestId(900),
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(1),
        document: DocumentId(commit["document"].as_u64().expect("document")),
        expected_origin: "https://a.test".into(),
        world: ScriptWorld::Main,
        source: "1".into(),
        timeout_ms: 100,
    }));
    observer.wait(
        "rejected",
        json!({"request": 900, "reason": "wrong_connection"}),
    );
}

fn a_mismatched_hello_gets_shutdown_and_the_host_keeps_serving() {
    let daemon = Daemon::start();
    let mut imposter = daemon.client();
    let reply = imposter.ok(json!({"op": "raw_hello", "channel": "release"}));
    let received = reply["received"].as_array().expect("received");
    assert_eq!(received.len(), 2, "host HELLO then SHUTDOWN: {reply}");
    assert_eq!(received[0]["type"], json!("HELLO"), "host says HELLO first");
    assert_eq!(
        received[0]["protocol_version"],
        json!(conn_web_proto::HOST_PROTOCOL_VERSION),
        "v2"
    );
    assert_eq!(
        received[1],
        json!({"type": "SHUTDOWN", "reason": "channel_mismatch"}),
        "host refuses with SHUTDOWN"
    );
    let refused = imposter.call(json!({"op": "connect", "channel": "release"}));
    assert_eq!(
        refused,
        json!({"error": "handshake", "reason": "channel_mismatch"}),
        "proxy refuses the mismatched host too"
    );

    let mut client = Client::connected(&daemon);
    client.create("https://a.test/");
}

fn live_frames_reach_two_processes_across_a_resize() {
    let daemon = Daemon::start();
    let mut outgoing = Client::connected(&daemon);
    let (page, _) = outgoing.create("https://a.test/");
    let mut observer = Client::connected(&daemon);
    observer.ok(json!({"op": "attach", "page": page, "role": "observer"}));

    observer.send(&json!({"op": "frames", "page": page, "ms": 1500}));
    let controller =
        outgoing.ok(json!({"op": "frames", "page": page, "ms": 1500, "resize": [96, 64]}));
    let watcher = observer.reply();
    for (name, seen) in [("outgoing", &controller), ("observer", &watcher)] {
        assert!(
            seen["frames"].as_u64() > Some(20),
            "{name} saw live frames: {seen}"
        );
        assert_eq!(seen["torn"], json!(0), "{name} saw no torn frames: {seen}");
        assert_eq!(
            seen["generations"],
            json!([1, 2]),
            "{name} followed the resize: {seen}"
        );
        assert_eq!(
            (seen["width"].clone(), seen["height"].clone()),
            (json!(96), json!(64)),
            "{name} new size"
        );
    }
    let snapshot = observer.snapshot(page);
    assert_eq!(
        snapshot["frame"]["generation"],
        json!(2),
        "snapshot names the new ring"
    );
}

fn shutdown_host_closes_pages_and_exits() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, _) = controller.create("https://a.test/");
    let mut observer = Client::connected(&daemon);
    observer.ok(json!({"op": "attach", "page": page, "role": "observer"}));
    controller.ok(json!({"op": "shutdown_host"}));
    observer.wait(
        "page_closed",
        json!({"page": page, "reason": "host_shutdown"}),
    );
    let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
    loop {
        let closed = observer.call(json!({"op": "closed"}));
        if closed == json!({"error": "host_shutdown", "reason": "host_exiting"}) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "observer never saw SHUTDOWN: {closed}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let dir = daemon.dir.clone();
    let status = daemon.wait_exit();
    assert!(status.success(), "daemon exits cleanly: {status}");
    assert!(
        !dir.join(ipc::SOCKET_FILE).exists(),
        "the daemon removed its socket"
    );
}
