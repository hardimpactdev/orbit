//! `/mcp` and the desktop Nodes relay across real processes: MCP stdio servers and a paired
//! broker connection outlive a killed shell, follow the shell that holds them, and every way a
//! session ends stops them, bounded and in parallel.

use super::relays::{
    attach_with, auth, call, kill_9, recv_where, request, spawn_shell, target, update,
};
use super::{
    BridgeSessionId, PanelServiceClient, RequestId, ServiceToShell, SessionConfig, SessionSnapshot,
    ShellToService, config, connect, create, options, scratch, shutdown, wait_gone,
};
use conn_mcp_client::servers::{McpServerDraft, McpTransport, new_mcp_server};
use conn_mcp_client::store::{McpServerStore, store_lock_path};
use conn_panel_service_proto::{
    CefHostIncarnation, ErrorCode, McpContextConfig, McpEditorScope, OrbitRoute,
};
use conn_web::ipc::{self, PeerRequirement, PeerRole};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::{
    Message, WebSocket,
    handshake::server::{Request, Response},
};

// ---------------------------------------------------------------------------------------------
// MCP helpers
// ---------------------------------------------------------------------------------------------

const OWNER: &str = "local:A";

/// The stdio fixture shared with `conn-mcp-client`'s own tests.
fn fixture_script() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../crates/conn-mcp-client/tests/fixtures/teardown_mcp_server.py"
    ))
}

/// `python3` by absolute path: the service resolves programs in the login shell's `PATH`.
fn python3() -> PathBuf {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("python3"))
        .find(|path| path.is_file())
        .expect("python3 on PATH")
}

fn stdio(id: &str, extra: &str) -> McpServerDraft {
    McpServerDraft {
        id: id.into(),
        name: id.to_uppercase(),
        transport: McpTransport::Stdio,
        command_line: format!(
            "{} -u {} {extra}",
            python3().display(),
            fixture_script().display()
        ),
        ..McpServerDraft::default()
    }
}

/// A saved-servers file with `servers` under `local:p` and one legacy server under `q`.
fn mcp_store(dir: &Path, servers: Vec<McpServerDraft>) -> PathBuf {
    let path = dir.join("mcp/mcp.json");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mcp dir");
    let mut store = McpServerStore::default();
    for server in servers {
        store.project_mut("local:p").add(server);
    }
    store.project_mut("q").add(new_mcp_server(None));
    store.write_to_file(&path).expect("store");
    path
}

fn mcp_context(project: &str, root: Option<&Path>, folder_bound: bool) -> McpContextConfig {
    McpContextConfig {
        owner_key: OWNER.into(),
        environment_id: Some("local".into()),
        thread_id: Some("t".into()),
        project_id: Some(project.into()),
        workspace_root: root.map(Path::to_path_buf),
        folder_bound,
        scope: McpEditorScope::Project(project.into()),
        linked: false,
        owner_environment: None,
    }
}

fn mcp_config(store: &Path, visible: bool) -> SessionConfig {
    let mut config = config(None);
    config.mcp_store_path = Some(store.to_path_buf());
    config.mcp_context = Some(mcp_context("local:p", None, false));
    config.mcp_editor_visible = visible;
    config
}

fn mcp(session: &SessionSnapshot, body: &Value) -> Value {
    let (status, reply) = call(session, "POST", "/mcp", body);
    assert_eq!(status, 200, "{reply}");
    reply
}

fn connect_server(session: &SessionSnapshot, server: &str) {
    let reply = mcp(
        session,
        &json!({"action": "connect", "projectKey": "local:p", "serverId": server}),
    );
    assert_eq!(reply["error"], Value::Null, "{server}: {reply}");
}

fn tool(session: &SessionSnapshot, server: &str, name: &str) -> String {
    let reply = mcp(
        session,
        &json!({"action": "call", "projectKey": "local:p", "serverId": server, "tool": name}),
    );
    assert_eq!(reply["error"], Value::Null, "{server} {name}: {reply}");
    let result = if reply["result"].get("result").is_some() {
        &reply["result"]["result"]
    } else {
        &reply["result"]
    };
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn edit(session: &SessionSnapshot, name: &str) -> Value {
    mcp(
        session,
        &json!({
            "action": "configureServer", "ownerKey": OWNER, "projectKey": "local:p",
            "change": {"op": "edit", "serverId": "a", "name": name}
        }),
    )
}

fn assign(session: &SessionSnapshot, confirm: bool) -> Value {
    mcp(
        session,
        &json!({"action": "assignLegacyServers", "ownerKey": OWNER, "projectKey": "local:q", "confirm": confirm}),
    )
}

fn pid_alive(pid: i32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn pids(dir: &Path) -> Vec<i32> {
    let mut pids: Vec<i32> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().to_string_lossy().parse().ok())
                .collect()
        })
        .unwrap_or_default();
    pids.sort_unstable();
    pids
}

/// Waits up to `limit` for every pid to be gone (exited and reaped); how long it took.
fn wait_pids_gone(pids: &[i32], limit: Duration) -> Duration {
    let started = Instant::now();
    while pids.iter().any(|pid| pid_alive(*pid)) {
        assert!(
            started.elapsed() < limit,
            "MCP servers still running: {:?}",
            pids.iter()
                .filter(|pid| pid_alive(**pid))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    started.elapsed()
}

fn send_ok(client: &mut PanelServiceClient, command: &ShellToService) -> SessionSnapshot {
    client.send(command).expect("send");
    match recv_where(client, Duration::from_secs(5), |m| {
        matches!(
            m,
            ServiceToShell::SessionAttached { .. } | ServiceToShell::Error { .. }
        )
    }) {
        ServiceToShell::SessionAttached { session, .. } => session,
        other => panic!("refused: {other:?}"),
    }
}

/// A raw `POST /mcp` on a thread: `None` when the bridge closed without an answer.
fn mcp_later(session: &SessionSnapshot, body: &Value) -> JoinHandle<Option<(u16, Value)>> {
    let session = session.clone();
    let bytes = serde_json::to_vec(body).expect("json");
    std::thread::spawn(move || {
        request(session.port, "POST", "/mcp", &auth(&session), &bytes)
            .map(|(status, body)| (status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    })
}

fn join_within<T>(handle: JoinHandle<T>, limit: Duration, what: &str) -> T {
    let started = Instant::now();
    while !handle.is_finished() {
        assert!(started.elapsed() < limit, "{what} did not end in {limit:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.join().expect("join")
}

/// Another process holding `flock(LOCK_EX)` on `path` until dropped.
struct LockHolder(Child);

impl LockHolder {
    fn lock(path: &Path) -> Self {
        let mut child = Command::new(python3())
            .args([
                "-c",
                "import fcntl, sys, time\n\
                 f = open(sys.argv[1], 'a')\n\
                 fcntl.flock(f, fcntl.LOCK_EX)\n\
                 print('locked', flush=True)\n\
                 time.sleep(3600)",
            ])
            .arg(path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("read");
        assert_eq!(line.trim(), "locked", "checks line.trim()");
        Self(child)
    }
}

impl Drop for LockHolder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Asks the service in `dir` to make way, as a replacing client does.
fn replace_service(dir: &Path) {
    let mut connection = ipc::connect(
        &options(dir).socket_dir,
        &PeerRequirement::for_role(PeerRole::PanelService),
    )
    .expect("connect");
    let frame =
        conn_panel_service_proto::encode_preamble(&conn_panel_service_proto::Preamble::Shutdown {
            reason: conn_panel_service_proto::ShutdownReason::Replaced,
        })
        .expect("encode");
    connection
        .send_raw_frame_until(&frame, Some(Instant::now() + Duration::from_secs(2)))
        .expect("send");
}

// ---------------------------------------------------------------------------------------------
// MCP scenarios
// ---------------------------------------------------------------------------------------------

pub(super) fn mcp_servers_survive_a_killed_shell_and_the_editor_follows_its_shell() {
    let dir = scratch();
    let pid_dir = dir.path().join("pids");
    std::fs::create_dir_all(&pid_dir).expect("pids");
    let plain = format!("--pid-dir {}", pid_dir.display());
    let store = mcp_store(dir.path(), vec![stdio("a", &plain), stdio("probe", "")]);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work");
    let work = std::fs::canonicalize(work).expect("canonical");
    let mut config = mcp_config(&store, true);
    config.mcp_context = Some(mcp_context("local:p", Some(&work), true));
    let (shell, service_pid, session) = spawn_shell(dir.path(), &config, "");
    let id = session.session_id;

    connect_server(&session, "a");
    let server_pid: i32 = tool(&session, "a", "pid").parse().expect("pid");
    assert_eq!(pids(&pid_dir), vec![server_pid], "one server");
    connect_server(&session, "probe");
    assert_eq!(
        tool(&session, "probe", "cwd"),
        work.display().to_string(),
        "bound folder"
    );
    assert_eq!(
        edit(&session, "Edited")["error"],
        Value::Null,
        "a visible editor saves"
    );

    // The shell dies: the server lives on, the page keeps using it, the editor is hidden.
    kill_9(shell);
    std::thread::sleep(Duration::from_millis(300));
    assert!(pid_alive(server_pid), "the server outlives the shell");
    assert_eq!(
        tool(&session, "a", "pid"),
        server_pid.to_string(),
        "same process"
    );
    let refused = edit(&session, "While detached");
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|e| e.contains("Open the MCP panel")),
        "hidden at once: {refused}"
    );

    // The next shell attaches: still hidden until it says otherwise.
    let mut client = connect(&options(dir.path()));
    assert_eq!(client.service_pid(), service_pid, "the same service");
    let attached = attach_with(&mut client, id, None);
    assert!(!attached.config.mcp_editor_visible, "authoritative: hidden");
    assert!(
        edit(&session, "Still hidden")["error"].is_string(),
        "checks edit(&session, 'Still hidden')['error'].is_string()"
    );
    let shown = send_ok(
        &mut client,
        &ShellToService::SetMcpEditorVisible {
            request_id: RequestId(50),
            session_id: id,
            visible: true,
        },
    );
    assert!(
        shown.config.mcp_editor_visible,
        "checks shown.config.mcp_editor_visible"
    );
    assert_eq!(
        edit(&session, "Edited again")["error"],
        Value::Null,
        "checks edit(&session, 'Edited again')['error']"
    );
    assert_eq!(
        tool(&session, "a", "pid"),
        server_pid.to_string(),
        "same process"
    );

    // A legacy assignment previewed under one shell cannot be confirmed after it is gone.
    send_ok(
        &mut client,
        &ShellToService::SetMcpContext {
            request_id: RequestId(51),
            session_id: id,
            context: Some(mcp_context("local:q", None, false)),
        },
    );
    assert_eq!(
        assign(&session, false)["result"]["count"],
        json!(1),
        "checks assign(&session, false)['result']['count']"
    );
    let mut next = connect(&options(dir.path()));
    let refused = assign(&session, true);
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|e| e.contains("no window holds it")),
        "refused while detached: {refused}"
    );
    attach_with(&mut next, id, None);
    assert_eq!(
        assign(&session, true)["error"],
        json!("Preview the assignment before confirming."),
        "the preview was cleared on supersession"
    );
    assert_eq!(
        assign(&session, false)["result"]["count"],
        json!(1),
        "checks assign(&session, false)['result']['count']"
    );
    assert_eq!(
        assign(&session, true)["result"]["assigned"],
        json!(true),
        "checks assign(&session, true)['result']['assigned']"
    );
    let saved = McpServerStore::load_from_file(&store).expect("store");
    assert!(saved.project("local:q").is_some(), "assigned");

    // The folder follows the shell's binding: none unless it is the project's own.
    for (folder_bound, expected_in_work) in [(false, false), (true, true)] {
        send_ok(
            &mut next,
            &ShellToService::SetMcpContext {
                request_id: RequestId(52),
                session_id: id,
                context: Some(mcp_context("local:p", Some(&work), folder_bound)),
            },
        );
        connect_server(&session, "probe");
        let cwd = tool(&session, "probe", "cwd");
        assert_eq!(
            cwd == work.display().to_string(),
            expected_in_work,
            "folder_bound {folder_bound}: {cwd}"
        );
    }
    assert_eq!(
        tool(&session, "a", "pid"),
        server_pid.to_string(),
        "same process"
    );

    // Commands for a session the shell does not hold are refused.
    drop(client);
    let mut third = connect(&options(dir.path()));
    third
        .send(&ShellToService::SetMcpEditorVisible {
            request_id: RequestId(53),
            session_id: id,
            visible: true,
        })
        .expect("send");
    match recv_where(&mut third, Duration::from_secs(5), |m| {
        matches!(m, ServiceToShell::Error { .. })
    }) {
        ServiceToShell::Error { code, .. } => {
            assert_eq!(code, Some(ErrorCode::NotAttached), "checks code")
        }
        other => panic!("{other:?}"),
    }
    drop(next);
    let gone = pids(&pid_dir);
    shutdown(third);
    wait_pids_gone(&gone, Duration::from_secs(5));
}

#[derive(Clone, Copy, Debug)]
enum Close {
    Requested,
    SwitchRevoked,
    GraceExpired,
    Shutdown,
    Replaced,
}

pub(super) fn every_close_path_stops_all_mcp_children_in_parallel() {
    for close in [
        Close::Requested,
        Close::SwitchRevoked,
        Close::GraceExpired,
        Close::Shutdown,
        Close::Replaced,
    ] {
        let dir = scratch();
        let pid_dir = dir.path().join("pids");
        std::fs::create_dir_all(&pid_dir).expect("pids");
        let plain = format!("--pid-dir {}", pid_dir.display());
        let stubborn = format!("{plain} --stall --ignore-term");
        let store = mcp_store(
            dir.path(),
            vec![
                stdio("a", &plain),
                stdio("b", &stubborn),
                stdio("c", &stubborn),
            ],
        );
        let mut options = options(dir.path());
        options.extra_args = vec![OsString::from("--disconnect-grace-ms"), "1000".into()];
        let mut shell = Some(connect(&options));
        let client = shell.as_mut().expect("shell");
        let service_pid = client.service_pid();
        let config = mcp_config(&store, false);
        let session = create(client, config.clone());
        for server in ["a", "b", "c"] {
            connect_server(&session, server);
        }
        let started = pids(&pid_dir);
        assert_eq!(started.len(), 3, "{close:?}: three servers");
        // `b` stops reading at its first call; the next, larger than the pipe, blocks its
        // writer on stdin.
        let mut waiting = Vec::new();
        for size in [1, 1 << 20] {
            let text = "x".repeat(size);
            waiting.push(mcp_later(
                &session,
                &json!({"action": "call", "projectKey": "local:p", "serverId": "b", "tool": "echo", "arguments": {"text": text}}),
            ));
            std::thread::sleep(Duration::from_millis(300));
        }
        assert!(
            waiting.iter().all(|w| !w.is_finished()),
            "{close:?}: blocked"
        );

        let begun = Instant::now();
        let client = shell.as_mut().expect("shell");
        match close {
            Close::Requested => {
                client
                    .send(&ShellToService::CloseSession {
                        request_id: RequestId(60),
                        session_id: session.session_id,
                    })
                    .expect("close");
                recv_where(client, Duration::from_secs(5), |m| {
                    matches!(m, ServiceToShell::SessionClosed { .. })
                });
            }
            Close::SwitchRevoked => {
                let mut off = config.clone();
                off.capabilities.api_send = false;
                assert!(
                    matches!(
                        update(client, session.session_id, off),
                        ServiceToShell::SessionAttached { .. }
                    ),
                    "checks matches!( update(client, session.session_id, off), Servic..."
                );
            }
            Close::GraceExpired => shell.take().expect("shell").detach(),
            Close::Shutdown => client.send(&ShellToService::ShutdownService).expect("send"),
            Close::Replaced => replace_service(dir.path()),
        }
        let took = begun.elapsed() + wait_pids_gone(&started, Duration::from_secs(10));
        // Two stubborn servers take ~4 s each (stdin closed, SIGTERM ignored, SIGKILL): in
        // parallel, not one after the other; the grace adds its second.
        assert!(
            took < Duration::from_secs(7),
            "{close:?}: parallel and bounded: {took:?}"
        );
        for waiter in waiting {
            let answer = join_within(waiter, Duration::from_secs(3), "a blocked call");
            if let Some((status, body)) = answer {
                assert!(
                    status != 200 || body["error"].is_string(),
                    "{close:?}: no success after the teardown: {status} {body}"
                );
            }
        }
        match close {
            Close::Requested | Close::SwitchRevoked => {
                if matches!(close, Close::SwitchRevoked) {
                    let (status, _) = call(&session, "POST", "/mcp", &json!({"action": "servers"}));
                    assert_eq!(status, 403, "no host without the switch");
                }
                shutdown(shell.take().expect("shell"));
            }
            Close::GraceExpired => {
                let mut client = connect(&options);
                assert_eq!(
                    client.service_pid(),
                    service_pid,
                    "checks client.service_pid()"
                );
                client
                    .send(&ShellToService::AttachSession {
                        request_id: RequestId(61),
                        session_id: session.session_id,
                        config: None,
                    })
                    .expect("attach");
                assert!(
                    matches!(
                        recv_where(&mut client, Duration::from_secs(5), |m| matches!(
                            m,
                            ServiceToShell::Error { .. } | ServiceToShell::SessionAttached { .. }
                        )),
                        ServiceToShell::Error { .. }
                    ),
                    "checks matches!( recv_where(&mut client, Duration::from_secs(5),..."
                );
                shutdown(client);
            }
            Close::Shutdown | Close::Replaced => {
                drop(shell);
                wait_gone(service_pid, Duration::from_secs(10));
            }
        }
    }
}

pub(super) fn a_waiting_mcp_write_never_stalls_revocation_or_the_exit() {
    for close in [Close::GraceExpired, Close::Shutdown, Close::Replaced] {
        let dir = scratch();
        let store = mcp_store(dir.path(), vec![stdio("a", "")]);
        let original = std::fs::read(&store).expect("bytes");
        let options = options(dir.path());
        let mut client = connect(&options);
        let service_pid = client.service_pid();
        let session = create(&mut client, mcp_config(&store, true));
        let mut client = Some(client);
        let holder = LockHolder::lock(&store_lock_path(&store).expect("lock path"));
        let waiting = mcp_later(
            &session,
            &json!({
                "action": "configureServer", "ownerKey": OWNER, "projectKey": "local:p",
                "change": {"op": "edit", "serverId": "a", "name": "Stale"}
            }),
        );
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            !waiting.is_finished(),
            "{close:?}: the write waits for the lock"
        );
        let begun = Instant::now();
        match close {
            // The shell goes away: the editor's authority ends with it.
            Close::GraceExpired => client.take().expect("shell").detach(),
            Close::Shutdown => client
                .as_mut()
                .expect("shell")
                .send(&ShellToService::ShutdownService)
                .expect("send"),
            Close::Replaced => replace_service(dir.path()),
            Close::Requested | Close::SwitchRevoked => unreachable!(),
        }
        let answer = join_within(waiting, Duration::from_secs(2), "the waiting write");
        if let Some((status, body)) = answer {
            assert!(
                status != 200 || body["error"].is_string(),
                "{close:?}: nothing saved: {status} {body}"
            );
        }
        if matches!(close, Close::Shutdown | Close::Replaced) {
            wait_gone(service_pid, Duration::from_secs(3));
            assert!(
                begun.elapsed() < Duration::from_secs(4),
                "{close:?}: the exit never waits for the other writer's lock"
            );
        }
        drop(holder);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            std::fs::read(&store).expect("bytes"),
            original,
            "{close:?}: no stale write"
        );
        drop(client);
        if matches!(close, Close::GraceExpired) {
            shutdown(connect(&options));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Nodes helpers
// ---------------------------------------------------------------------------------------------

const ROUTE: (u64, u64) = (31, 502);
const TARGET: &str = r#"{"projectId":31,"instanceId":502}"#;

fn nodes_config(origin: &str) -> SessionConfig {
    let mut config = config(None);
    config.mounted_origin = Some(origin.into());
    config.nodes_route = OrbitRoute::new(ROUTE.0, ROUTE.1);
    config.context_key = Some("ctx-1".into());
    config.upstream_key = Some("up-1".into());
    config
}

/// A Nodes control call with `origin` as the page's `Origin`.
fn nodes(
    session: &SessionSnapshot,
    origin: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, Value) {
    let origin = origin.map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
    let headers = format!("{}{origin}", auth(session));
    let (status, body) = request(
        session.port,
        method,
        &format!("/api/desktop-nodes/{path}"),
        &headers,
        body.as_bytes(),
    )
    .expect("an answer");
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn status(session: &SessionSnapshot, origin: &str) -> Value {
    let (code, body) = nodes(session, Some(origin), "GET", "status", "");
    assert_eq!(code, 200, "{body}");
    body
}

fn wait_status(session: &SessionSnapshot, origin: &str, state: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = status(session, origin);
        if now["state"] == state {
            return now;
        }
        assert!(Instant::now() < deadline, "never {state}: {now}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn gesture(session_id: BridgeSessionId, input_monotonic_ms: u64) -> ShellToService {
    ShellToService::NotifyNodesUserInput {
        session_id,
        input_monotonic_ms,
    }
}

/// Sends `command` through the shell process `shell`.
fn tell(shell: &mut Child, command: &ShellToService) {
    let stdin = shell.stdin.as_mut().expect("stdin");
    writeln!(stdin, "{}", serde_json::to_string(command).expect("json")).expect("write");
    stdin.flush().expect("flush");
}

/// A broker on loopback, accepting the relay's WebSocket.
struct Broker {
    listener: TcpListener,
}

/// One accepted broker connection, its request path and `Origin`.
struct Accepted {
    socket: WebSocket<TcpStream>,
    path: String,
    origin: Option<String>,
}

impl Broker {
    fn bind() -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        (Self { listener }, format!("http://127.0.0.1:{port}"))
    }

    fn raw(&self) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking");
                    stream
                        .set_read_timeout(Some(Duration::from_secs(15)))
                        .expect("timeout");
                    return stream;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "the relay never dialed");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("accept: {err}"),
            }
        }
    }

    fn accept(&self) -> Accepted {
        let stream = self.raw();
        let mut path = String::new();
        let mut origin = None;
        #[expect(
            clippy::result_large_err,
            reason = "the handshake callback's error type is tungstenite's"
        )]
        let socket = tokio_tungstenite::tungstenite::accept_hdr(
            stream,
            |request: &Request, response: Response| {
                path = request.uri().path().to_owned();
                origin = request
                    .headers()
                    .get("origin")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                Ok(response)
            },
        )
        .expect("handshake");
        Accepted {
            socket,
            path,
            origin,
        }
    }
}

impl Accepted {
    fn send(&mut self, value: &Value) {
        self.socket
            .send(Message::text(value.to_string()))
            .expect("broker send");
    }

    /// The next text message; `None` once the relay closed the connection.
    fn recv(&mut self) -> Option<Value> {
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => {
                    return Some(serde_json::from_str(text.as_str()).expect("json"));
                }
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                Ok(Message::Binary(_)) => panic!("binary from the relay"),
                Ok(Message::Close(_)) | Err(_) => return None,
            }
        }
    }

    /// The relay ends the connection: a `detach` then the close, or the close alone.
    fn ended(&mut self) {
        match self.recv() {
            None => {}
            Some(message) => {
                assert_eq!(message, json!({"type": "detach"}), "detach");
                assert_eq!(self.recv(), None, "then the close");
            }
        }
    }
}

/// Selects the route with a browser, accepts the relay's connection and pairs it; the
/// selection's input must already be recorded.
fn pair(session: &SessionSnapshot, broker: &Broker, origin: &str) -> Accepted {
    let browser = uuid::Uuid::new_v4();
    let body = json!({"projectId": ROUTE.0, "instanceId": ROUTE.1, "browserId": browser});
    let (code, selected) = nodes(session, Some(origin), "POST", "select", &body.to_string());
    assert_eq!(code, 200, "{selected}");
    assert_eq!(selected["state"], "connecting", "checks selected['state']");
    let mut broker = broker.accept();
    assert_eq!(broker.path, "/__conn/nodes-v1", "the fixed broker path");
    assert_eq!(
        broker.origin.as_deref(),
        Some(session.base_url().as_str()),
        "the bridge's own ephemeral origin, exactly"
    );
    let desktop = uuid::Uuid::new_v4();
    broker.send(&json!({"type": "hello", "id": desktop}));
    assert_eq!(
        broker.recv(),
        Some(json!({"type": "offer", "browser": browser})),
        "checks broker.recv()"
    );
    broker.send(&json!({"type": "ready"}));
    broker.send(&json!({"type": "ping"}));
    assert_eq!(
        broker.recv(),
        Some(json!({"type": "pong"})),
        "checks broker.recv()"
    );
    let ready = wait_status(session, origin, "ready");
    assert_eq!(ready["desktop"], json!(desktop), "checks ready['desktop']");
    broker
}

fn now_ms() -> u64 {
    conn_web::monotonic_clock_ms()
}

// ---------------------------------------------------------------------------------------------
// Nodes scenarios
// ---------------------------------------------------------------------------------------------

pub(super) fn the_nodes_relay_pairs_keeps_its_lease_across_a_killed_shell_and_is_revoked() {
    let dir = scratch();
    let rows = json!({"data": [{"name": "n1", "status": "online"}, {"name": "n2", "agent": {"state": "busy"}}]});
    let gateway = target(
        Duration::ZERO,
        "200 OK",
        "Content-Type: application/json\r\n",
        rows.to_string().into_bytes(),
    );
    let gateway_args = format!("--test-nodes-url http://127.0.0.1:{gateway}/api/v1/nodes");
    let (broker, origin) = Broker::bind();
    let config = nodes_config(&origin);
    let (mut shell, service_pid, session) = spawn_shell(dir.path(), &config, &gateway_args);
    let id = session.session_id;

    // The mounted origin, explicitly.
    let (code, body) = nodes(&session, None, "GET", "status", "");
    assert_eq!(
        (code, body),
        (403, json!({"error": "Mounted panel origin required"})),
        "checks (code, body)"
    );
    let (code, _) = nodes(&session, Some("https://other.test"), "GET", "status", "");
    assert_eq!(code, 403, "another origin");
    assert_eq!(
        status(&session, &origin),
        json!({"state": "detached", "selectionId": null, "browser": null, "desktop": null, "reason": null, "receipt": null}),
        "checks status(&session, &origin)"
    );
    // No input, then input whose notice came late: the window runs from the input.
    let (code, body) = nodes(&session, Some(&origin), "POST", "select", TARGET);
    assert_eq!(
        (code, body),
        (403, json!({"error": "Select a target in the panel"})),
        "checks (code, body)"
    );
    tell(&mut shell, &gesture(id, now_ms() - 4_800));
    std::thread::sleep(Duration::from_millis(400));
    let (code, _) = nodes(&session, Some(&origin), "POST", "select", TARGET);
    assert_eq!(code, 403, "5 s after the input, however late its notice");
    // Bodies over 512 bytes are refused.
    let padded = format!(
        r#"{{"projectId":31,"instanceId":502,"pad":"{}"}}"#,
        "x".repeat(512)
    );
    let (code, _) = nodes(&session, Some(&origin), "POST", "select", &padded);
    assert_eq!(code, 413, "checks code");

    // Fresh input pairs once.
    tell(&mut shell, &gesture(id, now_ms()));
    std::thread::sleep(Duration::from_millis(200));
    let mut paired = pair(&session, &broker, &origin);
    let (code, _) = nodes(&session, Some(&origin), "POST", "select", TARGET);
    assert_eq!(code, 403, "single use");

    // The shell dies; the broker keeps the lease with pings well past 8 s, and reads.
    kill_9(shell);
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_secs(2));
        paired.send(&json!({"type": "ping"}));
        assert_eq!(
            paired.recv(),
            Some(json!({"type": "pong"})),
            "the lease holds"
        );
    }
    assert_eq!(
        status(&session, &origin)["state"],
        "ready",
        "checks status(&session, &origin)['state']"
    );
    let read = uuid::Uuid::new_v4();
    paired.send(&json!({"type": "read", "id": read}));
    assert_eq!(
        paired.recv(),
        Some(json!({"type": "result", "id": read, "rows": [
            {"name": "n1", "state": "online"}, {"name": "n2", "state": "busy"}
        ]})),
        "checks paired.recv()"
    );
    assert_eq!(
        status(&session, &origin)["receipt"]["count"],
        json!(2),
        "checks status(&session, &origin)['receipt']['count']"
    );

    // A new shell attaches with another context: the selection is revoked.
    let mut client = connect(&options(dir.path()));
    assert_eq!(
        client.service_pid(),
        service_pid,
        "checks client.service_pid()"
    );
    let mut moved = config;
    moved.context_key = Some("ctx-2".into());
    attach_with(&mut client, id, Some(moved.clone()));
    paired.ended();
    assert_eq!(
        wait_status(&session, &origin, "detached")["reason"],
        "Panel context changed",
        "checks wait_status(&session, &origin, 'detached')['reason']"
    );

    // Another upstream, the same origin and route: revoked too.
    client.send(&gesture(id, now_ms())).expect("gesture");
    std::thread::sleep(Duration::from_millis(100));
    let mut paired = pair(&session, &broker, &origin);
    moved.upstream_key = Some("up-2".into());
    update(&mut client, id, moved.clone());
    paired.ended();
    assert_eq!(
        wait_status(&session, &origin, "detached")["reason"],
        "Panel context changed",
        "checks wait_status(&session, &origin, 'detached')['reason']"
    );

    // `RevokeNodes`, and its reason.
    client.send(&gesture(id, now_ms())).expect("gesture");
    std::thread::sleep(Duration::from_millis(100));
    let mut paired = pair(&session, &broker, &origin);
    client
        .send(&ShellToService::RevokeNodes {
            session_id: id,
            reason: "Panel closed".into(),
        })
        .expect("revoke");
    paired.ended();
    assert_eq!(
        wait_status(&session, &origin, "detached")["reason"],
        "Panel closed",
        "checks wait_status(&session, &origin, 'detached')['reason']"
    );

    // A broker message over 512 bytes ends the connection.
    client.send(&gesture(id, now_ms())).expect("gesture");
    std::thread::sleep(Duration::from_millis(100));
    let mut paired = pair(&session, &broker, &origin);
    paired.send(&json!({"type": "ping", "pad": "x".repeat(600)}));
    assert_eq!(paired.recv(), None, "closed");
    wait_status(&session, &origin, "detached");

    // Losing the switch revokes the relay and its routes.
    client.send(&gesture(id, now_ms())).expect("gesture");
    std::thread::sleep(Duration::from_millis(100));
    let mut paired = pair(&session, &broker, &origin);
    let mut off = moved.clone();
    off.capabilities.api_send = false;
    update(&mut client, id, off);
    paired.ended();
    let (code, body) = nodes(&session, Some(&origin), "GET", "status", "");
    assert_eq!(
        (code, body),
        (403, json!({"error": "Nodes relay grant required"})),
        "checks (code, body)"
    );

    // Input for a session this shell does not hold is refused.
    update(&mut client, id, moved);
    let mut next = connect(&options(dir.path()));
    next.send(&gesture(id, now_ms())).expect("gesture");
    match recv_where(&mut next, Duration::from_secs(5), |m| {
        matches!(m, ServiceToShell::Error { .. })
    }) {
        ServiceToShell::Error { code, .. } => {
            assert_eq!(code, Some(ErrorCode::NotAttached), "checks code")
        }
        other => panic!("{other:?}"),
    }
    let (code, _) = nodes(&session, Some(&origin), "POST", "select", TARGET);
    assert_eq!(code, 403, "no input was recorded");

    // The exit ends a paired connection.
    attach_with(&mut next, id, None);
    next.send(&gesture(id, now_ms())).expect("gesture");
    std::thread::sleep(Duration::from_millis(100));
    let mut paired = pair(&session, &broker, &origin);
    drop(client);
    shutdown(next);
    paired.ended();
}

/// The crash window: a shell records a navigation with `UpdateSession` and dies before it can
/// send `RevokeNodes`. The service revoked the old document's lease in the same handler that
/// recorded the new navigation, so no paired connection survives with new metadata.
pub(super) fn an_update_that_records_a_navigation_revokes_the_nodes_lease_atomically() {
    let dir = scratch();
    let (broker, origin) = Broker::bind();
    let mut config = nodes_config(&origin);
    config.cef_page_id = Some(1);
    config.cef_document_id = Some(5);
    config.cef_nav_seq = Some(1);
    config.cef_host_incarnation = Some(CefHostIncarnation {
        pid: 4242,
        start_time_us: 7,
    });
    let (mut shell, service_pid, session) = spawn_shell(dir.path(), &config, "");
    let id = session.session_id;
    tell(&mut shell, &gesture(id, now_ms()));
    std::thread::sleep(Duration::from_millis(200));
    let mut paired = pair(&session, &broker, &origin);

    // Unchanged metadata keeps the lease.
    tell(
        &mut shell,
        &ShellToService::UpdateSession {
            request_id: RequestId(70),
            session_id: id,
            config: config.clone(),
        },
    );
    std::thread::sleep(Duration::from_millis(200));
    paired.send(&json!({"type": "ping"}));
    assert_eq!(
        paired.recv(),
        Some(json!({"type": "pong"})),
        "an unchanged (document, nav_seq) keeps the lease"
    );

    // The page navigated: the shell records it and is killed before any `RevokeNodes`.
    let mut navigated = config;
    navigated.cef_document_id = Some(6);
    navigated.cef_nav_seq = Some(2);
    tell(
        &mut shell,
        &ShellToService::UpdateSession {
            request_id: RequestId(71),
            session_id: id,
            config: navigated,
        },
    );
    std::thread::sleep(Duration::from_millis(300));
    kill_9(shell);
    paired.ended();
    assert_eq!(
        wait_status(&session, &origin, "detached")["reason"],
        "Panel navigated",
        "revoked by the update itself"
    );
    // The next shell finds the new metadata recorded: the update and the revocation were one.
    let mut client = connect(&options(dir.path()));
    assert_eq!(client.service_pid(), service_pid, "the same service");
    let attached = attach_with(&mut client, id, None);
    assert_eq!(attached.config.cef_document_id, Some(6), "the new document");
    assert_eq!(attached.config.cef_nav_seq, Some(2), "the new navigation");
    shutdown(client);
}

pub(super) fn the_nodes_relay_dials_wss_for_an_https_origin() {
    let dir = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let origin = format!("https://127.0.0.1:{port}");
    let mut client = connect(&options(dir.path()));
    let session = create(&mut client, nodes_config(&origin));
    client
        .send(&gesture(session.session_id, now_ms()))
        .expect("gesture");
    std::thread::sleep(Duration::from_millis(100));
    let body =
        json!({"projectId": ROUTE.0, "instanceId": ROUTE.1, "browserId": uuid::Uuid::new_v4()});
    let (code, selected) = nodes(&session, Some(&origin), "POST", "select", &body.to_string());
    assert_eq!(code, 200, "{selected}");
    let (mut stream, _) = listener
        .accept()
        .expect("the relay dials the origin's port");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut hello = [0_u8; 3];
    stream.read_exact(&mut hello).expect("client hello");
    assert_eq!(&hello[..2], &[0x16, 0x03], "a TLS handshake: wss, not ws");
    drop(stream);
    assert_eq!(
        wait_status(&session, &origin, "detached")["reason"],
        "Desktop connection failed",
        "checks wait_status(&session, &origin, 'detached')['reason']"
    );
    shutdown(client);
}
