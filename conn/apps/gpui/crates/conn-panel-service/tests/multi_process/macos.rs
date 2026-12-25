//! Each scenario uses a disposable socket directory under `/tmp` and real service daemons. A
//! shell that must die by `SIGKILL` is this test binary re-executed with
//! `CONN_PANEL_SERVICE_TEST_ROLE=shell`.
//!
//! Scenarios run one at a time (`harness = false`): on macOS a descriptor gets close-on-exec
//! only after it is created, so a process forked by one scenario could inherit another's.
//! Every service pid any scenario saw must be gone at the end: no daemon leaks.

#![expect(
    clippy::expect_used,
    reason = "the harness and shell role panic as assertions"
)]

use conn_panel_service::client::{ClientError, ClientOptions, PanelServiceClient};
use conn_panel_service::{EXIT_ALREADY_RUNNING, EXIT_FAILURE, READY_LINE};
use conn_panel_service_proto::{
    BridgeSessionId, CloseReason, RequestId, ServiceToShell, SessionCapabilities, SessionConfig,
    SessionSnapshot, ShellToService,
};
use conn_web::AppChannel;
use conn_web::ipc::{self, HostLock, IpcError, LOCK_FILE, ReadLimit, SOCKET_FILE};
use conn_web::spawn::{SpawnedChild, process_path, spawn_detached};
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SERVICE: &str = env!("CARGO_BIN_EXE_conn-panel-service");
const ROLE_ENV: &str = "CONN_PANEL_SERVICE_TEST_ROLE";
const DIR_ENV: &str = "CONN_PANEL_SERVICE_TEST_DIR";
const ROOT_ENV: &str = "CONN_PANEL_SERVICE_TEST_ROOT";
/// A session configuration (JSON) for the shell role, in place of the default one.
const CONFIG_ENV: &str = "CONN_PANEL_SERVICE_TEST_CONFIG";

#[path = "relays.rs"]
mod relays;

#[path = "mcp_nodes.rs"]
mod mcp_nodes;

#[path = "duplex.rs"]
mod duplex;

use conn_panel_service::daemon::OUTBOUND_QUEUE;

/// Every service pid seen, checked gone at the end.
static SERVICES: Mutex<Vec<u32>> = Mutex::new(Vec::new());

const SCENARIOS: &[(&str, fn())] = &[
    (
        "connect_existing_never_starts_or_replaces_a_service",
        connect_existing_never_starts_or_replaces_a_service,
    ),
    (
        "a_session_survives_its_shell_being_killed",
        a_session_survives_its_shell_being_killed,
    ),
    (
        "a_new_shell_supersedes_and_fences_the_old_one",
        a_new_shell_supersedes_and_fences_the_old_one,
    ),
    (
        "repeated_supersession_never_extends_the_grace_and_attached_sessions_stay",
        repeated_supersession_never_extends_the_grace_and_attached_sessions_stay,
    ),
    (
        "a_stalled_shell_is_evicted_and_the_service_keeps_serving",
        a_stalled_shell_is_evicted_and_the_service_keeps_serving,
    ),
    (
        "a_second_service_exits_75_and_a_held_lock_is_waited_for",
        a_second_service_exits_75_and_a_held_lock_is_waited_for,
    ),
    (
        "a_lost_race_with_no_winner_starts_again",
        a_lost_race_with_no_winner_starts_again,
    ),
    (
        "each_side_refuses_the_other_channel",
        each_side_refuses_the_other_channel,
    ),
    (
        "a_service_of_another_protocol_is_replaced",
        a_service_of_another_protocol_is_replaced,
    ),
    (
        "a_rebuilt_service_at_the_same_path_is_replaced",
        a_rebuilt_service_at_the_same_path_is_replaced,
    ),
    (
        "a_detached_service_of_the_old_identity_makes_way_for_ours",
        a_detached_service_of_the_old_identity_makes_way_for_ours,
    ),
    (
        "untrusted_services_and_lock_files_are_refused_without_replacing",
        untrusted_services_and_lock_files_are_refused_without_replacing,
    ),
    (
        "close_session_then_the_idle_exit",
        close_session_then_the_idle_exit,
    ),
    (
        "a_service_whose_directory_was_removed_still_exits",
        a_service_whose_directory_was_removed_still_exits,
    ),
    (
        "older_services_are_replaced_by_a_v5_client",
        relays::older_services_are_replaced_by_a_v5_client,
    ),
    (
        "api_send_survives_a_killed_shell_and_observations_follow_their_owner",
        relays::api_send_survives_a_killed_shell_and_observations_follow_their_owner,
    ),
    (
        "a_burst_of_api_observations_never_evicts_the_shell",
        relays::a_burst_of_api_observations_never_evicts_the_shell,
    ),
    (
        "api_send_screens_the_hub_and_never_follows_redirects",
        relays::api_send_screens_the_hub_and_never_follows_redirects,
    ),
    (
        "saved_requests_scopes_sessions_and_close_waits",
        relays::saved_requests_scopes_sessions_and_close_waits,
    ),
    (
        "a_held_store_lock_blocks_only_its_store_and_never_the_exit",
        relays::a_held_store_lock_blocks_only_its_store_and_never_the_exit,
    ),
    (
        "event_streams_survive_a_killed_shell_and_recover_on_attach",
        relays::event_streams_survive_a_killed_shell_and_recover_on_attach,
    ),
    (
        "the_grace_queue_rechecks_and_bounds_waiting_requests",
        relays::the_grace_queue_rechecks_and_bounds_waiting_requests,
    ),
    (
        "forwarded_requests_are_never_replayed",
        relays::forwarded_requests_are_never_replayed,
    ),
    (
        "mcp_servers_survive_a_killed_shell_and_the_editor_follows_its_shell",
        mcp_nodes::mcp_servers_survive_a_killed_shell_and_the_editor_follows_its_shell,
    ),
    (
        "every_close_path_stops_all_mcp_children_in_parallel",
        mcp_nodes::every_close_path_stops_all_mcp_children_in_parallel,
    ),
    (
        "a_waiting_mcp_write_never_stalls_revocation_or_the_exit",
        mcp_nodes::a_waiting_mcp_write_never_stalls_revocation_or_the_exit,
    ),
    (
        "the_nodes_relay_pairs_keeps_its_lease_across_a_killed_shell_and_is_revoked",
        mcp_nodes::the_nodes_relay_pairs_keeps_its_lease_across_a_killed_shell_and_is_revoked,
    ),
    (
        "an_update_that_records_a_navigation_revokes_the_nodes_lease_atomically",
        mcp_nodes::an_update_that_records_a_navigation_revokes_the_nodes_lease_atomically,
    ),
    (
        "the_nodes_relay_dials_wss_for_an_https_origin",
        mcp_nodes::the_nodes_relay_dials_wss_for_an_https_origin,
    ),
    (
        "the_lifecycle_log_is_private_bounded_and_names_no_secret",
        duplex::the_lifecycle_log_is_private_bounded_and_names_no_secret,
    ),
    (
        "the_lifecycle_log_never_follows_a_symlink_or_makes_its_folder",
        duplex::the_lifecycle_log_never_follows_a_symlink_or_makes_its_folder,
    ),
    (
        "a_split_client_carries_fragmented_traffic_both_ways_then_detaches",
        duplex::a_split_client_carries_fragmented_traffic_both_ways_then_detaches,
    ),
    (
        "a_split_client_shuts_the_service_down",
        duplex::a_split_client_shuts_the_service_down,
    ),
];

pub(crate) fn main() {
    if std::env::var_os(ROLE_ENV).is_some() {
        shell_role();
        return;
    }
    let filter: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    for (name, scenario) in SCENARIOS {
        if !filter.is_empty() && !filter.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        eprintln!("scenario {name} ...");
        let started = Instant::now();
        scenario();
        eprintln!("scenario {name} ok ({:?})", started.elapsed());
    }
    let seen = SERVICES.lock().expect("services").clone();
    for pid in &seen {
        wait_gone(*pid, Duration::from_secs(10));
    }
    eprintln!(
        "{} scenarios ok, {} services, none left",
        SCENARIOS.len(),
        seen.len()
    );
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("cps-t")
        .tempdir_in("/tmp")
        .expect("scratch dir")
}

fn options(dir: &Path) -> ClientOptions {
    ClientOptions::with_socket_dir(PathBuf::from(SERVICE), dir.join("ns"), AppChannel::Dev)
}

fn within(secs: u64) -> ReadLimit<'static> {
    ReadLimit::new(Instant::now() + Duration::from_secs(secs), None)
}

fn connect(options: &ClientOptions) -> PanelServiceClient {
    let client = PanelServiceClient::connect_or_start(options, within(20)).expect("connect");
    SERVICES
        .lock()
        .expect("services")
        .push(client.service_pid());
    client
}

fn fixture(dir: &Path) -> PathBuf {
    let root = dir.join("addon");
    std::fs::create_dir_all(root.join("dist/assets")).expect("dirs");
    std::fs::write(root.join("dist/index.html"), "<html>entry</html>").expect("entry");
    std::fs::write(root.join("dist/assets/app.js"), "app()").expect("asset");
    std::fs::canonicalize(root).expect("canonical root")
}

fn config(root: Option<&Path>) -> SessionConfig {
    SessionConfig {
        panel_id: "app".into(),
        registration_id: Some("reg".into()),
        is_remote: false,
        mounted_origin: None,
        static_root: root.map(Path::to_path_buf),
        entry_rel_path: root.map(|_| "dist/index.html".to_owned()),
        capabilities: SessionCapabilities { api_send: true },
        context_key: None,
        upstream_key: None,
        upstream_connected: false,
        orbit_tasks_status: Default::default(),
        observe_api_responses: false,
        requests_store_trusted: false,
        requests_store_root: None,
        requests_origin: None,
        requests_scope: None,
        mcp_store_path: None,
        mcp_context: None,
        mcp_editor_visible: false,
        nodes_route: None,
        owner_panel_key: None,
        host_compat_fingerprint: None,
        cef_page_id: None,
        cef_document_id: None,
        cef_nav_seq: None,
        cef_host_incarnation: None,
        webmcp_console_prefix: None,
        webmcp_invocation_key: None,
    }
}

fn create(client: &mut PanelServiceClient, config: SessionConfig) -> SessionSnapshot {
    let request_id = RequestId(7);
    client
        .send(&ShellToService::CreateSession { request_id, config })
        .expect("send create");
    match client.recv(within(5)).expect("created") {
        ServiceToShell::SessionCreated {
            request_id: echoed,
            session,
        } => {
            assert_eq!(echoed, request_id, "the request is echoed");
            session
        }
        other => panic!("expected SessionCreated, got {other:?}"),
    }
}

fn attach(client: &mut PanelServiceClient, session_id: BridgeSessionId) -> SessionSnapshot {
    client
        .send(&ShellToService::AttachSession {
            request_id: RequestId(8),
            session_id,
            config: None,
        })
        .expect("send attach");
    match client.recv(within(5)).expect("attached") {
        ServiceToShell::SessionAttached { session, .. } => session,
        other => panic!("expected SessionAttached, got {other:?}"),
    }
}

/// One HTTP request; `None` when nothing accepts on the port.
fn http(port: u16, request: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let status = answer.split(' ').nth(1)?.parse().ok()?;
    let body = answer
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    Some((status, body))
}

fn get(port: u16, path: &str, headers: &str) -> Option<(u16, String)> {
    http(
        port,
        &format!("GET {path} HTTP/1.1\r\nHost: x\r\n{headers}\r\n"),
    )
}

fn health(session: &SessionSnapshot) -> Option<u16> {
    let bearer = format!("Authorization: Bearer {}\r\n", session.bearer_token);
    get(session.port, "/health", &bearer).map(|(status, _)| status)
}

fn alive(pid: u32) -> bool {
    process_path(pid).is_some()
}

fn wait_gone(pid: u32, within: Duration) {
    let deadline = Instant::now() + within;
    while alive(pid) {
        assert!(Instant::now() < deadline, "service {pid} is still running");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn shutdown(client: PanelServiceClient) {
    let pid = client.service_pid();
    client.shutdown(within(10)).expect("shutdown");
    wait_gone(pid, Duration::from_secs(10));
}

fn service_args(dir: &Path, extra: &[&str]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--channel".into(),
        "dev".into(),
        "--socket-dir".into(),
        dir.join("ns").into(),
    ];
    args.extend(extra.iter().map(OsString::from));
    args
}

/// Starts a service directly and waits for `READY`.
fn start_direct(exe: &Path, args: &[OsString]) -> SpawnedChild {
    let spawned = spawn_detached(exe, args, None).expect("spawn");
    let mut child = spawned.child;
    let mut lines = BufReader::new(spawned.stdout).lines();
    match lines.next() {
        Some(Ok(line)) if line == READY_LINE => {}
        other => {
            let _ = child.wait_or_kill(Duration::ZERO);
            let mut err = String::new();
            let _ = BufReader::new(spawned.stderr).read_to_string(&mut err);
            panic!("no READY: {other:?} {err}");
        }
    }
    SERVICES.lock().expect("services").push(child.id());
    child
}

/// Runs a service directly that must stop before `READY`; its status and `stderr`.
fn run_direct(args: &[OsString]) -> (ExitStatus, String) {
    let spawned = spawn_detached(Path::new(SERVICE), args, None).expect("spawn");
    let mut child = spawned.child;
    let mut out = String::new();
    let _ = BufReader::new(spawned.stdout).read_to_string(&mut out);
    let mut err = String::new();
    let _ = BufReader::new(spawned.stderr).read_to_string(&mut err);
    let (status, _) = child.wait_or_kill(Duration::from_secs(10)).expect("wait");
    assert!(!out.contains(READY_LINE), "it never served: {out}");
    (status, err)
}

// ---------------------------------------------------------------------------------------------
// The shell role
// ---------------------------------------------------------------------------------------------

/// Connects, creates one session, prints `<service pid> <snapshot JSON>`, then sends the
/// commands it reads on stdin until it is killed.
fn shell_role() {
    let dir = PathBuf::from(std::env::var_os(DIR_ENV).expect("dir"));
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).expect("root"));
    let mut options = options(&dir);
    if let Ok(extra) = std::env::var("CONN_PANEL_SERVICE_TEST_ARGS") {
        options.extra_args = extra.split(' ').map(OsString::from).collect();
    }
    let mut client = PanelServiceClient::connect_or_start(&options, within(20)).expect("connect");
    let config = match std::env::var(CONFIG_ENV) {
        Ok(json) => serde_json::from_str(&json).expect("config"),
        Err(_) => config(Some(&root)),
    };
    let session = create(&mut client, config);
    println!(
        "{} {}",
        client.service_pid(),
        serde_json::to_string(&session).expect("json")
    );
    std::io::stdout().flush().expect("flush");
    // Each line on stdin is a command for the service, sent as this shell's own (the tests send
    // only unanswered ones). At the end of stdin the shell waits to be killed.
    let mut line = String::new();
    while std::io::stdin()
        .read_line(&mut line)
        .is_ok_and(|read| read > 0)
    {
        if let Ok(command) = serde_json::from_str::<ShellToService>(line.trim()) {
            client.send(&command).expect("send");
        }
        line.clear();
    }
    std::thread::sleep(Duration::from_secs(3600));
}

// ---------------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------------

fn a_session_survives_its_shell_being_killed() {
    let dir = scratch();
    let root = fixture(dir.path());
    let mut shell = Command::new(std::env::current_exe().expect("exe"))
        .env(ROLE_ENV, "shell")
        .env(DIR_ENV, dir.path())
        .env(ROOT_ENV, &root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("shell");
    let mut line = String::new();
    BufReader::new(shell.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("line");
    let (pid, json) = line.trim().split_once(' ').expect("pid and session");
    let service_pid: u32 = pid.parse().expect("pid");
    SERVICES.lock().expect("services").push(service_pid);
    let before: SessionSnapshot = serde_json::from_str(json).expect("session");
    assert_eq!(health(&before), Some(200), "served while the shell lives");

    shell.kill().expect("SIGKILL");
    let _ = shell.wait();
    assert!(alive(service_pid), "the service outlives its shell");
    assert_eq!(health(&before), Some(200), "and keeps serving");

    let mut client = connect(&options(dir.path()));
    assert_eq!(client.service_pid(), service_pid, "the same service");
    assert!(!client.spawned_service(), "attached, not started");
    let after = attach(&mut client, before.session_id);
    assert_eq!(after.port, before.port, "the same port");
    assert_eq!(after.bearer_token, before.bearer_token, "the same token");
    assert_eq!(after.config, before.config, "the same configuration");
    assert_eq!(
        get(after.port, "/panels/app/", ""),
        Some((200, "<html>entry</html>".to_owned())),
        "the entry"
    );
    assert_eq!(
        get(after.port, "/panels/app/assets/app.js", ""),
        Some((200, "app()".to_owned())),
        "beside the entry (entry_rel_path fallback)"
    );
    assert_eq!(
        get(after.port, "/health", "").map(|r| r.0),
        Some(401),
        "no token"
    );
    let bearer = format!("Authorization: Bearer {}\r\n", after.bearer_token);
    let loopback = format!("{bearer}Origin: http://localhost:5173\r\n");
    assert_eq!(
        get(after.port, "/health", &loopback).map(|r| r.0),
        Some(403),
        "a loopback origin that is not the mounted one"
    );
    let own = format!("{bearer}Origin: http://127.0.0.1:{}\r\n", after.port);
    assert_eq!(
        get(after.port, "/health", &own).map(|r| r.0),
        Some(200),
        "own"
    );
    shutdown(client);
    assert_eq!(health(&after), None, "the bridge closed with the service");
}

fn a_new_shell_supersedes_and_fences_the_old_one() {
    let dir = scratch();
    let options = options(dir.path());
    let mut first = connect(&options);
    assert!(first.spawned_service(), "the first one starts it");
    let session = create(&mut first, config(None));
    let mut second = connect(&options);
    assert_eq!(second.service_pid(), first.service_pid(), "one service");
    assert!(
        matches!(first.recv(within(5)), Err(ClientError::Disconnected)),
        "the superseded shell is disconnected"
    );
    // Whatever it still tries reaches nothing.
    let _ = first.send(&ShellToService::CloseSession {
        request_id: RequestId(1),
        session_id: session.session_id,
    });
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(health(&session), Some(200), "its session is untouched");
    let attached = attach(&mut second, session.session_id);
    assert_eq!(attached.port, session.port, "the successor holds it");
    second
        .send(&ShellToService::AttachSession {
            request_id: RequestId(9),
            session_id: BridgeSessionId(999),
            config: None,
        })
        .expect("send");
    assert!(
        matches!(
            second.recv(within(5)),
            Ok(ServiceToShell::Error {
                request_id: Some(RequestId(9)),
                ..
            })
        ),
        "an unknown session is an error"
    );
    drop(first);
    shutdown(second);
}

fn repeated_supersession_never_extends_the_grace_and_attached_sessions_stay() {
    let dir = scratch();
    let mut options = options(dir.path());
    options.disconnect_grace = Some(Duration::from_millis(1500));
    let mut a = connect(&options);
    let kept = create(&mut a, config(None));
    let dropped = create(&mut a, config(None));
    let t0 = Instant::now();
    let pause_until = |at: Duration| {
        let left = (t0 + at).saturating_duration_since(Instant::now());
        std::thread::sleep(left);
    };
    pause_until(Duration::from_millis(500));
    // Both detach now, at t0 + 0.5 s; `dropped` must go at t0 + 2.0 s whatever follows.
    let mut b = connect(&options);
    attach(&mut b, kept.session_id);
    pause_until(Duration::from_millis(1000));
    let c = connect(&options);
    pause_until(Duration::from_millis(1400));
    let mut d = connect(&options);
    attach(&mut d, kept.session_id);
    // Had each supersession restarted the grace, `dropped` would live until t0 + 2.9 s.
    let deadline = t0 + Duration::from_millis(2600);
    let closed = match d.recv(ReadLimit::new(deadline, None)) {
        Ok(ServiceToShell::SessionClosed {
            request_id: None,
            session_id,
            reason: CloseReason::Expired,
        }) => session_id,
        other => panic!("expected the detached session to expire in time, got {other:?}"),
    };
    let at = t0.elapsed();
    assert_eq!(closed, dropped.session_id, "the unattached session expired");
    assert!(
        at >= Duration::from_millis(1900),
        "not before its grace: {at:?}"
    );
    assert_eq!(health(&dropped), None, "its bridge is closed");
    assert_eq!(health(&kept), Some(200), "the attached one stays");
    drop((a, b, c));
    shutdown(d);
}

fn a_stalled_shell_is_evicted_and_the_service_keeps_serving() {
    let dir = scratch();
    let options = options(dir.path());
    let mut stalled = connect(&options);
    let session = create(&mut stalled, config(None));
    // Ask for thousands of answers and read none of them.
    let mut sent = 0;
    for _ in 0..20_000 {
        if stalled
            .send(&ShellToService::AttachSession {
                request_id: RequestId(1),
                session_id: BridgeSessionId(424_242),
                config: None,
            })
            .is_err()
        {
            break;
        }
        sent += 1;
    }
    // What was written before the eviction can still be read; then the stream ends. A send
    // the eviction cut part-way poisoned this connection and shut it down, so the next read may
    // end at once (`IpcError::Poisoned`, reported as `Disconnected`) with the answers unread.
    let mut answers = 0;
    loop {
        match stalled.recv(within(10)) {
            Ok(_) => answers += 1,
            Err(ClientError::Disconnected) => break,
            Err(err) => panic!("expected the end of the stream, got {err}"),
        }
    }
    assert!(
        answers < sent,
        "evicted before it was answered in full ({answers}/{sent})"
    );
    let started = Instant::now();
    let mut next = connect(&options);
    assert_eq!(
        next.service_pid(),
        stalled.service_pid(),
        "the same service"
    );
    let attached = attach(&mut next, session.session_id);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "served promptly"
    );
    assert_eq!(health(&attached), Some(200), "the session lives on");
    drop(stalled);
    shutdown(next);
}

fn a_second_service_exits_75_and_a_held_lock_is_waited_for() {
    // A second service stops at the lock.
    let dir = scratch();
    let first = connect(&options(dir.path()));
    let (status, err) = run_direct(&service_args(dir.path(), &[]));
    assert_eq!(
        status.code(),
        Some(i32::from(EXIT_ALREADY_RUNNING)),
        "EXIT_ALREADY_RUNNING: {err}"
    );
    shutdown(first);

    // A held lock with nothing answering: the client waits, and never spawns past it.
    let dir = scratch();
    let options = options(dir.path());
    ipc::ensure_private_dir(&options.socket_dir).expect("dir");
    let lock = HostLock::acquire(&options.socket_dir).expect("lock");
    let started = Instant::now();
    let refused = PanelServiceClient::connect_or_start(
        &options,
        ReadLimit::new(Instant::now() + Duration::from_millis(700), None),
    );
    assert!(
        matches!(refused, Err(ClientError::TimedOut(_))),
        "timed out waiting: {refused:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "within its limit"
    );
    assert!(
        !options.socket_dir.join(SOCKET_FILE).exists(),
        "no service was started past the lock"
    );
    // Released while the client waits: it starts one.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(lock);
    });
    let client = connect(&options);
    release.join().expect("release");
    assert!(client.spawned_service(), "started once the lock was free");
    shutdown(client);
}

fn a_lost_race_with_no_winner_starts_again() {
    let dir = scratch();
    let marker = dir.path().join("exit-once");
    std::fs::write(&marker, b"").expect("marker");
    let mut options = options(dir.path());
    options.extra_args = vec![
        "--test-exit-already-running-once".into(),
        marker.clone().into(),
    ];
    let client = connect(&options);
    assert!(!marker.exists(), "the first service exited 75");
    assert!(client.spawned_service(), "and the client started another");
    shutdown(client);
}

fn each_side_refuses_the_other_channel() {
    let dir = scratch();
    let mut release = options(dir.path());
    release.channel = AppChannel::Release;
    let refused = PanelServiceClient::connect_or_start(&release, within(5));
    assert!(
        matches!(refused, Err(ClientError::Channel(_))),
        "a development client refuses release: {refused:?}"
    );
    assert!(!release.socket_dir.exists(), "before touching anything");
    let mut args = service_args(dir.path(), &[]);
    args[1] = "release".into();
    let (status, err) = run_direct(&args);
    assert_eq!(status.code(), Some(i32::from(EXIT_FAILURE)), "{err}");
    assert!(err.contains("channel release"), "says why: {err}");
}

fn connect_existing_never_starts_or_replaces_a_service() {
    let dir = scratch();
    let options = options(dir.path());
    // No directory, then an empty one: nothing answers, and nothing is started.
    assert!(
        PanelServiceClient::connect_existing(&options, within(2))
            .expect("connect_existing")
            .is_none(),
        "no service"
    );
    ipc::ensure_private_dir(&options.socket_dir).expect("dir");
    assert!(
        PanelServiceClient::connect_existing(&options, within(2))
            .expect("connect_existing")
            .is_none(),
        "still none"
    );
    assert!(
        !options.socket_dir.join(SOCKET_FILE).exists(),
        "no service was started"
    );
    // A service of another protocol is left alone.
    let mut old = start_direct(
        Path::new(SERVICE),
        &service_args(dir.path(), &["--test-protocol-version", "999"]),
    );
    let old_pid = old.id();
    SERVICES.lock().expect("services").push(old_pid);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !options.socket_dir.join(SOCKET_FILE).exists() {
        assert!(Instant::now() < deadline, "the old service never bound");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        PanelServiceClient::connect_existing(&options, within(2))
            .expect("connect_existing")
            .is_none(),
        "another protocol is not attached to"
    );
    assert!(alive(old_pid), "nor replaced");
    // `connect_or_start` replaces it; then `connect_existing` attaches to the new one.
    let started = connect(&options);
    let pid = started.service_pid();
    assert_ne!(pid, old_pid, "a new service replaced the old one");
    let _ = old.wait_timeout(Duration::from_secs(10));
    started.detach();
    let attached = PanelServiceClient::connect_existing(&options, within(5))
        .expect("connect_existing")
        .expect("the running service");
    assert_eq!(attached.service_pid(), pid, "the same service");
    assert!(!attached.spawned_service(), "attached, not started");
    shutdown(attached);
}

fn a_service_of_another_protocol_is_replaced() {
    let dir = scratch();
    let mut old = start_direct(
        Path::new(SERVICE),
        &service_args(dir.path(), &["--test-protocol-version", "999"]),
    );
    let old_pid = old.id();
    let client = connect(&options(dir.path()));
    assert_ne!(client.service_pid(), old_pid, "a new service");
    assert!(client.spawned_service(), "started by the client");
    let status = old
        .wait_timeout(Duration::from_secs(10))
        .expect("wait")
        .expect("the old service exited");
    assert!(status.success(), "cleanly, replaced: {status}");
    shutdown(client);
}

fn copy_service(to: &Path) {
    std::fs::create_dir_all(to.parent().expect("parent")).expect("dir");
    std::fs::copy(SERVICE, to).expect("copy");
}

fn a_rebuilt_service_at_the_same_path_is_replaced() {
    let dir = scratch();
    let exe = dir.path().join("bin/conn-panel-service");
    copy_service(&exe);
    let mut options = options(dir.path());
    options.executable = exe.clone();
    let first = connect(&options);
    let old_pid = first.service_pid();
    let old_hash = ipc::executable_cdhash(&exe);
    assert!(old_hash.is_some(), "the service has a code directory hash");
    first.detach();
    assert!(alive(old_pid), "detaching leaves it running");

    // Another build at the same path: a copy signed under another identifier, moved in.
    let next = dir.path().join("bin/next");
    std::fs::copy(&exe, &next).expect("copy");
    let status = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "conn.panel-service.rebuilt",
        ])
        .arg(&next)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("codesign");
    assert!(status.success(), "re-signed");
    std::fs::rename(&next, &exe).expect("move in");
    let new_hash = ipc::executable_cdhash(&exe);
    assert!(new_hash.is_some() && new_hash != old_hash, "another build");

    let client = connect(&options);
    assert_ne!(client.service_pid(), old_pid, "replaced");
    assert_eq!(
        ipc::executable_cdhash(&std::fs::canonicalize(&exe).expect("exe")),
        new_hash,
        "the file is the new build"
    );
    assert!(client.spawned_service(), "started from it");
    wait_gone(old_pid, Duration::from_secs(10));
    shutdown(client);
}

/// Commander's update restart, as from full screen with a panel open: it exits without stopping its
/// service, which keeps the session and the socket. `CONN_TEST_SHIPPED_PANEL_SERVICE` runs a
/// service built from the shipped sources instead of this build.
fn a_detached_service_of_the_old_identity_makes_way_for_ours() {
    const OLD: &str = "com.nckrtl.conn.panel-service";
    let sign = |exe: &Path, identifier: &str| {
        let status = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", identifier])
            .arg(exe)
            .stderr(Stdio::null())
            .status()
            .expect("codesign");
        assert!(status.success(), "signed as {identifier}");
    };
    let old_identity = ipc::PeerRequirement::AdHocIdentifier {
        identifier: OLD.to_owned(),
    };
    let soon = || Instant::now() + Duration::from_secs(10);

    let dir = scratch();
    let socket_dir = options(dir.path()).socket_dir;
    assert_eq!(
        ipc::retire_server(&socket_dir, &old_identity, soon()).expect("nothing there"),
        ipc::Retired::Absent,
        "no service runs yet"
    );
    let old = dir.path().join("Commander/conn-panel-service");
    std::fs::create_dir_all(old.parent().expect("parent")).expect("dir");
    let shipped = std::env::var_os("CONN_TEST_SHIPPED_PANEL_SERVICE")
        .map_or_else(|| PathBuf::from(SERVICE), PathBuf::from);
    std::fs::copy(shipped, &old).expect("copy");
    sign(&old, OLD);
    let mut service = start_direct(&old, &service_args(dir.path(), &[]));
    let mut commander = options(dir.path());
    commander.executable = old;
    let mut shell = connect(&commander);
    let root = fixture(dir.path());
    let session = create(&mut shell, config(Some(&root)));
    assert_eq!(health(&session), Some(200), "a live panel");
    shell.detach();

    // Our service cannot start, and theirs is not ours to use.
    let refused = PanelServiceClient::connect_or_start(&options(dir.path()), within(2));
    assert!(refused.is_err(), "the old service holds the socket");
    // Another identity at that socket is left alone.
    let stranger = ipc::PeerRequirement::AdHocIdentifier {
        identifier: "com.nckrtl.conn.cef-host".to_owned(),
    };
    assert!(
        matches!(
            ipc::retire_server(&socket_dir, &stranger, soon()),
            Err(IpcError::PeerRejected(_))
        ),
        "the service is not that identity"
    );
    assert!(alive(service.id()), "never signalled");

    let started = Instant::now();
    assert_eq!(
        ipc::retire_server(&socket_dir, &old_identity, soon()).expect("the old service"),
        ipc::Retired::Stopped,
        "it proved the old identity"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "no timer waited out"
    );
    service
        .wait_timeout(Duration::from_secs(1))
        .expect("wait")
        .expect("exited");
    let mut ours = connect(&options(dir.path()));
    assert!(ours.spawned_service(), "ours starts at once");
    let session = create(&mut ours, config(Some(&root)));
    assert_eq!(health(&session), Some(200), "its panel works");
    shutdown(ours);
}

fn assert_refused_fast(options: &ClientOptions, what: &str) -> ClientError {
    let started = Instant::now();
    let result = PanelServiceClient::connect_or_start(options, within(10));
    let took = started.elapsed();
    let err = result.err().unwrap_or_else(|| panic!("{what}: attached"));
    assert!(
        !matches!(err, ClientError::TimedOut(_)),
        "{what}: refused, not waited out: {err}"
    );
    assert!(took < Duration::from_secs(3), "{what}: at once ({took:?})");
    err
}

fn untrusted_services_and_lock_files_are_refused_without_replacing() {
    // Another executable answering: refused, never replaced.
    let dir = scratch();
    let other = dir.path().join("other/conn-panel-service");
    copy_service(&other);
    let mut service = start_direct(&other, &service_args(dir.path(), &[]));
    let err = assert_refused_fast(&options(dir.path()), "another path");
    assert!(matches!(err, ClientError::Untrusted(_)), "untrusted: {err}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(alive(service.id()), "not replaced");
    let mut theirs = options(dir.path());
    theirs.executable = other;
    let owner = connect(&theirs);
    assert_eq!(owner.service_pid(), service.id(), "its own client attaches");
    owner.shutdown(within(10)).expect("shutdown");
    service
        .wait_timeout(Duration::from_secs(10))
        .expect("wait")
        .expect("exited");

    // A hard link to a running service's lock file: refused, the service left alone.
    let dir = scratch();
    let options = options(dir.path());
    let first = connect(&options);
    let pid = first.service_pid();
    first.detach();
    std::fs::hard_link(
        options.socket_dir.join(LOCK_FILE),
        dir.path().join("lock-link"),
    )
    .expect("hard link");
    let err = assert_refused_fast(&options, "a hard-linked lock");
    assert!(
        matches!(err, ClientError::Ipc(IpcError::InsecureDirectory(_))),
        "insecure: {err}"
    );
    assert!(alive(pid), "not replaced");
    std::fs::remove_file(dir.path().join("lock-link")).expect("unlink");
    shutdown(connect(&options));

    // A FIFO in place of the lock: refused without blocking, nothing started.
    let dir = scratch();
    let options = self::options(dir.path());
    ipc::ensure_private_dir(&options.socket_dir).expect("dir");
    let status = Command::new("/usr/bin/mkfifo")
        .arg(options.socket_dir.join(LOCK_FILE))
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo");
    let err = assert_refused_fast(&options, "a FIFO lock");
    assert!(
        matches!(err, ClientError::Ipc(IpcError::InsecureDirectory(_))),
        "insecure: {err}"
    );
    assert!(
        !options.socket_dir.join(SOCKET_FILE).exists(),
        "nothing was started"
    );
}

fn close_session_then_the_idle_exit() {
    let dir = scratch();
    let mut options = options(dir.path());
    options.idle_exit = Some(Duration::from_millis(800));
    let mut client = connect(&options);
    let pid = client.service_pid();
    let session = create(&mut client, config(None));
    // A session holds the service past its idle timeout.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(alive(pid), "a session keeps it");
    client
        .send(&ShellToService::CloseSession {
            request_id: RequestId(3),
            session_id: session.session_id,
        })
        .expect("send");
    assert_eq!(
        client.recv(within(5)).expect("closed"),
        ServiceToShell::SessionClosed {
            request_id: Some(RequestId(3)),
            session_id: session.session_id,
            reason: CloseReason::Requested,
        },
        "closed on request"
    );
    assert_eq!(health(&session), None, "its bridge is gone");
    let closed_at = Instant::now();
    assert_eq!(
        client.recv(within(10)).expect("exiting"),
        ServiceToShell::ServiceExiting,
        "idle with no session"
    );
    let waited = closed_at.elapsed();
    assert!(
        waited >= Duration::from_millis(700),
        "after the idle timeout: {waited:?}"
    );
    assert!(
        matches!(client.recv(within(5)), Err(ClientError::Disconnected)),
        "then the end of the stream"
    );
    drop(client);
    wait_gone(pid, Duration::from_secs(10));
}

/// Removing the socket directory must not keep a service from exiting: nothing can connect to
/// the socket path then, so the acceptor must stop on its own.
fn a_service_whose_directory_was_removed_still_exits() {
    // The idle exit.
    let dir = scratch();
    let mut idle = start_direct(
        Path::new(SERVICE),
        &service_args(dir.path(), &["--idle-exit-ms", "500"]),
    );
    std::fs::remove_dir_all(dir.path().join("ns")).expect("rm");
    let status = idle
        .wait_timeout(Duration::from_secs(10))
        .expect("wait")
        .expect("the idle service exited without its directory");
    assert!(status.success(), "cleanly: {status}");

    // `SIGTERM`.
    let dir = scratch();
    let mut terminated = start_direct(
        Path::new(SERVICE),
        &service_args(dir.path(), &["--idle-exit-ms", "0"]),
    );
    std::fs::remove_dir_all(dir.path().join("ns")).expect("rm");
    let status = Command::new("/bin/kill")
        .args(["-TERM", &terminated.id().to_string()])
        .status()
        .expect("kill");
    assert!(status.success(), "signalled");
    let status = terminated
        .wait_timeout(Duration::from_secs(10))
        .expect("wait")
        .expect("the terminated service exited without its directory");
    assert!(status.success(), "cleanly: {status}");
}
