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

use conn_cef_host::daemon::{FLUSH_BUDGET, WRITE_TIMEOUT};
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
    (
        "a_second_host_stops_at_the_lock_before_chromium",
        a_second_host_stops_at_the_lock_before_chromium,
    ),
    (
        "stalled_clients_hold_up_neither_others_nor_the_exit",
        stalled_clients_hold_up_neither_others_nor_the_exit,
    ),
    (
        "a_first_frame_replaced_shuts_the_host_down_after_its_sender_left",
        a_first_frame_replaced_shuts_the_host_down_after_its_sender_left,
    ),
    (
        "a_replacing_client_that_waits_gets_the_ack",
        a_replacing_client_that_waits_gets_the_ack,
    ),
    (
        "sigterm_closes_pages_and_exits_cleanly",
        sigterm_closes_pages_and_exits_cleanly,
    ),
    (
        "the_host_keeps_logging_after_its_launcher_closed_the_pipes",
        the_host_keeps_logging_after_its_launcher_closed_the_pipes,
    ),
    (
        "the_disconnect_grace_waits_for_a_client_and_a_client_cancels_it",
        the_disconnect_grace_waits_for_a_client_and_a_client_cancels_it,
    ),
    (
        "the_idle_exit_waits_while_disconnected_and_fires_with_clients_and_no_page",
        the_idle_exit_waits_while_disconnected_and_fires_with_clients_and_no_page,
    ),
    (
        "an_unattached_page_is_evicted_while_clients_are_connected",
        an_unattached_page_is_evicted_while_clients_are_connected,
    ),
    (
        "a_read_only_client_only_observes_through_a_read_only_ring",
        a_read_only_client_only_observes_through_a_read_only_ring,
    ),
    (
        "a_sealed_handover_replays_each_input_once_across_a_crash",
        a_sealed_handover_replays_each_input_once_across_a_crash,
    ),
    (
        "oversized_page_payloads_are_bounded_and_never_evict_the_client",
        oversized_page_payloads_are_bounded_and_never_evict_the_client,
    ),
    (
        "the_log_file_records_the_lifecycle_without_urls",
        the_log_file_records_the_lifecycle_without_urls,
    ),
    (
        "a_refused_log_file_leaves_the_host_serving_without_a_log",
        a_refused_log_file_leaves_the_host_serving_without_a_log,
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
    /// The read end of the daemon's `stderr`, when the scenario pipes it.
    stderr: Option<std::process::ChildStderr>,
    _root: Option<tempfile::TempDir>,
}

impl Daemon {
    fn start() -> Self {
        Self::start_with(&[])
    }

    /// A daemon with `extra` arguments.
    fn start_with(extra: &[&str]) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("ns");
        let mut daemon = Self::spawn(&dir, extra, false).expect("daemon READY");
        daemon._root = Some(root);
        daemon
    }

    /// Spawns a daemon on `dir` and waits for `READY`; the error is everything it printed when
    /// it exited without one.
    fn spawn(dir: &Path, extra: &[&str], pipe_stderr: bool) -> Result<Self, (String, Child)> {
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
            .arg(dir)
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(if pipe_stderr {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .spawn()
            .expect("spawn conn-cef-host");
        let stdout = child.stdout.take().expect("daemon stdout");
        let mut line = String::new();
        // The read end closes when this returns: the host must not care.
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("daemon READY line");
        if !line.starts_with("READY ") {
            return Err((line, child));
        }
        let stderr = child.stderr.take();
        Ok(Self {
            child,
            dir: dir.to_path_buf(),
            stderr,
            _root: None,
        })
    }

    fn client(&self) -> Client {
        Client::spawn(&self.dir)
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Sends the daemon `SIGTERM`.
    fn terminate(&self) {
        let status = Command::new("/bin/kill")
            .args(["-TERM", &self.pid().to_string()])
            .status()
            .expect("kill -TERM");
        assert!(status.success(), "SIGTERM delivered");
    }

    /// Whether the daemon still runs.
    fn running(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_none()
    }

    /// Waits for the daemon to exit on its own.
    fn wait_exit(self) -> std::process::ExitStatus {
        self.wait_exit_within(Duration::from_millis(WAIT_MS)).0
    }

    /// Waits at most `limit` for the daemon to exit on its own, and says how long it took.
    fn wait_exit_within(mut self, limit: Duration) -> (std::process::ExitStatus, Duration) {
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return (status, started.elapsed());
            }
            assert!(
                started.elapsed() < limit,
                "daemon did not exit within {limit:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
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
    /// Connections that never read again (`flood`).
    stalled: Vec<ipc::Connection>,
}

fn client_main() {
    let dir = PathBuf::from(std::env::var(DIR_ENV).expect("socket dir"));
    let mut state = ClientState {
        dir,
        proxy: None,
        pages: HashMap::new(),
        events: Vec::new(),
        stalled: Vec::new(),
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
    if op == "flood" {
        return flood(state, command["count"].as_u64().unwrap_or(4000));
    }
    if op == "observe_raw" {
        return observe_raw(&state.dir, page_arg(command));
    }
    if op == "replace" {
        return replace(&state.dir, command["wait_ack"].as_bool().unwrap_or(false));
    }
    let Some(proxy) = state.proxy.as_ref() else {
        return json!({"error": "not connected"});
    };
    match op {
        "create" => {
            let request = PageRequest {
                url: command["url"].as_str().expect("url").to_owned(),
                profile: ProfileSelector::Shared,
                policy: command
                    .get("policy")
                    .map_or_else(PagePolicy::default, |policy| {
                        serde_json::from_value(policy.clone()).expect("policy")
                    }),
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
        "read_only" => match proxy.set_read_only(command["on"].as_bool().unwrap_or(true)) {
            Ok(()) => json!({"ok": true}),
            Err(err) => error(&err),
        },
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
                command["source"].as_str().unwrap_or("document.title"),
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
        "edit" => {
            let command: conn_web_proto::EditCommand =
                serde_json::from_value(command["command"].clone()).expect("edit command");
            handle
                .execute_edit_command(command)
                .map(|seq| json!({"seq": seq.0}))
        }
        "replay_input" => handle
            .replay_input(
                conn_web_proto::InputEvent::Focus { focused: true },
                conn_web_proto::ReplayId {
                    handover_nonce: command["nonce"].as_u64().expect("nonce"),
                    seq: command["seq"].as_u64().expect("seq"),
                },
            )
            .map(|seq| json!({"seq": seq.0})),
        "finalize" => handle
            .finalize_handover_replay(command["nonce"].as_u64().expect("nonce"))
            .map(|()| json!({"ok": true})),
        "freeze" => handle
            .freeze_and_seal_input(Duration::from_millis(
                command["timeout_ms"].as_u64().unwrap_or(WAIT_MS),
            ))
            .map(|through| json!({"through": through.0})),
        "promote" => handle
            .promote_to_controller()
            .map(|epoch| json!({"epoch": epoch.0})),
        "cdp_subscribe" => handle
            .cdp_subscribe(
                command["domains"]
                    .as_array()
                    .expect("domains")
                    .iter()
                    .map(|d| d.as_str().expect("domain").to_owned()),
            )
            .map(|()| json!({"ok": true})),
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

/// Connects, completes the handshake, sends `count` malformed messages (each earns a
/// `Rejected`), and never reads again: the host's replies pile up until its sends fail.
fn flood(state: &mut ClientState, count: u64) -> Value {
    let mut conn = match ipc::connect(&state.dir, &PeerRequirement::SameUser) {
        Ok(conn) => conn,
        Err(err) => return json!({"error": err.to_string()}),
    };
    if let Err(err) = conn.handshake(&hello(CHANNEL)) {
        return json!({"error": err.to_string()});
    }
    let mut sent = 0u64;
    for _ in 0..count {
        // Bounded: once the host dropped this client its socket refuses more.
        let deadline = Instant::now() + Duration::from_millis(200);
        if conn.send_until(b"{}", None, Some(deadline)).is_err() {
            break;
        }
        sent += 1;
    }
    state.stalled.push(conn);
    json!({"ok": true, "sent": sent})
}

/// Replaces the host: `SHUTDOWN` (`replaced`) as the first frame. Without `wait_ack` the
/// connection closes right after the write; with it, reports what the host answered.
/// On a bare connection of this process: turns read-only, attaches to `page` as an observer, and
/// reports what the ring descriptor it got allows.
fn observe_raw(dir: &Path, page: u64) -> Value {
    use std::os::fd::AsFd as _;
    let mut conn = match ipc::connect(dir, &PeerRequirement::SameUser) {
        Ok(conn) => conn,
        Err(err) => return json!({"error": err.to_string()}),
    };
    conn.set_read_timeout(Some(Duration::from_millis(WAIT_MS)))
        .expect("timeout");
    if let Err(err) = conn.handshake(&hello(CHANNEL)) {
        return json!({"error": err.to_string()});
    }
    let send = |conn: &mut ipc::Connection, message: &ClientToHost| {
        conn.send_message(message, None).expect("send");
    };
    send(
        &mut conn,
        &ClientToHost::SetConnectionReadOnly {
            request: conn_web_proto::RequestId(1),
            read_only: true,
        },
    );
    send(
        &mut conn,
        &ClientToHost::Attach {
            request: conn_web_proto::RequestId(2),
            page: PageId(page),
            role: Role::Observer,
        },
    );
    loop {
        let (message, fd) = match conn.recv_message::<conn_web_proto::HostToClient>() {
            Ok(received) => received,
            Err(err) => return json!({"error": err.to_string()}),
        };
        if let (conn_web_proto::HostToClient::FrameRing(_), Some(fd)) = (message, fd) {
            let read_only = ipc::descriptor_is_read_only(fd.as_fd()).expect("flags");
            let errno = match ipc::probe_writable_mapping(fd.as_fd()) {
                Ok(()) => Value::Null,
                Err(IpcError::Io(err)) => json!(err.raw_os_error()),
                Err(other) => json!(other.to_string()),
            };
            return json!({"read_only": read_only, "writable_map_errno": errno});
        }
    }
}

fn replace(dir: &Path, wait_ack: bool) -> Value {
    let mut conn = match ipc::connect(dir, &PeerRequirement::SameUser) {
        Ok(conn) => conn,
        Err(err) => return json!({"error": err.to_string()}),
    };
    if let Err(err) = conn.send_shutdown(conn_web_proto::ShutdownReason::Replaced) {
        return json!({"error": err.to_string()});
    }
    if !wait_ack {
        drop(conn);
        return json!({"ok": true});
    }
    conn.set_read_timeout(Some(Duration::from_millis(WAIT_MS)))
        .expect("timeout");
    match conn.recv_message::<Preamble>() {
        Ok((message, _)) => json!({"ack": message}),
        Err(err) => json!({"error": err.to_string()}),
    }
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

    // An attached observer is refused as one, whatever epoch it names.
    observer.raw(&navigate(page, epoch, "https://evil.test/"));
    observer.rejected("not_controller");
    observer.raw(&navigate(page, 99, "https://evil.test/"));
    observer.rejected("not_controller");
    observer.raw(&ClientToHost::ClosePage {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
    });
    observer.rejected("not_controller");
    // A connection not attached at all that names the current epoch is the wrong connection.
    let mut stranger = Client::connected(&daemon);
    stranger.raw(&navigate(page, epoch, "https://evil.test/"));
    stranger.rejected("wrong_connection");
    stranger.raw(&ClientToHost::ClosePage {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
    });
    stranger.rejected("wrong_connection");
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
            replay_id: None,
        }));
        controller.wait(
            "input_rejected",
            json!({"page": page, "seq": seq, "reason": "out_of_order_input"}),
        );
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
        json!({"request": 900, "reason": "not_controller"}),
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

// ---------------------------------------------------------------------------------------------
// Persistence substrate: the lock, bounded sends, replacement, signals, output and timers
// ---------------------------------------------------------------------------------------------

/// Waits until the client's proxy reports the host's `SHUTDOWN` with `reason`.
fn wait_closed(client: &mut Client, reason: &str) {
    let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
    loop {
        let closed = client.call(json!({"op": "closed"}));
        if closed == json!({"error": "host_shutdown", "reason": reason}) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "never saw SHUTDOWN ({reason}): {closed}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn a_second_host_stops_at_the_lock_before_chromium() {
    let daemon = Daemon::start();
    // A Chromium host on the same directory, with an empty CEF root and a fresh profile: were
    // the lock not first, it would fail on the missing runtime or take the profile.
    let profile = tempfile::tempdir().expect("profile");
    let empty = tempfile::tempdir().expect("cef root");
    let output = Command::new(env!("CARGO_BIN_EXE_conn-cef-host"))
        .args([
            "--backend",
            "cef",
            "--cef-archive-sha256",
            conn_web::PINNED_CEF_ARCHIVE_SHA256,
            "--channel",
            CHANNEL,
            "--install-if-missing",
            "--socket-dir",
        ])
        .arg(&daemon.dir)
        .arg("--profile-dir")
        .arg(profile.path())
        .env("CONN_GPUI_CEF_DIR", empty.path())
        .stdin(Stdio::null())
        .output()
        .expect("second host");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(i32::from(conn_web::host_process::EXIT_ALREADY_RUNNING)),
        "refused with EXIT_ALREADY_RUNNING (75), so a launcher attaches to the winner: {stderr}"
    );
    assert!(
        stderr.contains("another CEF host already holds"),
        "at the lock: {stderr}"
    );
    assert!(
        !stdout.contains("READY") && !stdout.contains("DOWNLOADING"),
        "no READY, no download: {stdout}"
    );
    assert_eq!(
        std::fs::read_dir(profile.path()).expect("profile").count(),
        0,
        "the profile was never touched"
    );
    assert_eq!(
        std::fs::read_dir(empty.path()).expect("cef root").count(),
        0,
        "nothing was installed"
    );
    // The first host serves on.
    let mut client = Client::connected(&daemon);
    client.create("https://a.test/");
}

fn stalled_clients_hold_up_neither_others_nor_the_exit() {
    let mut daemon = Daemon::start();
    let mut healthy = Client::connected(&daemon);
    let (page, _) = healthy.create("https://a.test/");
    let mut stallers: Vec<Client> = (0..3).map(|_| daemon.client()).collect();
    for staller in &mut stallers {
        staller.send(&json!({"op": "flood", "count": 6000}));
    }
    // While the stalled clients' replies pile up, the healthy one is served promptly.
    let started = Instant::now();
    for round in 0..10 {
        let url = format!("https://a.test/{round}");
        healthy.ok(json!({"op": "navigate", "page": page, "url": url}));
        healthy.wait("document_committed", json!({"url": url}));
    }
    let navigated = started.elapsed();
    assert!(
        navigated < Duration::from_secs(4),
        "ten round trips took {navigated:?}"
    );
    // Longer than one pass's sends and one stalled send together: frames flow past both.
    let window = FLUSH_BUDGET + WRITE_TIMEOUT + Duration::from_millis(450);
    let seen = healthy.ok(json!({"op": "frames", "page": page, "ms": window.as_millis()}));
    assert!(seen["frames"].as_u64() > Some(0), "frames flow: {seen}");
    assert_eq!(seen["torn"], json!(0), "no torn frames: {seen}");
    assert!(
        seen["width"].as_u64() > Some(0) && seen["height"].as_u64() > Some(0),
        "frames have a size: {seen}"
    );
    for staller in &mut stallers {
        let flooded = staller.reply();
        assert_eq!(flooded["ok"], json!(true), "flooded: {flooded}");
        assert!(flooded["sent"].as_u64() > Some(0), "it flooded: {flooded}");
    }
    // A fresh staller whose replies never drain, right before the exit.
    let mut late = daemon.client();
    let flooded = late.ok(json!({"op": "flood", "count": 300}));
    assert!(flooded["sent"].as_u64() > Some(0), "it flooded: {flooded}");
    assert!(daemon.running(), "the host survived its stalled clients");

    // The clock starts before the signal, so the exit's whole length counts.
    let exiting = Instant::now();
    daemon.terminate();
    healthy.wait(
        "page_closed",
        json!({"page": page, "reason": "host_shutdown"}),
    );
    wait_closed(&mut healthy, "host_exiting");
    let (status, _) = daemon.wait_exit_within(Duration::from_secs(3));
    let took = exiting.elapsed();
    assert!(status.success(), "a clean exit: {status}");
    assert!(
        took < Duration::from_millis(1500),
        "the exit is bounded: {took:?}"
    );
}

fn a_first_frame_replaced_shuts_the_host_down_after_its_sender_left() {
    let daemon = Daemon::start();
    let mut client = Client::connected(&daemon);
    let (page, _) = client.create("https://a.test/");
    let mut replacer = daemon.client();
    // Writes `SHUTDOWN` (`replaced`) and closes the connection at once.
    replacer.ok(json!({"op": "replace", "wait_ack": false}));
    replacer.exit();
    client.wait(
        "page_closed",
        json!({"page": page, "reason": "host_shutdown"}),
    );
    wait_closed(&mut client, "replaced");
    let dir = daemon.dir.clone();
    let status = daemon.wait_exit();
    assert!(status.success(), "replaced: a clean exit: {status}");
    assert!(!dir.join(ipc::SOCKET_FILE).exists(), "socket removed");
    assert!(
        !ipc::host_lock_is_held(&dir).expect("probe"),
        "lock released"
    );
    // The successor takes the directory at once.
    let successor = Daemon::spawn(&dir, &[], false).map_err(|(line, _)| line);
    assert!(
        successor.is_ok(),
        "a successor binds: {successor:?}",
        successor = successor.as_ref().err()
    );
}

fn a_replacing_client_that_waits_gets_the_ack() {
    let daemon = Daemon::start();
    let mut replacer = daemon.client();
    let reply = replacer.ok(json!({"op": "replace", "wait_ack": true}));
    assert_eq!(
        reply["ack"],
        json!({"type": "SHUTDOWN", "reason": "host_exiting"}),
        "acknowledged: {reply}"
    );
    let status = daemon.wait_exit();
    assert!(status.success(), "replaced: {status}");
}

fn sigterm_closes_pages_and_exits_cleanly() {
    let daemon = Daemon::start();
    let mut client = Client::connected(&daemon);
    let (page, _) = client.create("https://a.test/");
    daemon.terminate();
    client.wait(
        "page_closed",
        json!({"page": page, "reason": "host_shutdown"}),
    );
    wait_closed(&mut client, "host_exiting");
    let dir = daemon.dir.clone();
    let status = daemon.wait_exit();
    assert!(status.success(), "SIGTERM: a clean exit: {status}");
    assert!(!dir.join(ipc::SOCKET_FILE).exists(), "socket removed");
    assert!(
        !ipc::host_lock_is_held(&dir).expect("probe"),
        "lock released"
    );
}

fn the_host_keeps_logging_after_its_launcher_closed_the_pipes() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let mut daemon = Daemon::spawn(&dir, &[], true)
        .map_err(|(line, _)| line)
        .expect("READY");
    // The launcher reads up to READY, then closes both pipes (stdout already went with READY).
    drop(daemon.stderr.take());
    // Logged from a handshake thread: a refused client.
    let mut imposter = daemon.client();
    imposter.ok(json!({"op": "raw_hello", "channel": "release"}));
    let mut client = Client::connected(&daemon);
    client.create("https://a.test/");
    // Logged from the main thread on the way out.
    client.ok(json!({"op": "shutdown_host"}));
    let status = daemon.wait_exit();
    assert!(
        status.success(),
        "no write to a closed pipe ended the host: {status}"
    );
}

fn the_disconnect_grace_waits_for_a_client_and_a_client_cancels_it() {
    // Nobody ever comes: the host leaves after the grace.
    let daemon = Daemon::start_with(&["--disconnect-grace-ms", "300", "--idle-exit-ms", "0"]);
    let (status, took) = daemon.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "orphaned: a clean exit: {status}");
    assert!(
        took >= Duration::from_millis(200),
        "not before the grace: {took:?}"
    );

    // Commander's idle setting keeps a connected host warm even before its first page.
    let mut daemon = Daemon::start_with(&["--disconnect-grace-ms", "400", "--idle-exit-ms", "0"]);
    let client = Client::connected(&daemon);
    std::thread::sleep(Duration::from_millis(900));
    assert!(daemon.running(), "connected with zero pages");
    client.exit();
    let disconnected = Instant::now();
    let (status, _) = daemon.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "clean exit after disconnect: {status}");
    assert!(
        disconnected.elapsed() >= Duration::from_millis(250),
        "the empty host honors a fresh grace"
    );

    // A client within the grace cancels it, for as long as it stays.
    let mut daemon = Daemon::start_with(&["--disconnect-grace-ms", "400", "--idle-exit-ms", "0"]);
    let mut client = Client::connected(&daemon);
    let (page, _) = client.create("https://a.test/");
    std::thread::sleep(Duration::from_millis(900));
    assert!(daemon.running(), "a connected client keeps the host");
    // A client that leaves starts the grace again; one that returns in time cancels it.
    client.exit();
    std::thread::sleep(Duration::from_millis(150));
    assert!(daemon.running(), "within the grace");
    let mut back = Client::connected(&daemon);
    let attached = back.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(
        attached["role"],
        json!("controller"),
        "the page waited: {attached}"
    );
    std::thread::sleep(Duration::from_millis(600));
    assert!(daemon.running(), "the returning client cancelled the grace");
    back.exit();
    let started = Instant::now();
    let (status, _) = daemon.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "orphaned again: {status}");
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "after a fresh grace: {:?}",
        started.elapsed()
    );
}

fn the_idle_exit_waits_while_disconnected_and_fires_with_clients_and_no_page() {
    let mut daemon =
        Daemon::start_with(&["--disconnect-grace-ms", "3000", "--idle-exit-ms", "200"]);
    // No client and no page: only the grace runs, not the idle exit.
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        daemon.running(),
        "the idle exit waits while nobody is connected"
    );
    // A client with a page keeps it.
    let mut client = Client::connected(&daemon);
    let (page, epoch) = client.create("https://a.test/");
    std::thread::sleep(Duration::from_millis(600));
    assert!(daemon.running(), "a page keeps the host");
    // The last page closes: with a client connected and no page, the host leaves.
    client.raw(&ClientToHost::ClosePage {
        page: PageId(page),
        epoch: conn_web_proto::ControllerEpoch(epoch),
    });
    let started = Instant::now();
    wait_closed(&mut client, "host_exiting");
    let (status, _) = daemon.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "idle: a clean exit: {status}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "soon after the idle exit: {:?}",
        started.elapsed()
    );
}

fn an_unattached_page_is_evicted_while_clients_are_connected() {
    let mut daemon = Daemon::start_with(&["--disconnect-grace-ms", "400", "--idle-exit-ms", "0"]);
    let mut owner = Client::connected(&daemon);
    let (orphan, _) = owner.create("https://a.test/orphan");
    let (kept, _) = owner.create("https://a.test/kept");
    let mut watcher = Client::connected(&daemon);
    watcher.ok(json!({"op": "attach", "page": kept, "role": "observer"}));
    // The owner lets go of both pages but stays connected.
    owner.ok(json!({"op": "detach", "page": orphan}));
    owner.ok(json!({"op": "detach", "page": kept}));
    std::thread::sleep(Duration::from_millis(900));
    assert!(daemon.running(), "clients keep the host");
    let gone = owner.call(json!({"op": "attach", "page": orphan, "role": "controller"}));
    assert_eq!(
        gone,
        json!({"error": "rejected", "reason": "unknown_page"}),
        "the unattached page was closed"
    );
    let snapshot = watcher.snapshot(kept);
    assert_eq!(
        snapshot["url"],
        json!("https://a.test/kept"),
        "a watched page lives on"
    );
    // Reattached in time, a page is kept.
    let (third, _) = owner.create("https://a.test/third");
    owner.ok(json!({"op": "detach", "page": third}));
    std::thread::sleep(Duration::from_millis(150));
    owner.ok(json!({"op": "attach", "page": third, "role": "controller"}));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        owner.snapshot(third)["url"],
        json!("https://a.test/third"),
        "reattached before the grace"
    );
}

fn a_read_only_client_only_observes_through_a_read_only_ring() {
    let daemon = Daemon::start();
    let mut controller = Client::connected(&daemon);
    let (page, _) = controller.create("https://a.test/");
    let mut watcher = Client::connected(&daemon);
    watcher.ok(json!({"op": "read_only", "on": true}));
    let created = watcher.call(json!({"op": "create", "url": "https://b.test/"}));
    assert_eq!(
        created,
        json!({"error": "rejected", "reason": "not_controller"}),
        "no page creation"
    );
    let attached = watcher.call(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(
        attached,
        json!({"error": "rejected", "reason": "not_controller"}),
        "no controller attach"
    );
    watcher.ok(json!({"op": "shutdown_host"}));
    watcher.rejected("not_controller");
    let attached = watcher.ok(json!({"op": "attach", "page": page, "role": "observer"}));
    assert_eq!(
        attached["role"],
        json!("observer"),
        "attached as an observer"
    );
    let seen = watcher.ok(json!({"op": "frames", "page": page, "ms": 200}));
    assert!(
        seen["frames"].as_u64().unwrap_or(0) > 0,
        "live frames: {seen}"
    );
    // Its own view of control: nothing to drive.
    let promoted = watcher.call(json!({"op": "promote", "page": page}));
    assert_eq!(
        promoted,
        json!({"error": "rejected", "reason": "not_controller"}),
        "a read-only client cannot take control"
    );
    // Another process's raw observer gets an O_RDONLY descriptor it cannot map writable.
    let mut raw = daemon.client();
    let ring = raw.ok(json!({"op": "observe_raw", "page": page}));
    assert_eq!(
        ring["read_only"],
        json!(true),
        "an O_RDONLY descriptor: {ring}"
    );
    assert!(
        access_denied(&ring["writable_map_errno"]),
        "the ring cannot be mapped writable: {ring}"
    );
    assert_eq!(
        controller.snapshot(page)["controller_epoch"],
        json!(1),
        "control never moved"
    );
    // The host still runs and the controller still drives.
    controller.ok(json!({"op": "navigate", "page": page, "url": "https://c.test/"}));
    controller.wait("document_committed", json!({"url": "https://c.test/"}));
}

/// `EPERM` (1, what XNU's POSIX shared memory answers) or `EACCES` (13, POSIX's name for it).
fn access_denied(errno: &Value) -> bool {
    matches!(errno.as_i64(), Some(1 | 13))
}

fn a_sealed_handover_replays_each_input_once_across_a_crash() {
    let daemon = Daemon::start();
    let mut outgoing = Client::connected(&daemon);
    let (page, _) = outgoing.create("https://a.test/");
    outgoing.ok(json!({"op": "input", "page": page, "count": 2}));
    let edit = outgoing.ok(json!({"op": "edit", "page": page, "command": "paste"}));
    assert_eq!(
        edit["seq"],
        json!(3),
        "edit commands share the input sequence"
    );
    // A frameless view refuses an edit with its sequence number, and nothing advances.
    outgoing.ok(json!({
        "op": "cdp", "page": page, "method": "Stub.setFrameless", "params": {"frameless": true}
    }));
    let failed = outgoing.ok(json!({"op": "edit", "page": page, "command": "undo"}));
    outgoing.wait(
        "input_rejected",
        json!({"page": page, "seq": failed["seq"], "reason": "backend_failed"}),
    );
    outgoing.ok(json!({
        "op": "cdp", "page": page, "method": "Stub.setFrameless", "params": {"frameless": false}
    }));
    let sealed = outgoing.ok(json!({"op": "freeze", "page": page, "timeout_ms": WAIT_MS}));
    assert_eq!(sealed["through"], json!(3), "the last acknowledged input");
    let frozen = outgoing.call(json!({"op": "input", "page": page, "count": 1}));
    assert!(frozen["error"].is_string(), "frozen: {frozen}");

    // The first successor replays two inputs and crashes before finalizing.
    let mut first = Client::connected(&daemon);
    let attached = first.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(attached["epoch"], json!(2), "the first successor's epoch");
    outgoing.wait("control_revoked", json!({"page": page, "epoch": 2}));
    let state = first.stub_state(page);
    assert_eq!(state["barriers"], json!([3]), "every applied input fenced");
    assert_eq!(
        state["inputs"],
        json!(2),
        "two inputs applied before the seal"
    );
    for seq in 1..=2 {
        first.ok(json!({"op": "replay_input", "page": page, "nonce": 5, "seq": seq}));
    }
    first.wait("input_ack", json!({"page": page, "seq": 2}));
    assert_eq!(
        first.stub_state(page)["inputs"],
        json!(4),
        "both replays applied"
    );
    first.kill();

    // The second replays the whole handover: the two applied ids are no-ops.
    let mut second = Client::connected(&daemon);
    let attached = second.ok(json!({"op": "attach", "page": page, "role": "controller"}));
    assert_eq!(attached["epoch"], json!(3), "the second successor's epoch");
    for seq in 1..=3 {
        second.ok(json!({"op": "replay_input", "page": page, "nonce": 5, "seq": seq}));
    }
    second.wait("input_ack", json!({"page": page, "seq": 3}));
    assert_eq!(
        second.stub_state(page)["inputs"],
        json!(5),
        "only the third replay reached the engine"
    );
    second.ok(json!({"op": "finalize", "page": page, "nonce": 5}));
    second.ok(json!({"op": "replay_input", "page": page, "nonce": 5, "seq": 1}));
    second.wait("input_ack", json!({"page": page, "seq": 4}));
    assert_eq!(
        second.stub_state(page)["inputs"],
        json!(6),
        "a finalized handover replays nothing away"
    );
}

// ---------------------------------------------------------------------------------------------
// Payload bounds and the lifecycle log
// ---------------------------------------------------------------------------------------------

/// More than one IPC message holds.
const OVERSIZED: u64 = conn_web_proto::MAX_MESSAGE_BYTES as u64 + 512 * 1024;

fn oversized_page_payloads_are_bounded_and_never_evict_the_client() {
    let logs = tempfile::tempdir().expect("log dir");
    let log = logs.path().join("cef-host.log");
    let mut daemon = Daemon::start_with(&["--log-file", log.to_str().expect("utf-8 path")]);
    let mut client = Client::connected(&daemon);
    // Console lines reach the client only through a forwarding rule.
    let policy = PagePolicy {
        console: vec![conn_web_proto::ConsoleRule {
            levels: Vec::new(),
            origin: None,
            message_contains: None,
            action: conn_web_proto::ConsoleAction::Forward,
        }],
        ..PagePolicy::default()
    };
    let created = client.ok(json!({"op": "create", "url": "https://a.test/", "policy": policy}));
    let page = created["page"].as_u64().expect("page");
    let committed = client.ok(json!({"op": "wait_snapshot", "page": page,
                                     "match": {"origin": "https://a.test"}}));
    let document = committed["document"].as_u64().expect("document");
    client.ok(json!({"op": "cdp_subscribe", "page": page, "domains": ["Big"]}));

    // A script result too large for one message: its own request gets an exception.
    let js = client.ok(json!({"op": "js", "page": page, "document": document,
                              "origin": "https://a.test", "source": format!("stub:big:{OVERSIZED}")}));
    assert_eq!(
        js,
        json!({"outcome": "exception", "message": conn_cef_host::bounds::JS_TOO_LARGE}),
        "the oversized script result's own request gets an exception"
    );

    // A CDP result too large: its own request gets a -32000 error.
    let cdp = client.ok(
        json!({"op": "cdp", "page": page, "method": "Stub.bigResult",
                               "params": {"bytes": OVERSIZED}}),
    );
    assert_eq!(cdp["outcome"], json!("error"), "{cdp}");
    assert_eq!(cdp["code"], json!(-32000), "{cdp}");
    assert_eq!(
        cdp["message"],
        json!(conn_cef_host::bounds::CDP_TOO_LARGE),
        "{cdp}"
    );

    // CDP events with an oversized array and an oversized object: valid, bounded params.
    for (method, key, items) in [
        ("Big.array", "array_items", OVERSIZED / 4),
        ("Big.object", "object_items", OVERSIZED / 16),
    ] {
        client.ok(
            json!({"op": "cdp", "page": page, "method": "Stub.emitEvent",
                         "params": {"method": method, key: items}}),
        );
        let event = client.wait("cdp_event", json!({"method": method}));
        assert_eq!(
            event["params"],
            json!({"_truncated": true,
                   "reason": conn_cef_host::bounds::CDP_EVENT_TOO_LARGE}),
            "{method}"
        );
    }

    // A console flood of two-byte characters: cut on a character boundary, marked.
    client.ok(json!({"op": "cdp", "page": page, "method": "Stub.console",
                     "params": {"level": "info", "message": "\u{e9}", "repeat": OVERSIZED}}));
    let console = client.wait("console", json!({"page": page}));
    let text = console["message"].as_str().expect("console text");
    assert!(
        text.len() <= conn_cef_host::bounds::MAX_TEXT_BYTES,
        "{}",
        text.len()
    );
    assert!(
        text.ends_with(conn_cef_host::bounds::TRUNCATION_MARKER),
        "marked as cut"
    );
    assert!(
        text.trim_end_matches(conn_cef_host::bounds::TRUNCATION_MARKER)
            .chars()
            .all(|c| c == '\u{e9}'),
        "cut on a character boundary"
    );

    // An oversized prompt reaches its controller, cut, and can be answered.
    client.ok(
        json!({"op": "cdp", "page": page, "method": "Stub.openDialog",
                     "params": {"kind": "prompt", "message": "\u{fc}", "default_text": "d",
                                "repeat": OVERSIZED}}),
    );
    let dialog = client.wait("dialog", json!({"page": page}));
    for field in ["message", "default_text"] {
        let text = dialog["kind"][field].as_str().expect("dialog text");
        assert!(
            text.len() <= conn_cef_host::bounds::MAX_TEXT_BYTES,
            "{field}"
        );
        assert!(
            text.ends_with(conn_cef_host::bounds::TRUNCATION_MARKER),
            "{field}"
        );
    }
    let id = dialog["id"].as_u64().expect("dialog id");
    client.ok(json!({"op": "reply_dialog", "page": page, "id": id, "accept": false}));

    // The same connection still works.
    let ran = client
        .ok(json!({"op": "js", "page": page, "document": document, "origin": "https://a.test"}));
    assert_eq!(ran["outcome"], json!("value"), "{ran}");
    assert_eq!(
        client.call(json!({"op": "closed"})),
        json!({"open": true}),
        "the connection is still open"
    );
    assert!(client.snapshot(page).is_object(), "the page lives on");
    assert!(daemon.running(), "the host still serves");
    let text = std::fs::read_to_string(&log).expect("log");
    assert!(
        !text.contains("client_evicted"),
        "nobody was evicted:\n{text}"
    );
    client.ok(json!({"op": "shutdown_host"}));
    assert!(daemon.wait_exit().success(), "a clean exit");
}

/// The log's text once it contains `needle`, within the wait.
fn log_with(path: &Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "no {needle:?} in the log:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn the_log_file_records_the_lifecycle_without_urls() {
    use std::os::unix::fs::PermissionsExt as _;
    let logs = tempfile::tempdir().expect("log dir");
    let log = logs.path().join("cef-host.log");
    // A large log from an earlier host starts over.
    std::fs::write(&log, vec![b'x'; 300 * 1024]).expect("old log");
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let daemon = Daemon::start_with(&[
        "--log-file",
        log.to_str().expect("utf-8 path"),
        "--idle-exit-ms",
        "0",
    ]);
    let pid = daemon.pid();
    let starting = log_with(&log, "starting");
    assert!(!starting.contains("xxx"), "truncated at start:\n{starting}");
    assert!(
        starting.contains(&format!(
            "starting pid={pid} channel=dev backend=stub grace_ms=20000 idle_ms=off"
        )),
        "{starting}"
    );
    let mode = std::fs::metadata(&log).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the log stays private");

    // A client with a secret-bearing URL whose renderer dies, then leaves.
    let mut first = Client::connected(&daemon);
    let (page, _) = first.create("https://secret.test/path?token=hunter2");
    log_with(&log, "client_accepted conn_id=1 pid=");
    first.ok(json!({"op": "cdp", "page": page, "method": "Stub.crash", "params": {}}));
    log_with(
        &log,
        &format!("renderer_gone page_id={page} status=crashed"),
    );
    first.kill();
    log_with(&log, "client_gone conn_id=1 pid=");

    // A refused handshake, and a client that stops reading and is evicted.
    let mut imposter = daemon.client();
    imposter.ok(json!({"op": "raw_hello", "channel": "release"}));
    log_with(&log, "client_refused pid=");
    let mut stalled = daemon.client();
    stalled.ok(json!({"op": "flood", "count": 4000}));
    log_with(&log, "client_evicted conn_id=");

    let mut last = Client::connected(&daemon);
    last.ok(json!({"op": "shutdown_host"}));
    assert!(daemon.wait_exit().success(), "a clean exit");
    let text = log_with(&log, "exiting reason=shutdown_host pages=0 clients=");
    for secret in ["secret.test", "hunter2", "token", "https://"] {
        assert!(!text.contains(secret), "{secret} leaked:\n{text}");
    }
    for line in text.lines() {
        assert!(
            line.len() > 25 && line.as_bytes()[23] == b'Z',
            "UTC-stamped: {line}"
        );
    }
}

fn a_refused_log_file_leaves_the_host_serving_without_a_log() {
    use std::os::unix::fs::PermissionsExt as _;
    let logs = tempfile::tempdir().expect("log dir");
    let target = logs.path().join("elsewhere");
    std::fs::write(&target, b"keep").expect("target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let symlink = logs.path().join("symlink.log");
    std::os::unix::fs::symlink(&target, &symlink).expect("symlink");
    let hard = logs.path().join("hard.log");
    std::fs::hard_link(&target, &hard).expect("hard link");
    let open = logs.path().join("open.log");
    std::fs::write(&open, b"keep").expect("open");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    for path in [&symlink, &hard, &open] {
        let daemon = Daemon::start_with(&["--log-file", path.to_str().expect("utf-8 path")]);
        let mut client = Client::connected(&daemon);
        client.create("https://a.test/");
        client.ok(json!({"op": "shutdown_host"}));
        assert!(daemon.wait_exit().success(), "{}", path.display());
    }
    assert_eq!(
        std::fs::read(&target).expect("target"),
        b"keep",
        "never written through a link"
    );
    assert_eq!(
        std::fs::read(&open).expect("open"),
        b"keep",
        "an open-mode log is left alone"
    );
}
