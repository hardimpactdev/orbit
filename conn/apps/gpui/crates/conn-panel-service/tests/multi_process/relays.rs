//! The relays across real processes: `/api/send`, `/api/requests`, `/conn/events` and the
//! forwarded `/conn/*` requests against real service daemons and real shells.

use super::{
    BridgeSessionId, ClientError, PanelServiceClient, RequestId, SERVICE, SERVICES, ServiceToShell,
    SessionConfig, SessionSnapshot, ShellToService, alive, config, connect, create, options,
    scratch, service_args, shutdown, start_direct, wait_gone, within,
};
use conn_panel_service_proto::{
    ErrorCode, ForwardKind, ForwardOutcome, ForwardedRequestId, OrbitTasksStatus, Preamble,
    RequestsScopeConfig, ShutdownReason, SseEvent, SseEventName, decode_preamble, encode_preamble,
};
use conn_web::ipc::{self, PeerRequirement, PeerRole, ReadLimit};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// One HTTP request with a body; the status and the body. `None` when nothing answered.
pub(super) fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> Option<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("timeout");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(body).ok()?;
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let status = std::str::from_utf8(&answer[..end])
        .ok()?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()?;
    Some((status, answer[end + 4..].to_vec()))
}

pub(super) fn auth(session: &SessionSnapshot) -> String {
    format!("Authorization: Bearer {}\r\n", session.bearer_token)
}

/// A JSON call: its status and JSON body.
pub(super) fn call(
    session: &SessionSnapshot,
    method: &str,
    path: &str,
    body: &Value,
) -> (u16, Value) {
    call_with(session, method, path, "", body)
}

pub(super) fn call_with(
    session: &SessionSnapshot,
    method: &str,
    path: &str,
    headers: &str,
    body: &Value,
) -> (u16, Value) {
    let bytes = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(body).expect("json")
    };
    let headers = format!("{}{headers}", auth(session));
    let (status, answer) =
        request(session.port, method, path, &headers, &bytes).expect("an answer");
    let value = serde_json::from_slice(&answer).unwrap_or(Value::Null);
    (status, value)
}

/// The same call on a thread.
pub(super) fn call_later(
    session: &SessionSnapshot,
    method: &'static str,
    path: &'static str,
    body: Value,
) -> JoinHandle<(u16, Value)> {
    let session = session.clone();
    std::thread::spawn(move || call(&session, method, path, &body))
}

fn rpc(method: &str) -> Value {
    json!({ "method": method, "payload": {} })
}

/// The next message `keep` accepts, skipping others, within `limit`.
pub(super) fn recv_where(
    client: &mut PanelServiceClient,
    limit: Duration,
    keep: impl Fn(&ServiceToShell) -> bool,
) -> ServiceToShell {
    let deadline = Instant::now() + limit;
    loop {
        match client.recv(ReadLimit::new(deadline, None)) {
            Ok(message) if keep(&message) => return message,
            Ok(_) => {}
            Err(err) => panic!("no expected message: {err}"),
        }
    }
}

/// Asserts no message `forbidden` accepts arrives for `quiet`.
pub(super) fn assert_quiet(
    client: &mut PanelServiceClient,
    quiet: Duration,
    forbidden: impl Fn(&ServiceToShell) -> bool,
) {
    let deadline = Instant::now() + quiet;
    loop {
        match client.recv(ReadLimit::new(deadline, None)) {
            Ok(message) => assert!(!forbidden(&message), "unexpected: {message:?}"),
            Err(ClientError::TimedOut(_)) => return,
            Err(err) => panic!("the shell lost the service: {err}"),
        }
    }
}

fn is_forward(message: &ServiceToShell) -> bool {
    matches!(message, ServiceToShell::ForwardRequest { .. })
}

fn forward_id(message: &ServiceToShell) -> ForwardedRequestId {
    match message {
        ServiceToShell::ForwardRequest { forward_id, .. } => *forward_id,
        other => panic!("not a forward: {other:?}"),
    }
}

fn reply(client: &mut PanelServiceClient, forward_id: ForwardedRequestId, outcome: ForwardOutcome) {
    client
        .send(&ShellToService::ForwardReply {
            forward_id,
            outcome,
        })
        .expect("reply");
}

pub(super) fn attach_with(
    client: &mut PanelServiceClient,
    session_id: BridgeSessionId,
    config: Option<SessionConfig>,
) -> SessionSnapshot {
    client
        .send(&ShellToService::AttachSession {
            request_id: RequestId(40),
            session_id,
            config,
        })
        .expect("attach");
    match recv_where(client, Duration::from_secs(5), |m| {
        matches!(
            m,
            ServiceToShell::SessionAttached { .. } | ServiceToShell::Error { .. }
        )
    }) {
        ServiceToShell::SessionAttached { session, .. } => session,
        other => panic!("not attached: {other:?}"),
    }
}

pub(super) fn update(
    client: &mut PanelServiceClient,
    session_id: BridgeSessionId,
    config: SessionConfig,
) -> ServiceToShell {
    client
        .send(&ShellToService::UpdateSession {
            request_id: RequestId(41),
            session_id,
            config,
        })
        .expect("update");
    recv_where(client, Duration::from_secs(5), |m| {
        matches!(
            m,
            ServiceToShell::SessionAttached { .. } | ServiceToShell::Error { .. }
        )
    })
}

/// Keep the replacing client connected through peer authentication and admission.
/// A successful send alone can leave a closed socket queued for the daemon to accept.
pub(super) fn replace_service(dir: &Path, deadline: Instant) {
    let mut connection = ipc::connect(
        &options(dir).socket_dir,
        &PeerRequirement::for_role(PeerRole::PanelService),
    )
    .expect("connect to the service being replaced");
    let frame = encode_preamble(&Preamble::Shutdown {
        reason: ShutdownReason::Replaced,
    })
    .expect("encode replacement");
    connection
        .send_raw_frame_until(&frame, Some(deadline))
        .expect("send replacement");
    let reply = connection
        .recv_raw_frame_limited(ReadLimit::new(deadline, None))
        .expect("receive replacement acknowledgement");
    assert_eq!(
        decode_preamble::<Preamble>(&reply).expect("decode replacement acknowledgement"),
        Preamble::Shutdown {
            reason: ShutdownReason::ServiceExiting,
        },
        "the service acknowledged replacement"
    );
}

/// A shell process that creates a session with `config`, then waits to be killed.
pub(super) fn spawn_shell(
    dir: &Path,
    config: &SessionConfig,
    args: &str,
) -> (Child, u32, SessionSnapshot) {
    let mut command = Command::new(std::env::current_exe().expect("exe"));
    command
        .env(super::ROLE_ENV, "shell")
        .env(super::DIR_ENV, dir)
        .env(super::ROOT_ENV, dir)
        .env(
            super::CONFIG_ENV,
            serde_json::to_string(config).expect("json"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if !args.is_empty() {
        command.env("CONN_PANEL_SERVICE_TEST_ARGS", args);
    }
    let mut shell = command.spawn().expect("shell");
    let mut line = String::new();
    BufReader::new(shell.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("line");
    let (pid, json) = line.trim().split_once(' ').expect("pid and session");
    let pid: u32 = pid.parse().expect("pid");
    SERVICES.lock().expect("services").push(pid);
    (shell, pid, serde_json::from_str(json).expect("session"))
}

pub(super) fn kill_9(mut shell: Child) {
    shell.kill().expect("SIGKILL");
    let _ = shell.wait();
}

/// A target answering every request after `delay` with `status`, `headers` and `body`.
pub(super) fn target(
    delay: Duration,
    status: &'static str,
    headers: &'static str,
    body: Vec<u8>,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut chunk = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                std::thread::sleep(delay);
                // An empty body echoes the request head.
                let body = if body.is_empty() { head } else { body };
                let answer = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes());
                let _ = stream.write_all(&body);
            });
        }
    });
    port
}

pub(super) fn send_body(url: &str) -> Value {
    json!({ "method": "GET", "url": url, "headers": [], "body": null })
}

/// An open `/conn/events` stream.
struct Events {
    stream: TcpStream,
    buf: Vec<u8>,
    head_seen: bool,
}

impl Events {
    fn open(session: &SessionSnapshot) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", session.port)).expect("connect");
        let head = format!(
            "GET /conn/events HTTP/1.1\r\nHost: x\r\n{}\r\n",
            auth(session)
        );
        stream.write_all(head.as_bytes()).expect("write");
        Self {
            stream,
            buf: Vec::new(),
            head_seen: false,
        }
    }

    /// The next event within `limit`; `None` when the stream ended or nothing came.
    fn next(&mut self, limit: Duration) -> Option<(String, Value)> {
        let deadline = Instant::now() + limit;
        loop {
            if !self.head_seen
                && let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let head = String::from_utf8_lossy(&self.buf[..end]).into_owned();
                assert!(head.starts_with("HTTP/1.1 200"), "admitted: {head}");
                self.buf.drain(..end + 4);
                self.head_seen = true;
            }
            if self.head_seen
                && let Some(end) = self.buf.windows(2).position(|w| w == b"\n\n")
            {
                let block = String::from_utf8_lossy(&self.buf[..end]).into_owned();
                self.buf.drain(..end + 2);
                if let Some((name, data)) = block.split_once('\n')
                    && let (Some(name), Some(data)) =
                        (name.strip_prefix("event: "), data.strip_prefix("data: "))
                {
                    return Some((name.to_owned(), serde_json::from_str(data).expect("data")));
                }
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            self.stream.set_read_timeout(Some(left)).expect("timeout");
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(_) => return None,
            }
        }
    }

    /// Whether the service ended the stream within `limit`.
    fn ended(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            self.stream.set_read_timeout(Some(left)).expect("timeout");
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return false,
                Err(_) => return true,
            }
        }
    }
}

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

pub(super) fn bridged(upstream: &str) -> SessionConfig {
    let mut config = config(None);
    config.upstream_key = Some(upstream.into());
    config.context_key = Some("ctx-1".into());
    config
}

pub(super) fn store_config(root: &Path, environment: &str, project: &str) -> SessionConfig {
    let mut config = config(None);
    config.registration_id = Some("api-addon".into());
    config.requests_store_trusted = true;
    config.requests_store_root = Some(root.to_path_buf());
    config.requests_scope = Some(RequestsScopeConfig {
        environment: environment.into(),
        project: project.into(),
        primary: false,
    });
    config
}

// ---------------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------------

pub(super) fn older_services_are_replaced_by_a_v6_client() {
    assert_eq!(
        conn_panel_service_proto::PANEL_SERVICE_PROTOCOL_VERSION,
        6,
        "this client speaks v6"
    );
    for version in ["1", "2", "3", "4", "5"] {
        let dir = scratch();
        let mut old = start_direct(
            Path::new(SERVICE),
            &service_args(dir.path(), &["--test-protocol-version", version]),
        );
        let old_pid = old.id();
        let client = connect(&options(dir.path()));
        assert_ne!(
            client.service_pid(),
            old_pid,
            "a v6 service replaces v{version}"
        );
        let status = old
            .wait_timeout(Duration::from_secs(10))
            .expect("wait")
            .unwrap_or_else(|| panic!("the v{version} service exited"));
        assert!(status.success(), "v{version} replaced cleanly: {status}");
        shutdown(client);
    }
}

pub(super) fn api_send_survives_a_killed_shell_and_observations_follow_their_owner() {
    let dir = scratch();
    let root = dir.path().join("store");
    std::fs::create_dir_all(&root).expect("root");
    let mut observing = store_config(&root, "env-a", "p1");
    observing.observe_api_responses = true;
    observing.context_key = Some("ctx-1".into());
    let (shell, service_pid, session) = spawn_shell(dir.path(), &observing, "");

    // 20 MiB of invalid UTF-8 and control bytes, answered slowly.
    let raw: Vec<u8> = (0..20 * 1024 * 1024)
        .map(|i: usize| [0x00, 0xff, 0x1f, b'"', b'\\', 0xc3][i % 6])
        .collect();
    let expected = String::from_utf8_lossy(&raw).into_owned();
    let slow = target(
        Duration::from_millis(1500),
        "200 OK",
        "Content-Type: text/plain\r\n",
        raw,
    );
    let url = format!("http://127.0.0.1:{slow}/slow");
    let pending = call_later(&session, "POST", "/api/send", send_body(&url));
    std::thread::sleep(Duration::from_millis(300));
    kill_9(shell);
    let (status, answer) = pending.join().expect("join");
    assert_eq!(status, 200, "the in-flight /api/send outlived its shell");
    assert_eq!(answer["status"], 200, "the target's answer");
    assert_eq!(
        answer["body"].as_str().map(str::len),
        Some(expected.len()),
        "the whole body"
    );
    assert!(alive(service_pid), "the service lives on");

    // An attached observer of a response without toolbar headers gets nothing: the 20 MiB body
    // stays with the page.
    let mut client = connect(&options(dir.path()));
    attach_with(&mut client, session.session_id, None);
    let (status, answer) = call(&session, "POST", "/api/send", &send_body(&url));
    assert_eq!(status, 200, "answered");
    assert!(
        answer["body"].as_str() == Some(expected.as_str()),
        "the page gets the body byte for byte"
    );
    assert_quiet(&mut client, Duration::from_millis(800), |m| {
        matches!(m, ServiceToShell::ApiResponseObserved { .. })
    });

    // A toolbar response is observed by its metadata alone, whatever its body's size.
    let raw: Vec<u8> = (0..20 * 1024 * 1024)
        .map(|i: usize| [0x00, 0xff, 0x1f, b'"', b'\\', 0xc3][i % 6])
        .collect();
    let toolbar = target(
        Duration::from_millis(1500),
        "200 OK",
        "Content-Type: text/plain\r\nx-toolbar: e30=\r\n",
        raw,
    );
    let url = format!("http://127.0.0.1:{toolbar}/toolbar");
    let pending = call_later(&session, "POST", "/api/send", send_body(&url));
    let observed = recv_where(&mut client, Duration::from_secs(20), |m| {
        matches!(m, ServiceToShell::ApiResponseObserved { .. })
    });
    let (status, answer) = pending.join().expect("join");
    assert_eq!(status, 200, "answered");
    assert!(
        answer["body"].as_str() == Some(expected.as_str()),
        "the page still gets the whole body byte for byte"
    );
    match observed {
        ServiceToShell::ApiResponseObserved {
            session_id,
            method,
            response,
            ..
        } => {
            assert_eq!(session_id, session.session_id, "its session");
            assert_eq!(method, "GET", "method");
            assert!(
                response
                    .headers
                    .iter()
                    .any(|h| h.name.eq_ignore_ascii_case("x-toolbar") && h.value == "e30="),
                "the toolbar header"
            );
            assert_eq!(Some(response.size), answer["size"].as_u64(), "its size");
            assert_eq!(response.size, 20 * 1024 * 1024, "the target's size");
            assert!(response.body.is_empty(), "no body crosses IPC");
        }
        other => panic!("{other:?}"),
    }

    // The context changes while a request runs: the page gets its answer, the shell nothing.
    let pending = call_later(&session, "POST", "/api/send", send_body(&url));
    std::thread::sleep(Duration::from_millis(300));
    let mut moved = observing;
    moved.context_key = Some("ctx-2".into());
    assert!(
        matches!(
            update(&mut client, session.session_id, moved.clone()),
            ServiceToShell::SessionAttached { .. }
        ),
        "updated"
    );
    assert_eq!(pending.join().expect("join").0, 200, "still answered");
    assert_quiet(&mut client, Duration::from_millis(800), |m| {
        matches!(m, ServiceToShell::ApiResponseObserved { .. })
    });

    // Another page origin than the requests origin is never observed either.
    let mut mounted = moved;
    mounted.mounted_origin = Some("http://localhost:5173".into());
    update(&mut client, session.session_id, mounted);
    let (status, _) = call_with(
        &session,
        "POST",
        "/api/send",
        "Origin: http://localhost:5173\r\n",
        &send_body(&url),
    );
    assert_eq!(status, 200, "served to the mounted origin");
    assert_quiet(&mut client, Duration::from_millis(500), |m| {
        matches!(m, ServiceToShell::ApiResponseObserved { .. })
    });
    shutdown(client);
    wait_gone(service_pid, Duration::from_secs(10));
}

pub(super) fn a_burst_of_api_observations_never_evicts_the_shell() {
    let dir = scratch();
    let root = dir.path().join("store");
    std::fs::create_dir_all(&root).expect("root");
    let mut observing = store_config(&root, "env-a", "p1");
    observing.observe_api_responses = true;
    let mut client = connect(&options(dir.path()));
    let session = create(&mut client, observing);
    // Toolbar responses: only those are observed, so only they can fill the shell's queue.
    let echo = target(
        Duration::ZERO,
        "200 OK",
        "x-toolbar-summary: e30=\r\n",
        vec![b'o'; 4096],
    );
    let url = format!("http://127.0.0.1:{echo}/burst");

    // The shell reads slowly while the page sends until the unread notices are twice what the
    // shell's queue holds (far fewer than a queue's worth fit in the socket). It never stops
    // reading for as long as the write timeout, so the burst may take as long as the machine needs.
    let deadline = Instant::now() + Duration::from_secs(60);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let burst: Vec<JoinHandle<()>> = (0..16)
        .map(|_| {
            let session = session.clone();
            let url = url.clone();
            let stop = std::sync::Arc::clone(&stop);
            let completed = std::sync::Arc::clone(&completed);
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    let (status, _) = call(&session, "POST", "/api/send", &send_body(&url));
                    assert_eq!(status, 200, "the page is served throughout");
                    completed.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
            })
        })
        .collect();
    let mut observed = 0usize;
    loop {
        let sent = completed.load(std::sync::atomic::Ordering::Acquire);
        if sent > observed + 2 * super::OUTBOUND_QUEUE {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the burst never outran the queue ({observed}/{sent})"
        );
        match client.recv(super::within(5)) {
            Ok(ServiceToShell::ApiResponseObserved { .. }) => observed += 1,
            Ok(other) => panic!("unexpected: {other:?}"),
            Err(err) => panic!("the shell was evicted after {observed} notices: {err}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    for thread in burst {
        thread.join().expect("burst");
    }
    let completed = completed.load(std::sync::atomic::Ordering::Acquire);

    // Reading at full speed: what was queued arrives, the overflow was dropped, the shell stayed.
    loop {
        match client.recv(ReadLimit::new(
            Instant::now() + Duration::from_millis(700),
            None,
        )) {
            Ok(ServiceToShell::ApiResponseObserved { .. }) => observed += 1,
            Ok(other) => panic!("unexpected: {other:?}"),
            Err(ClientError::TimedOut(_)) => break,
            Err(err) => panic!("the shell was evicted after {observed} notices: {err}"),
        }
    }
    assert!(
        observed < completed,
        "the overflow was dropped ({observed}/{completed})"
    );
    // Still the active shell: it is answered and observes the next response.
    attach_with(&mut client, session.session_id, None);
    let (status, _) = call(&session, "POST", "/api/send", &send_body(&url));
    assert_eq!(status, 200, "answered after the burst");
    recv_where(&mut client, Duration::from_secs(5), |m| {
        matches!(m, ServiceToShell::ApiResponseObserved { .. })
    });
    shutdown(client);
}

pub(super) fn api_send_screens_the_hub_and_never_follows_redirects() {
    let dir = scratch();
    let mut options = options(dir.path());
    // The Hub is `hub.invalid` at 127.0.0.1: every loopback target is a Hub request.
    options.extra_args = [
        "--test-hub-url",
        "https://hub.invalid",
        "--test-hub-address",
        "127.0.0.1",
    ]
    .map(OsString::from)
    .to_vec();
    let mut client = connect(&options);
    let session = create(&mut client, config(None));

    let echo = target(Duration::ZERO, "200 OK", "", Vec::new());
    let (status, answer) = call(
        &session,
        "POST",
        "/api/send",
        &send_body(&format!("http://127.0.0.1:{echo}/API/v1//github/./token")),
    );
    assert_eq!(status, 403, "a Hub credential endpoint: {answer}");

    let headed = json!({
        "method": "GET",
        "url": format!("http://127.0.0.1:{echo}/fine"),
        "headers": [{"name": "X-Forwarded-For", "value": "1.2.3.4"}, {"name": "X-Kept", "value": "1"}],
        "body": null,
    });
    let (status, answer) = call(&session, "POST", "/api/send", &headed);
    assert_eq!(status, 200, "another Hub path is relayed");
    let echoed = answer["body"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        !echoed.contains("x-forwarded-for"),
        "routing headers dropped: {echoed}"
    );
    assert!(echoed.contains("x-kept: 1"), "others kept: {echoed}");

    // A name that resolves to a Hub address is refused right before the connection.
    let (status, answer) = call(
        &session,
        "POST",
        "/api/send",
        &send_body(&format!("http://localhost:{echo}/x")),
    );
    assert_eq!(status, 200, "answered");
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|e| e.contains("Orbit Hub")),
        "refused by the resolver: {answer}"
    );

    let redirect = target(
        Duration::ZERO,
        "307 Temporary Redirect",
        "Location: http://127.0.0.1:9/next\r\n",
        b"moved".to_vec(),
    );
    let (status, answer) = call(
        &session,
        "POST",
        "/api/send",
        &send_body(&format!("http://127.0.0.1:{redirect}/r")),
    );
    assert_eq!(
        (status, answer["status"].clone()),
        (200, json!(307)),
        "not followed"
    );
    shutdown(client);
}

pub(super) fn saved_requests_scopes_sessions_and_close_waits() {
    let dir = scratch();
    let root = dir.path().join("store");
    std::fs::create_dir_all(&root).expect("root");
    let mut client = connect(&options(dir.path()));
    let first = create(&mut client, store_config(&root, "env-a", "p"));
    let request = |id: &str| json!({"id": id, "method": "GET", "url": format!("http://{id}.test"), "headers": [], "body": ""});
    let (status, read) = call(&first, "GET", "/api/requests", &Value::Null);
    assert_eq!(
        (status, read),
        (200, json!({"scope": "p", "project": null})),
        "empty"
    );
    let save =
        |id: &str| json!({"scope": "p", "project": {"requests": [request(id)], "selectedId": id}});
    assert_eq!(
        call(&first, "POST", "/api/requests", &save("a")).0,
        200,
        "saved"
    );
    assert!(
        root.join("api-requests.json").exists(),
        "the API Client's store"
    );

    // Env B for the same raw project id: not on this session.
    client
        .send(&ShellToService::UpdateRequestsScope {
            request_id: RequestId(50),
            session_id: first.session_id,
            scope: Some(RequestsScopeConfig {
                environment: "env-b".into(),
                project: "p".into(),
                primary: false,
            }),
        })
        .expect("scope");
    match recv_where(&mut client, Duration::from_secs(5), |m| {
        matches!(
            m,
            ServiceToShell::Error { .. } | ServiceToShell::SessionAttached { .. }
        )
    }) {
        ServiceToShell::Error { code, .. } => {
            assert_eq!(code, Some(ErrorCode::RequestsScopeAmbiguous), "ambiguous");
        }
        other => panic!("{other:?}"),
    }
    // A fresh session (a fresh bearer) for env B, at a remote registered origin.
    let mut remote = store_config(&root, "env-b", "p");
    remote.is_remote = true;
    remote.mounted_origin = Some("https://panel.test".into());
    remote.requests_origin = Some("https://panel.test".into());
    let second = create(&mut client, remote);
    let origin = "Origin: https://panel.test\r\n";
    let (status, read) = call_with(&second, "GET", "/api/requests", origin, &Value::Null);
    assert_eq!(
        (status, read["project"].clone()),
        (200, Value::Null),
        "env B is its own bucket"
    );
    // The env-A page's late save, after env B's read: it lands in env A, never in env B.
    assert_eq!(
        call(&first, "POST", "/api/requests", &save("late")).0,
        200,
        "env A still"
    );
    let (_, read) = call_with(&second, "GET", "/api/requests", origin, &Value::Null);
    assert_eq!(read["project"], Value::Null, "env B untouched");
    let (_, read) = call(&first, "GET", "/api/requests", &Value::Null);
    let ids: Vec<&str> = read["project"]["requests"]
        .as_array()
        .expect("requests")
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert!(ids.contains(&"late"), "env A holds the late save: {ids:?}");
    let other = json!({"scope": "q", "project": {"requests": []}});
    assert_eq!(
        call(&first, "POST", "/api/requests", &other).0,
        409,
        "not held"
    );
    let (status, _) = call_with(
        &second,
        "GET",
        "/api/requests",
        "Origin: http://localhost:1\r\n",
        &Value::Null,
    );
    assert_eq!(status, 403, "another origin");
    let plain = create(&mut client, config(None));
    assert_eq!(
        call(&plain, "GET", "/api/requests", &Value::Null).0,
        404,
        "no store"
    );

    // Closing: the first page used its store; the plain one did not.
    for (session, used) in [(&first, true), (&plain, false)] {
        client
            .send(&ShellToService::BeginRequestsClose {
                request_id: RequestId(51),
                session_id: session.session_id,
            })
            .expect("begin");
        match recv_where(&mut client, Duration::from_secs(5), |m| {
            matches!(m, ServiceToShell::RequestsCloseBegun { .. })
        }) {
            ServiceToShell::RequestsCloseBegun {
                session_id,
                used: got,
                ..
            } => assert_eq!((session_id, got), (session.session_id, used), "used"),
            other => panic!("{other:?}"),
        }
    }
    // A read on the same store waits for the closing page, until its session closes.
    let started = Instant::now();
    let waiting = {
        std::thread::spawn(move || {
            call_with(
                &second,
                "GET",
                "/api/requests",
                "Origin: https://panel.test\r\n",
                &Value::Null,
            )
        })
    };
    std::thread::sleep(Duration::from_millis(500));
    assert!(!waiting.is_finished(), "waits for the closing page");
    // The closing page still saves: its listener stays open.
    assert_eq!(
        call(&first, "POST", "/api/requests", &save("final")).0,
        200,
        "last save"
    );
    client
        .send(&ShellToService::CloseSession {
            request_id: RequestId(52),
            session_id: first.session_id,
        })
        .expect("close");
    assert_eq!(waiting.join().expect("join").0, 200, "then reads");
    assert!(
        started.elapsed() < Duration::from_millis(2400),
        "released by the close, not the bound: {:?}",
        started.elapsed()
    );
    shutdown(client);
}

/// Holds the store's cross-process lock from this process.
fn hold_store_lock(root: &Path) -> std::fs::File {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("api-requests.json.lock"))
        .expect("lock file");
    lock.lock().expect("lock");
    lock
}

pub(super) fn a_held_store_lock_blocks_only_its_store_and_never_the_exit() {
    for replaced in [false, true] {
        let dir = scratch();
        let root = dir.path().join("store");
        std::fs::create_dir_all(&root).expect("root");
        let root = std::fs::canonicalize(root).expect("canonical");
        let mut client = connect(&options(dir.path()));
        let pid = client.service_pid();
        let mut config = store_config(&root, "env-a", "p");
        config.upstream_key = Some("u".into());
        let session = create(&mut client, config);
        let lock = hold_store_lock(&root);
        // Never answered: the service exits under it.
        let blocked = {
            let session = session.clone();
            std::thread::spawn(move || {
                request(session.port, "GET", "/api/requests", &auth(&session), b"")
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!blocked.is_finished(), "the store read waits for the lock");

        // Everything else stays responsive.
        let started = Instant::now();
        assert_eq!(super::health(&session), Some(200), "health");
        let mut events = Events::open(&session);
        assert!(
            events.next(Duration::from_secs(2)).is_some(),
            "an event stream"
        );
        let pending = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
        let forward = recv_where(&mut client, Duration::from_secs(2), is_forward);
        reply(
            &mut client,
            forward_id(&forward),
            ForwardOutcome::Ok { result: json!(1) },
        );
        assert_eq!(pending.join().expect("join").0, 200, "a forwarded call");
        assert!(started.elapsed() < Duration::from_secs(2), "promptly");

        let started = Instant::now();
        if replaced {
            replace_service(dir.path(), started + Duration::from_secs(2));
            drop(client);
            wait_gone(pid, Duration::from_secs(6));
        } else {
            client.shutdown(within(10)).expect("shutdown");
            wait_gone(pid, Duration::from_secs(6));
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the exit did not wait for the lock ({}): {:?}",
            if replaced { "replaced" } else { "shutdown" },
            started.elapsed()
        );
        drop(lock);
        assert!(
            blocked.join().expect("join").is_none(),
            "the blocked read ended with the service"
        );
    }
}

pub(super) fn event_streams_survive_a_killed_shell_and_recover_on_attach() {
    let dir = scratch();
    let mut one = bridged("u1");
    one.upstream_connected = true;
    one.orbit_tasks_status = OrbitTasksStatus::Live;
    let (shell, pid, first) = spawn_shell(dir.path(), &one, "");
    let mut events = Events::open(&first);
    let initial: Vec<(String, Value)> = (0..2)
        .map(|_| events.next(Duration::from_secs(5)).expect("initial"))
        .collect();
    assert_eq!(
        initial,
        [
            ("connection".to_owned(), json!({"connected": true})),
            ("orbit.tasks.status".to_owned(), json!({"status": "live"})),
        ],
        "the snapshot"
    );
    kill_9(shell);
    assert!(
        events.next(Duration::from_millis(500)).is_none(),
        "held open, quiet"
    );
    assert!(alive(pid), "the service lives on");

    let mut client = connect(&options(dir.path()));
    let mut now = one;
    now.upstream_connected = false;
    attach_with(&mut client, first.session_id, Some(now.clone()));
    let recovery: Vec<(String, Value)> = (0..4)
        .map(|_| events.next(Duration::from_secs(5)).expect("recovery"))
        .collect();
    assert_eq!(
        names(&recovery),
        [
            "connection",
            "orbit.tasks.status",
            "orbit.tasks.invalidation",
            "orbit.pull_requests.invalidation"
        ],
        "the recovery snapshot"
    );
    assert_eq!(recovery[0].1, json!({"connected": false}), "the state now");
    assert_eq!(recovery[2].1, json!({"kind": "list"}), "reload the list");

    // Broadcasts reach only their upstream; pushes only their session.
    let second = create(&mut client, bridged("u2"));
    let mut other = Events::open(&second);
    assert_eq!(
        names(&[
            other.next(Duration::from_secs(5)).expect("1"),
            other.next(Duration::from_secs(5)).expect("2")
        ]),
        ["connection", "orbit.tasks.status"],
        "its snapshot"
    );
    let event = |name, n: u64| SseEvent {
        name,
        data: json!({ "n": n }),
    };
    client
        .send(&ShellToService::BroadcastSseEvent {
            upstream_key: "u1".into(),
            event: event(SseEventName::PullRequestsRefresh, 1),
        })
        .expect("broadcast");
    client
        .send(&ShellToService::PushSseEvent {
            session_id: second.session_id,
            event: event(SseEventName::OrchestrationShell, 2),
        })
        .expect("push");
    assert_eq!(
        events.next(Duration::from_secs(5)),
        Some(("pullRequests.refresh".to_owned(), json!({"n": 1}))),
        "u1 gets its broadcast"
    );
    assert_eq!(
        other.next(Duration::from_secs(5)),
        Some(("orchestration.shell".to_owned(), json!({"n": 2}))),
        "u2 gets its push, never u1's broadcast first"
    );
    assert!(
        events.next(Duration::from_millis(300)).is_none(),
        "u1 never sees u2's push"
    );

    // `UpdateSession` revoking the switch ends the stream; a reconnect is refused.
    let mut revoked = now;
    revoked.capabilities.api_send = false;
    update(&mut client, first.session_id, revoked);
    assert!(events.ended(Duration::from_secs(5)), "revoked by an update");
    let (status, _) = call(&first, "GET", "/conn/events", &Value::Null);
    assert_eq!(status, 403, "admission re-checked");

    // `AttachSession` with a revoking configuration does the same.
    let mut next = connect(&options(dir.path()));
    let mut off = bridged("u2");
    off.capabilities.api_send = false;
    attach_with(&mut next, second.session_id, Some(off));
    assert!(other.ended(Duration::from_secs(5)), "revoked by an attach");
    drop(client);
    shutdown(next);
}

/// The two events a new stream starts with: whether the owner is connected, and the Orbit status.
fn starts_with(session: &SessionSnapshot) -> (bool, String) {
    let mut events = Events::open(session);
    let mut next = |name: &str| {
        let (told, data) = events.next(Duration::from_secs(5)).expect("initial");
        assert_eq!(told, name, "in this order");
        data
    };
    let connected = next("connection")["connected"].as_bool().expect("bool");
    let status = next("orbit.tasks.status")["status"].clone();
    (connected, status.as_str().expect("status").to_owned())
}

/// The follower connects after the session was made, loses the Hub and finds it again. A page
/// that reloads, or opens its stream again, starts with the status of that moment.
pub(super) fn a_new_event_stream_starts_with_what_was_pushed_before_it() {
    const PAGE: &str = "https://mission-control.test";
    let dir = scratch();
    let mut made = bridged("u1");
    made.is_remote = true;
    made.mounted_origin = Some(PAGE.into());
    made.orbit_tasks_status = OrbitTasksStatus::Connecting;
    let mut client = connect(&options(dir.path()));
    let session = create(&mut client, made.clone());
    let mut open = Events::open(&session);
    for name in ["connection", "orbit.tasks.status"] {
        let (told, _) = open.next(Duration::from_secs(5)).expect("initial");
        assert_eq!(told, name, "in this order");
    }
    assert_eq!(
        starts_with(&session),
        (false, "connecting".to_owned()),
        "as made"
    );

    let told = |status: &str| SseEvent {
        name: SseEventName::OrbitTasksStatus,
        data: json!({ "status": status }),
    };
    for status in ["live", "polling", "live"] {
        client
            .send(&ShellToService::PushSseEvent {
                session_id: session.session_id,
                event: told(status),
            })
            .expect("push");
        // The page that was there hears it once; whoever comes after it starts with it.
        assert_eq!(
            open.next(Duration::from_secs(5)),
            Some(("orbit.tasks.status".to_owned(), json!({ "status": status }))),
            "the open stream"
        );
        assert_eq!(
            starts_with(&session),
            (false, status.to_owned()),
            "a new stream"
        );
    }

    // A broadcast is no different, and what is no status is not taken for one.
    for (event, wanted) in [(told("polling"), "polling"), (told("offline"), "polling")] {
        let data = event.data.clone();
        client
            .send(&ShellToService::BroadcastSseEvent {
                upstream_key: "u1".into(),
                event,
            })
            .expect("broadcast");
        let (_, told) = open.next(Duration::from_secs(5)).expect("told");
        assert_eq!(told, data, "the open stream");
        assert_eq!(starts_with(&session).1, wanted, "a new stream");
    }

    // The configuration still decides when it changes, and a shell that takes the session over
    // as it is finds the status that was pushed last.
    let mut now = made;
    now.upstream_connected = true;
    now.orbit_tasks_status = OrbitTasksStatus::Live;
    update(&mut client, session.session_id, now.clone());
    assert_eq!(
        starts_with(&session),
        (true, "live".to_owned()),
        "configured"
    );
    client
        .send(&ShellToService::PushSseEvent {
            session_id: session.session_id,
            event: told("polling"),
        })
        .expect("push");
    let mut next = connect(&options(dir.path()));
    let taken = attach_with(&mut next, session.session_id, None);
    assert_eq!(
        taken.config.orbit_tasks_status,
        OrbitTasksStatus::Polling,
        "taken over"
    );
    assert_eq!(
        starts_with(&session),
        (true, "polling".to_owned()),
        "taken over"
    );

    // The status is only for the page: another origin, another token and a page whose switch was
    // taken get none of it.
    let events = |headers: &str| {
        let (status, body) =
            request(session.port, "GET", "/conn/events", headers, &[]).expect("an answer");
        (status, String::from_utf8_lossy(&body).contains("polling"))
    };
    let bearer = auth(&session);
    for origin in ["https://evil.test", "http://127.0.0.1:9", "null"] {
        let headers = format!("{bearer}Origin: {origin}\r\n");
        assert_eq!(events(&headers), (403, false), "{origin}");
    }
    let forged = format!(
        "Authorization: Bearer {}\r\nOrigin: {PAGE}\r\n",
        "0".repeat(64)
    );
    assert_eq!(events(&forged), (401, false), "another token");
    now.capabilities.api_send = false;
    update(&mut next, session.session_id, now);
    next.send(&ShellToService::PushSseEvent {
        session_id: session.session_id,
        event: told("live"),
    })
    .expect("push");
    let own = format!("{bearer}Origin: {PAGE}\r\n");
    assert_eq!(events(&own), (403, false), "revoked");
    drop(client);
    shutdown(next);
}

/// The network goes away under a kept connection, and the Hub with it. Once they are back the
/// page's next read is answered: same service, same session, same token.
pub(super) fn a_hub_read_answers_again_after_an_outage_on_the_same_bridge() {
    /// Serves one connection: answers `answers` requests on it, then stays silent until it closes.
    fn serve(listener: &TcpListener, answers: usize) {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut chunk = [0u8; 4096];
        for _ in 0..answers {
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => head.extend_from_slice(&chunk[..n]),
                }
            }
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            stream.write_all(answer).expect("answer");
        }
        while matches!(stream.read(&mut chunk), Ok(n) if n > 0) {}
    }

    let dir = scratch();
    let mut client = connect(&options(dir.path()));
    let session = create(&mut client, bridged("u1"));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let read = || {
        let mut body = send_body(&format!("http://{address}/api/v1/nodes"));
        body["timeoutMs"] = json!(1000);
        let (status, answer) = call(&session, "POST", "/api/send", &body);
        assert_eq!(status, 200, "the bridge itself answers");
        answer
    };

    // The first connection is kept, and dead by the second read.
    let server = std::thread::spawn(move || {
        serve(&listener, 1);
        listener
    });
    assert_eq!(read()["body"], "ok", "before the outage");
    assert_eq!(
        read()["error"],
        "The request timed out.",
        "a dead connection"
    );
    // Nobody is there at all.
    drop(server.join().expect("the silent server"));
    assert!(read()["error"].is_string(), "the Hub is away");
    // It is back at its address.
    let listener = TcpListener::bind(address).expect("bind again");
    let server = std::thread::spawn(move || serve(&listener, 1));
    let answer = read();
    assert_eq!(answer["error"], Value::Null, "answered again");
    assert_eq!(answer["body"], "ok", "answered again");
    shutdown(client);
    server.join().expect("the server");
}

pub(super) fn the_grace_queue_rechecks_and_bounds_waiting_requests() {
    let dir = scratch();
    let mut options = options(dir.path());
    options.extra_args = ["--rpc-grace-ms", "1200", "--rpc-grace-capacity", "2"]
        .map(OsString::from)
        .to_vec();
    let mut a = connect(&options);
    let config = bridged("u1");
    let session = create(&mut a, config.clone());

    // Waiting through a restart: the next shell runs it once it attaches the same context.
    drop(a);
    let queued = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
    std::thread::sleep(Duration::from_millis(200));
    let mut b = connect(&options);
    attach_with(&mut b, session.session_id, None);
    let forward = recv_where(&mut b, Duration::from_secs(2), is_forward);
    match &forward {
        ServiceToShell::ForwardRequest {
            upstream_key,
            context_key,
            request,
            ..
        } => {
            assert_eq!(upstream_key.as_deref(), Some("u1"), "its upstream");
            assert_eq!(context_key.as_deref(), Some("ctx-1"), "its context");
            assert!(matches!(request, ForwardKind::Rpc { .. }), "the call");
        }
        other => panic!("{other:?}"),
    }
    reply(
        &mut b,
        forward_id(&forward),
        ForwardOutcome::Ok { result: json!([1]) },
    );
    assert_eq!(
        queued.join().expect("join"),
        (200, json!({"ok": true, "result": [1]})),
        "ran after the attach"
    );

    // The same context with another upstream: refused, never dispatched.
    let mut c = connect(&options);
    let queued = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
    std::thread::sleep(Duration::from_millis(200));
    let mut moved = config.clone();
    moved.upstream_key = Some("u2".into());
    attach_with(&mut c, session.session_id, Some(moved.clone()));
    let (status, body) = queued.join().expect("join");
    assert_eq!(
        (status, body["kind"].clone()),
        (409, json!("context_changed")),
        "{body}"
    );
    assert_quiet(&mut c, Duration::from_millis(300), is_forward);

    // The same upstream under another context (the panel changed threads while its link was
    // down): the attachment's configuration applies before the queue runs, so it is refused.
    let mut c2 = connect(&options);
    let queued = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
    std::thread::sleep(Duration::from_millis(200));
    let mut retargeted = moved;
    retargeted.context_key = Some("ctx-2".into());
    attach_with(&mut c2, session.session_id, Some(retargeted));
    let (status, body) = queued.join().expect("join");
    assert_eq!(
        (status, body["kind"].clone()),
        (409, json!("context_changed")),
        "{body}"
    );
    assert_quiet(&mut c2, Duration::from_millis(300), is_forward);

    // The grant revoked while it waited: 403.
    let mut d = connect(&options);
    let queued = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
    std::thread::sleep(Duration::from_millis(200));
    let mut off = config.clone();
    off.capabilities.api_send = false;
    attach_with(&mut d, session.session_id, Some(off));
    assert_eq!(queued.join().expect("join").0, 403, "re-checked");
    update(&mut d, session.session_id, config);

    // Two wait; a third is refused; both time out.
    let mut e = connect(&options);
    let waiting: Vec<_> = (0..2)
        .map(|_| call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list")))
        .collect();
    std::thread::sleep(Duration::from_millis(200));
    let (status, body) = call(&session, "POST", "/conn/rpc", &rpc("pullRequests.list"));
    assert_eq!(
        (status, body["kind"].clone()),
        (503, json!("grace_queue_full")),
        "full"
    );
    for waiter in waiting {
        let (status, body) = waiter.join().expect("join");
        assert_eq!(
            (status, body["kind"].clone()),
            (503, json!("grace_timeout")),
            "timed out"
        );
    }
    // A session that closes ends what waits for it.
    let queued = {
        let session = session.clone();
        std::thread::spawn(move || {
            let body = br#"{"action":"connectGitHub"}"#;
            request(
                session.port,
                "POST",
                "/conn/host-action",
                &auth(&session),
                body,
            )
            .map_or((0, Value::Null), |(status, body)| {
                (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
            })
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    e.send(&ShellToService::CloseSession {
        request_id: RequestId(60),
        session_id: session.session_id,
    })
    .expect("close");
    let (status, body) = queued.join().expect("join");
    assert!(
        status == 503 && body["kind"] == "session_closed" || status == 0,
        "closed (or its connection closed with the bridge): {status} {body}"
    );
    drop((b, c, d));
    shutdown(e);
}

/// Its service alone has a short reply timeout, so no request here needs an answer within it.
pub(super) fn a_silent_shell_times_out_and_its_late_reply_is_dropped() {
    let dir = scratch();
    let mut options = options(dir.path());
    options.extra_args = ["--rpc-reply-timeout-ms", "800", "--max-in-flight", "1"]
        .map(OsString::from)
        .to_vec();
    let mut shell = connect(&options);
    let config = bridged("u1");
    let session = create(&mut shell, config.clone());

    // A connected shell that stays silent: 504, well before the default 30 s.
    let started = Instant::now();
    let pending = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.detail"));
    let silent = recv_where(&mut shell, Duration::from_secs(2), is_forward);
    let (status, body) = pending.join().expect("join");
    assert_eq!(
        (status, body["kind"].clone()),
        (504, json!("shell_reply_timeout")),
        "{body}"
    );
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(15), "promptly: {waited:?}");

    // The timeout freed the only slot (`--max-in-flight 1`), so the next call is dispatched. The
    // late answer to the first is dropped: it never answers the second, which times out too.
    let pending = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
    let next = recv_where(&mut shell, Duration::from_secs(2), is_forward);
    assert_ne!(forward_id(&next), forward_id(&silent), "its own id");
    reply(
        &mut shell,
        forward_id(&silent),
        ForwardOutcome::Ok {
            result: json!("late"),
        },
    );
    let (status, body) = pending.join().expect("join");
    assert_eq!(
        (status, body["kind"].clone()),
        (504, json!("shell_reply_timeout")),
        "{body}"
    );

    // The late answer did not cost the shell its connection.
    let updated = update(&mut shell, session.session_id, config);
    assert!(
        matches!(updated, ServiceToShell::SessionAttached { .. }),
        "still served: {updated:?}"
    );
    shutdown(shell);
}

pub(super) fn forwarded_requests_are_never_replayed() {
    let dir = scratch();
    let mut options = options(dir.path());
    // The default reply timeout: nothing here waits for it, and a loaded machine needs the room.
    // The short one is `a_silent_shell_times_out_and_its_late_reply_is_dropped`'s.
    options.extra_args = ["--max-in-flight", "1"].map(OsString::from).to_vec();
    let mut a = connect(&options);
    let session = create(&mut a, bridged("u1"));

    // Dispatched to A, which goes away with it: 503, and B never sees it.
    let pending = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.detail"));
    let first = recv_where(&mut a, Duration::from_secs(2), is_forward);
    let mut dispatched = 1;
    let mut b = connect(&options);
    let (status, body) = pending.join().expect("join");
    assert_eq!(
        (status, body["kind"].clone()),
        (503, json!("shell_detached_in_flight")),
        "{body}"
    );
    // A's late answer reaches nothing: A is fenced off.
    let _ = a.send(&ShellToService::ForwardReply {
        forward_id: forward_id(&first),
        outcome: ForwardOutcome::Ok {
            result: json!("late"),
        },
    });
    attach_with(&mut b, session.session_id, None);
    let deadline = Instant::now() + Duration::from_millis(700);
    while let Ok(message) = b.recv(ReadLimit::new(deadline, None)) {
        if is_forward(&message) {
            dispatched += 1;
        }
    }
    assert_eq!(dispatched, 1, "dispatched exactly once");

    // One in flight at a time (`--max-in-flight 1`).
    let held = call_later(&session, "POST", "/conn/rpc", rpc("pullRequests.list"));
    let holding = recv_where(&mut b, Duration::from_secs(2), is_forward);
    let (status, body) = call(&session, "POST", "/conn/rpc", &rpc("pullRequests.list"));
    assert_eq!(
        (status, body["kind"].clone()),
        (503, json!("too_many_in_flight")),
        "excess"
    );
    reply(
        &mut b,
        forward_id(&holding),
        ForwardOutcome::Ok { result: json!(0) },
    );
    assert_eq!(held.join().expect("join").0, 200, "the held one");

    // A 4 MiB call crosses the socket intact.
    let blob = "b".repeat(4 * 1024 * 1024 - 128);
    let big = json!({ "method": "pullRequests.list", "payload": { "blob": blob } });
    let pending = call_later(&session, "POST", "/conn/rpc", big);
    match recv_where(&mut b, Duration::from_secs(10), is_forward) {
        ServiceToShell::ForwardRequest {
            forward_id,
            request: ForwardKind::Rpc { payload, .. },
            ..
        } => {
            assert_eq!(
                payload["blob"].as_str().map(str::len),
                Some(blob.len()),
                "intact"
            );
            reply(
                &mut b,
                forward_id,
                ForwardOutcome::Ok {
                    result: json!("big"),
                },
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(pending.join().expect("join").0, 200, "answered");

    // Every outcome keeps the in-process bridge's status and envelope.
    let cases = [
        (
            "/conn/rpc",
            ForwardOutcome::RpcDomainError {
                error: json!({"_tag": "Fail"}),
            },
            200,
            json!({"ok": false, "kind": "rpc", "error": {"_tag": "Fail"}}),
        ),
        (
            "/conn/rpc",
            ForwardOutcome::UpstreamConnectionError {
                error: "reset".into(),
            },
            502,
            json!({"ok": false, "kind": "connection", "error": "reset"}),
        ),
        (
            "/conn/pull-requests/diff",
            ForwardOutcome::NoConnection,
            503,
            json!({"ok": false, "kind": "no_connection", "error": "Not connected to a Conn server"}),
        ),
        (
            "/conn/pull-requests/diff",
            ForwardOutcome::Ok {
                result: json!({"files": []}),
            },
            200,
            json!({"ok": true, "result": {"files": []}}),
        ),
        (
            "/conn/host-action",
            ForwardOutcome::Ok {
                result: Value::Null,
            },
            200,
            json!({"ok": true}),
        ),
        (
            "/conn/host-action",
            ForwardOutcome::HostActionFull,
            429,
            json!({"error": "Host action queue is full"}),
        ),
        (
            "/conn/host-action",
            ForwardOutcome::HostActionClosed,
            503,
            json!({"error": "Host action receiver closed"}),
        ),
        (
            "/conn/rpc",
            ForwardOutcome::BadRequest {
                message: "bad".into(),
            },
            400,
            json!({"error": "bad"}),
        ),
        (
            "/conn/rpc",
            ForwardOutcome::Forbidden {
                message: "no".into(),
            },
            403,
            json!({"error": "no"}),
        ),
    ];
    for (path, outcome, status, envelope) in cases {
        let body = match path {
            "/conn/rpc" => rpc("pullRequests.list"),
            "/conn/pull-requests/diff" => {
                json!({"projectId": "p", "repository": "o/n", "number": 1})
            }
            _ => json!({"action": "openPullRequestsInbox"}),
        };
        let pending = call_later(&session, "POST", path, body);
        let forward = recv_where(&mut b, Duration::from_secs(2), is_forward);
        reply(&mut b, forward_id(&forward), outcome.clone());
        assert_eq!(
            pending.join().expect("join"),
            (status, envelope),
            "{path} {outcome:?}"
        );
    }
    drop(a);
    shutdown(b);
}
